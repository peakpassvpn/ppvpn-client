//! Session lifecycle wiring for automatic ingress route dispatch and
//! anonymized 300s (5-minute) `route-reports` batch submission.
//!
//! - Loads `entry-route-cache.json` immediately on launch, sign-in, team
//!   switch, and profile load (stale cache stays usable for offline fallback).
//! - Refreshes `GET /api/v1/teams/{team_id}/route-dispatch` asynchronously on
//!   `ttl_seconds`, network changes, and soft-degradation failover switches
//!   while a VPN / system-proxy connection is active (paused with zero
//!   background requests while disconnected or when no nodes are loaded).
//! - Triggers a throttled `proxy-profile` refresh whenever the dispatch plan
//!   references an `endpoint_key` absent from the current profile.
//! - Keeps manual `ingress_pins` at 100% priority (pins are never overwritten).
//! - Drains anonymized telemetry from active standard + enhanced/tunnel cores
//!   every 300s and submits up to 16 samples per batch via
//!   `POST /api/v1/teams/{team_id}/route-reports`, honoring `429 Retry-After`
//!   and exponential backoff while dropping old windows without accumulation.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use ppvpn_account::route_dispatch::{
    NetworkType, RouteDispatchResponse, RouteReportSample, MAX_ROUTE_REPORT_SAMPLES,
};
use ppvpn_core::{RouteFailoverPolicy, RouteTelemetrySample};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::route_dispatch_cache::{self, CachedRouteDispatch};
use crate::session::ClientRef;
use crate::Client;

/// Minimum spacing between `proxy-profile` refreshes triggered by unknown
/// `endpoint_key`s in a route-dispatch plan.
const UNKNOWN_ENDPOINT_REFRESH_COOLDOWN: Duration = Duration::from_secs(60);
/// Maximum offline blip duration within which returning to the exact same
/// ephemeral network token does not force a cache-bypassing dispatch refresh.
const BRIEF_OFFLINE_BLIP: Duration = Duration::from_secs(120);
/// Minimum / maximum sleep interval for the background route-dispatch loop.
const MIN_DISPATCH_TTL: Duration = Duration::from_secs(30);
const MAX_DISPATCH_TTL: Duration = Duration::from_secs(3600);
/// Bounded exponential backoff bounds for `route-dispatch` on transient, `429`,
/// or `5xx` errors (`60s -> 120s -> 240s -> 480s -> 600s`).
const DISPATCH_BACKOFF_INITIAL_SECS: u64 = 60;
const DISPATCH_BACKOFF_MAX_SECS: u64 = 600;
/// Long suspension window when `route-dispatch` or `route-reports` receives a
/// deterministic denial (`401`, `403`, or `404`), cleared early on team switch,
/// session reset, explicit user profile refresh, or profile revision change.
const DENIED_DISPATCH_COOLDOWN: Duration = Duration::from_secs(30 * 60);
/// Periodic `route-reports` flush window (5 minutes, matching backend
/// multi-minute route quality snapshot aggregation).
const REPORT_WINDOW_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// Exponential backoff bounds for `route-reports` on `429` or offline errors.
const REPORT_BACKOFF_INITIAL_SECS: u64 = 60;
const REPORT_BACKOFF_MAX_SECS: u64 = 600;

/// Effective ordered ingress map and failover policy pushed into every core
/// `ApplyProfile` call.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct AppliedRouteDispatch {
    pub(crate) ingress_order: HashMap<String, Vec<String>>,
    pub(crate) policy: Option<RouteFailoverPolicy>,
}

/// Shared cell holding the active [`AppliedRouteDispatch`] across `Client`,
/// `StandardCore`, `Enhanced`, and `TunnelMode` (mirrors `PinsCell`).
#[derive(Clone, Debug, Default)]
pub(crate) struct RouteDispatchCell(Arc<Mutex<AppliedRouteDispatch>>);

impl RouteDispatchCell {
    pub(crate) fn get(&self) -> AppliedRouteDispatch {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Replaces the value and returns `true` if it actually changed.
    pub(crate) fn set(&self, next: AppliedRouteDispatch) -> bool {
        let mut guard = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *guard == next {
            return false;
        }
        *guard = next;
        true
    }
}

/// Minimum cooldown between `route-dispatch` refreshes triggered by an expired
/// `report_token` (`401`/`403` on `route-reports`) or an `observed_carrier` shift.
const REPORT_TOKEN_REFRESH_COOLDOWN: Duration = Duration::from_secs(60);

/// Internal state owned by [`Client`] for route dispatch refresh & telemetry
/// reporting. Holds only an ephemeral per-process random-keyed `u64` network
/// token—never raw IP addresses, prefixes, gateways, or persistent identifiers.
pub(crate) struct RouteDispatchController {
    cached: Option<CachedRouteDispatch>,
    last_unknown_profile_refresh: Option<Instant>,
    last_report_token_refresh: Option<Instant>,
    last_carrier_refresh: Option<Instant>,
    last_online_token: Option<u64>,
    offline_since: Option<Instant>,
    /// Queued force-refresh request (e.g. distinct network switch, wake, or
    /// server-observed carrier shift) to bypass a cached TTL once active.
    pending_force_refresh: bool,
    dispatch_denied_until: Option<Instant>,
    dispatch_backoff_until: Option<Instant>,
    dispatch_backoff_secs: u64,
    dispatch_last_error_transport: bool,
    report_denied_until: Option<Instant>,
    report_backoff_until: Option<Instant>,
    report_backoff_secs: u64,
    refresh_notify: Arc<Notify>,
    refresh_task: Option<JoinHandle<()>>,
    report_task: Option<JoinHandle<()>>,
}

impl Default for RouteDispatchController {
    fn default() -> Self {
        Self {
            cached: None,
            last_unknown_profile_refresh: None,
            last_report_token_refresh: None,
            last_carrier_refresh: None,
            last_online_token: None,
            offline_since: None,
            pending_force_refresh: false,
            dispatch_denied_until: None,
            dispatch_backoff_until: None,
            dispatch_backoff_secs: 0,
            dispatch_last_error_transport: false,
            report_denied_until: None,
            report_backoff_until: None,
            report_backoff_secs: 0,
            refresh_notify: Arc::new(Notify::new()),
            refresh_task: None,
            report_task: None,
        }
    }
}

/// Converts a backend [`RouteDispatchResponse`] into the core's normalized
/// [`RouteFailoverPolicy`] including per-endpoint latency thresholds.
pub(crate) fn to_core_policy(dispatch: &RouteDispatchResponse) -> RouteFailoverPolicy {
    let mut thresholds = HashMap::new();
    for instance in &dispatch.instances {
        if instance.primary.entry_latency_threshold_ms > 0 {
            thresholds.insert(
                instance.primary.endpoint_key.clone(),
                instance.primary.entry_latency_threshold_ms,
            );
        }
        for backup in &instance.backups {
            if backup.entry_latency_threshold_ms > 0 {
                thresholds.insert(
                    backup.endpoint_key.clone(),
                    backup.entry_latency_threshold_ms,
                );
            }
        }
    }
    RouteFailoverPolicy {
        min_dwell_seconds: dispatch.policy.min_dwell_seconds,
        recovery_hysteresis_seconds: dispatch.policy.recovery_hysteresis_seconds,
        handshake_timeout_ms: dispatch.policy.handshake_timeout_ms,
        stall_window_seconds: dispatch.policy.stall_window_seconds,
        stall_min_bps: dispatch.policy.stall_min_bps,
        entry_latency_thresholds_ms: thresholds,
    }
    .normalized()
}

/// Whether an HTTP status code represents a deterministic authorization or
/// resource denial (`401`, `403`, or `404`) rather than a transient failure.
pub(crate) fn is_deterministic_denial_status(http_status: Option<u16>) -> bool {
    matches!(http_status, Some(401 | 403 | 404))
}

/// Computes `(next_backoff_secs, wait_duration, is_deterministic_denial)` for
/// `route-dispatch` after a failure.
///
/// - Deterministic denials (`401`, `403`, `404`) suspend retries for
///   [`DENIED_DISPATCH_COOLDOWN`] (`30m`), or longer up to [`MAX_DISPATCH_TTL`]
///   when `Retry-After` specifies a larger window.
/// - Transient, `429`, `5xx`, or transport failures back off exponentially
///   (`60s -> 120s -> 240s -> 480s -> 600s`), honoring server `Retry-After`
///   clamped to `[MIN_DISPATCH_TTL, MAX_DISPATCH_TTL]`.
pub(crate) fn next_dispatch_backoff(
    current_secs: u64,
    http_status: Option<u16>,
    retry_after: Option<Duration>,
) -> (u64, Duration, bool) {
    if is_deterministic_denial_status(http_status) {
        let base = DENIED_DISPATCH_COOLDOWN;
        let wait = match retry_after {
            Some(server) if server > base => server.min(MAX_DISPATCH_TTL),
            _ => base,
        };
        return (wait.as_secs(), wait, true);
    }
    let exp = if current_secs == 0 {
        DISPATCH_BACKOFF_INITIAL_SECS
    } else {
        current_secs
            .saturating_mul(2)
            .min(DISPATCH_BACKOFF_MAX_SECS)
    };
    let wait = match retry_after {
        Some(server) if server.as_secs() > 0 => server.clamp(MIN_DISPATCH_TTL, MAX_DISPATCH_TTL),
        _ => Duration::from_secs(exp),
    };
    (exp, wait, false)
}

/// Computes the next backoff interval for `route-reports` after a `429` or
/// transient/offline error. Honors server `Retry-After` when present.
pub(crate) fn next_report_backoff(
    current_secs: u64,
    retry_after: Option<Duration>,
) -> (u64, Duration) {
    let exp = if current_secs == 0 {
        REPORT_BACKOFF_INITIAL_SECS
    } else {
        current_secs.saturating_mul(2).min(REPORT_BACKOFF_MAX_SECS)
    };
    let wait = match retry_after {
        Some(server) if server.as_secs() > 0 => {
            Duration::from_secs(server.as_secs().clamp(1, REPORT_BACKOFF_MAX_SECS))
        }
        _ => Duration::from_secs(exp),
    };
    (exp, wait)
}

fn sample_throughput_weight(sample: &RouteTelemetrySample) -> u128 {
    if sample.download_bps_p50 == 0 {
        0
    } else if sample.download_bytes > 0 {
        u128::from(sample.download_bytes)
    } else if sample.download_sample_count > 0 {
        u128::from(sample.download_sample_count)
    } else {
        1
    }
}

/// Returns `true` when a `route-reports` response carries a concrete (non-empty,
/// non-`"unknown"`) `carrier` that differs from the cached `route-dispatch`
/// `carrier`.
fn observed_carrier_changed(observed: Option<&str>, cached_carrier: Option<&str>) -> bool {
    let Some(obs) = observed
        .map(str::trim)
        .filter(|obs| !obs.is_empty() && !obs.eq_ignore_ascii_case("unknown"))
    else {
        return false;
    };
    cached_carrier
        .map(str::trim)
        .filter(|cached| !cached.is_empty())
        .is_some_and(|cached| !cached.eq_ignore_ascii_case(obs))
}

/// Merges anonymized telemetry drained from standard and enhanced/tunnel cores
/// by `(endpoint_key, 5m_window_bucket)`, sets `network_type` to `Unknown` for
/// wire data minimization, and truncates to the 16-sample batch cap. Cores
/// without valid download throughput samples (`0`) are ignored for
/// `download_bps_p50`; when multiple cores carry active downloads,
/// `download_bps_p50` is weighted by carried download byte volume rather than
/// taking `.min()`. Strictly zero IP/PII.
pub(crate) fn merge_telemetry_samples(
    samples: Vec<RouteTelemetrySample>,
) -> Vec<RouteReportSample> {
    struct MergedEntry {
        report: RouteReportSample,
        weighted_bps_num: u128,
        weighted_bps_den: u128,
    }

    let mut merged: BTreeMap<(String, i64), MergedEntry> = BTreeMap::new();
    for sample in samples {
        let weight = sample_throughput_weight(&sample);
        let weighted_term = u128::from(sample.download_bps_p50).saturating_mul(weight);
        let key = (sample.endpoint_key.clone(), sample.window_bucket_5m());
        merged
            .entry(key)
            .and_modify(|entry| {
                let existing = &mut entry.report;
                existing.attempts = existing.attempts.saturating_add(sample.attempts);
                existing.successes = existing.successes.saturating_add(sample.successes);
                existing.handshake_timeouts = existing
                    .handshake_timeouts
                    .saturating_add(sample.handshake_timeouts);
                existing.stall_events = existing.stall_events.saturating_add(sample.stall_events);
                existing.rtt_p50_ms = if existing.rtt_p50_ms == 0 {
                    sample.rtt_p50_ms
                } else if sample.rtt_p50_ms == 0 {
                    existing.rtt_p50_ms
                } else {
                    existing.rtt_p50_ms.max(sample.rtt_p50_ms)
                };
                existing.rtt_p90_ms = existing.rtt_p90_ms.max(sample.rtt_p90_ms);
                if weight > 0 {
                    entry.weighted_bps_num = entry.weighted_bps_num.saturating_add(weighted_term);
                    entry.weighted_bps_den = entry.weighted_bps_den.saturating_add(weight);
                    let avg = entry.weighted_bps_num / entry.weighted_bps_den;
                    existing.download_bps_p50 = u64::try_from(avg).unwrap_or(u64::MAX);
                }
                existing.window_seconds = existing.window_seconds.max(sample.window_seconds);
                if sample.sampled_at > existing.sampled_at {
                    existing.sampled_at = sample.sampled_at.clone();
                }
                existing.loss_ppm = if existing.attempts == 0 {
                    0
                } else {
                    let failed = existing.attempts.saturating_sub(existing.successes);
                    let ppm = (u64::from(failed) * 1_000_000) / u64::from(existing.attempts);
                    u32::try_from(ppm.min(1_000_000)).unwrap_or(1_000_000)
                };
            })
            .or_insert_with(|| MergedEntry {
                report: RouteReportSample {
                    endpoint_key: sample.endpoint_key,
                    sampled_at: sample.sampled_at,
                    window_seconds: sample.window_seconds,
                    network_type: NetworkType::Unknown,
                    attempts: sample.attempts,
                    successes: sample.successes,
                    handshake_timeouts: sample.handshake_timeouts,
                    rtt_p50_ms: sample.rtt_p50_ms,
                    rtt_p90_ms: sample.rtt_p90_ms,
                    loss_ppm: sample.loss_ppm,
                    download_bps_p50: if weight > 0 {
                        sample.download_bps_p50
                    } else {
                        0
                    },
                    stall_events: sample.stall_events,
                },
                weighted_bps_num: weighted_term,
                weighted_bps_den: weight,
            });
    }
    merged
        .into_values()
        .take(MAX_ROUTE_REPORT_SAMPLES)
        .map(|entry| entry.report)
        .collect()
}

impl Client {
    fn route_dispatch_ctrl(&self) -> std::sync::MutexGuard<'_, RouteDispatchController> {
        self.route_dispatch_ctrl
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn current_team_id(&self) -> Option<String> {
        self.snapshot
            .lock()
            .ok()
            .and_then(|s| s.team.as_ref().map(|t| t.id.clone()))
    }

    /// Loads cached `entry-route-cache.json` (even if expired, for offline
    /// fallback), projects ordered ingress keys onto the current profile's
    /// nodes, and updates `route_dispatch_cell`. Returns `true` if the cache
    /// exists and is still within its TTL.
    pub(crate) fn sync_route_dispatch_from_cache(&self, session: u64) -> bool {
        let Some(team_id) = self.current_team_id() else {
            return false;
        };
        let active_api_base = self.active_api_base();
        let cached = {
            let mut ctrl = self.route_dispatch_ctrl();
            let reuse = ctrl
                .cached
                .as_ref()
                .is_some_and(|c| c.api_base == active_api_base && c.team_id == team_id);
            if !reuse {
                ctrl.cached =
                    route_dispatch_cache::load(&self.config.data_dir, &active_api_base, &team_id);
            }
            ctrl.cached.clone()
        };
        let Some(cached) = cached else {
            if self
                .route_dispatch_cell
                .set(AppliedRouteDispatch::default())
            {
                self.spawn_reapply_route_dispatch();
            }
            return false;
        };
        let is_fresh = cached.is_fresh(SystemTime::now());
        self.apply_cached_route_dispatch(session, &cached);
        is_fresh
    }

    fn apply_cached_route_dispatch(&self, session: u64, cached: &CachedRouteDispatch) {
        let nodes = self.profile_nodes();
        if nodes.is_empty() {
            return;
        }
        let plan = cached.ordered_ingress_keys_for_nodes(&nodes);
        let policy = to_core_policy(&cached.dispatch);
        let changed = self.route_dispatch_cell.set(AppliedRouteDispatch {
            ingress_order: plan.ingress_order,
            policy: Some(policy),
        });
        if changed {
            self.spawn_reapply_route_dispatch();
        }
        if plan.has_unknown_endpoint {
            self.maybe_refresh_profile_for_unknown_endpoint(session);
        }
    }

    fn spawn_reapply_route_dispatch(&self) {
        let weak = self.this.clone();
        self.runtime.spawn(async move {
            let Some(client) = ClientRef::upgrade(&weak) else {
                return;
            };
            if client.is_shut_down() {
                return;
            }
            if let Err(error) = client.standard.reapply().await {
                tracing::debug!("route dispatch: standard core reapply: {error:?}");
            }
            let tunnel_res = match &client.tunnel {
                Some(tunnel) => tunnel.reapply().await,
                None => client.enhanced.reapply().await,
            };
            if let Err(error) = tunnel_res {
                tracing::debug!("route dispatch: enhanced core reapply: {error:?}");
            }
        });
    }

    fn maybe_refresh_profile_for_unknown_endpoint(&self, session: u64) {
        let should_refresh = {
            let mut ctrl = self.route_dispatch_ctrl();
            let now = Instant::now();
            let cooled = ctrl.last_unknown_profile_refresh.is_none_or(|last| {
                now.saturating_duration_since(last) >= UNKNOWN_ENDPOINT_REFRESH_COOLDOWN
            });
            if cooled {
                ctrl.last_unknown_profile_refresh = Some(now);
            }
            cooled
        };
        if !should_refresh {
            return;
        }
        let weak = self.this.clone();
        self.runtime.spawn(async move {
            let Some(client) = ClientRef::upgrade(&weak) else {
                return;
            };
            if !client.session_is(session) || client.is_shut_down() {
                return;
            }
            tracing::info!(
                "route dispatch: unknown endpoint_key detected, refreshing proxy-profile"
            );
            let _ = client.refresh_profile_now().await;
        });
    }

    /// Whether periodic/event-driven `route-dispatch` network fetches should
    /// run: requires a live signed-in session, loaded profile nodes, and an
    /// active/establishing VPN or system-proxy connection.
    pub(crate) fn is_route_dispatch_active(&self) -> bool {
        self.is_signed_in()
            && !self.is_shut_down()
            && !self.profile_nodes().is_empty()
            && self.has_active_connection()
    }

    /// Fetches `GET /api/v1/teams/{team_id}/route-dispatch`, persists the
    /// cache, and projects the updated ingress order onto active cores. Returns
    /// `None` when disconnected or without loaded profile nodes so the
    /// background loop parks with zero periodic requests. On network failure or
    /// error, keeps any existing stale cache intact and enforces backoff.
    pub(crate) async fn refresh_route_dispatch_once(
        &self,
        session: u64,
        force: bool,
    ) -> Option<Duration> {
        if !self.session_is(session) || !self.is_route_dispatch_active() {
            return None;
        }
        let team_id = self.current_team_id()?;
        let active_api_base = self.active_api_base();
        {
            let mut ctrl = self.route_dispatch_ctrl();
            let now = Instant::now();
            if let Some(until) = ctrl.dispatch_denied_until {
                if now < until {
                    return Some(until.saturating_duration_since(now));
                }
                ctrl.dispatch_denied_until = None;
                ctrl.dispatch_backoff_secs = 0;
            }
            if let Some(until) = ctrl.dispatch_backoff_until {
                if now < until {
                    return Some(until.saturating_duration_since(now));
                }
                ctrl.dispatch_backoff_until = None;
            }
            let effective_force = force || std::mem::take(&mut ctrl.pending_force_refresh);
            let remaining = ctrl
                .cached
                .as_ref()
                .filter(|c| c.api_base == active_api_base && c.team_id == team_id)
                .and_then(|c| c.remaining_ttl(SystemTime::now()));
            if !effective_force {
                if let Some(rem) = remaining {
                    return Some(rem.clamp(MIN_DISPATCH_TTL, MAX_DISPATCH_TTL));
                }
            }
        }
        let team_for_req = team_id.clone();
        let result = self
            .bearer_api(session, move |token| {
                let team = team_for_req.clone();
                async move {
                    // Omit `network_type` on the wire for client metadata minimization (#1087).
                    self.auth
                        .api()
                        .route_dispatch(&token, &team, None, None)
                        .await
                }
            })
            .await;
        match result {
            Ok(dispatch) => {
                let now = SystemTime::now();
                let ttl = Duration::from_secs(dispatch.ttl_seconds)
                    .clamp(MIN_DISPATCH_TTL, MAX_DISPATCH_TTL);
                route_dispatch_cache::save(
                    &self.config.data_dir,
                    &active_api_base,
                    &team_id,
                    &dispatch,
                    now,
                );
                self.bootstrap_relay.invalidate();
                let cached =
                    route_dispatch_cache::load(&self.config.data_dir, &active_api_base, &team_id);
                {
                    let mut ctrl = self.route_dispatch_ctrl();
                    ctrl.dispatch_denied_until = None;
                    ctrl.dispatch_backoff_until = None;
                    ctrl.dispatch_backoff_secs = 0;
                    ctrl.dispatch_last_error_transport = false;
                    if dispatch
                        .report_token
                        .as_deref()
                        .is_some_and(|tok| !tok.trim().is_empty())
                    {
                        ctrl.report_denied_until = None;
                        ctrl.report_backoff_until = None;
                        ctrl.report_backoff_secs = 0;
                    }
                    if let Some(ref cached) = cached {
                        ctrl.cached = Some(cached.clone());
                    }
                }
                if let Some(cached) = cached {
                    self.apply_cached_route_dispatch(session, &cached);
                }
                Some(ttl)
            }
            Err(error) => {
                // Keep stale cache intact for offline fallback.
                let (http_status, retry_after, is_transport) = match &error {
                    crate::session::BearerApiError::Api(api_err) => (
                        api_err.status().map(|s| s.as_u16()),
                        api_err.retry_after(),
                        api_err.is_transport(),
                    ),
                    crate::session::BearerApiError::Session(_) => (None, None, false),
                };
                let retry = {
                    let mut ctrl = self.route_dispatch_ctrl();
                    let (next_secs, wait, denied) =
                        next_dispatch_backoff(ctrl.dispatch_backoff_secs, http_status, retry_after);
                    let until = Instant::now() + wait;
                    if denied {
                        ctrl.dispatch_denied_until = Some(until);
                        ctrl.dispatch_backoff_until = None;
                        ctrl.dispatch_backoff_secs = 0;
                        ctrl.dispatch_last_error_transport = false;
                    } else {
                        ctrl.dispatch_backoff_secs = next_secs;
                        ctrl.dispatch_backoff_until = Some(until);
                        ctrl.dispatch_last_error_transport = is_transport;
                    }
                    wait
                };
                tracing::debug!(
                    retry_secs = retry.as_secs(),
                    http_status = ?http_status,
                    "route dispatch: refresh failed, keeping cached order ({error:?})"
                );
                Some(retry)
            }
        }
    }

    /// Starts the session's background `route-dispatch` TTL refresh loop and
    /// 60s `route-reports` batch submission loop.
    pub(crate) fn spawn_route_dispatch_tasks(&self, session: u64) {
        // Sequential mock servers in unrelated session/cores unit tests only
        // script profile/team endpoints; route-dispatch unit tests drive
        // `refresh_route_dispatch_once` and `flush_route_reports_once` directly.
        if cfg!(test) {
            return;
        }
        let notify = self.route_dispatch_ctrl().refresh_notify.clone();

        let weak_refresh = self.this.clone();
        let notify_refresh = notify;
        let refresh_task = self.runtime.spawn(async move {
            loop {
                let Some(client) = ClientRef::upgrade(&weak_refresh) else {
                    return;
                };
                if !client.session_is(session) || client.is_shut_down() {
                    return;
                }
                let sleep_for = client.refresh_route_dispatch_once(session, false).await;
                drop(client);
                match sleep_for {
                    Some(delay) => {
                        tokio::select! {
                            () = tokio::time::sleep(delay) => {}
                            () = notify_refresh.notified() => {}
                        }
                    }
                    None => {
                        // Disconnected or no usable profile loaded: zero
                        // periodic timers or background HTTP requests.
                        notify_refresh.notified().await;
                    }
                }
            }
        });

        let weak_report = self.this.clone();
        let report_task = self.runtime.spawn(async move {
            loop {
                tokio::time::sleep(REPORT_WINDOW_INTERVAL).await;
                let Some(client) = ClientRef::upgrade(&weak_report) else {
                    return;
                };
                if !client.session_is(session) || client.is_shut_down() {
                    return;
                }
                client.flush_route_reports_once(session).await;
            }
        });

        let mut ctrl = self.route_dispatch_ctrl();
        if let Some(prev) = ctrl.refresh_task.replace(refresh_task) {
            prev.abort();
        }
        if let Some(prev) = ctrl.report_task.replace(report_task) {
            prev.abort();
        }
    }

    /// Drains anonymized route telemetry from active standard + enhanced/tunnel
    /// cores and posts one batch (up to 16 samples) to `route-reports`. Drops
    /// samples when in backoff or on error so memory never accumulates.
    pub(crate) async fn flush_route_reports_once(&self, session: u64) {
        let Some(team_id) = self.current_team_id() else {
            return;
        };
        let active_api_base = self.active_api_base();
        let (in_backoff, report_token) = {
            let mut ctrl = self.route_dispatch_ctrl();
            let now = Instant::now();
            if ctrl.report_denied_until.is_some_and(|until| now >= until) {
                ctrl.report_denied_until = None;
            }
            let denied = ctrl.report_denied_until.is_some_and(|until| now < until);
            let backed_off = ctrl.report_backoff_until.is_some_and(|until| now < until);
            let token = ctrl
                .cached
                .as_ref()
                .filter(|c| c.api_base == active_api_base && c.team_id == team_id)
                .and_then(|c| c.dispatch.report_token.as_deref())
                .map(str::trim)
                .filter(|tok| !tok.is_empty())
                .map(str::to_string);
            (denied || backed_off, token)
        };

        // Always drain active cores so old windows are discarded even while
        // backed off or offline (prevents unbounded backlog).
        let mut raw_samples = Vec::new();
        if let Ok(transport) = self.standard.transport() {
            if let Ok(samples) = crate::core_ipc::drain_route_telemetry(transport.as_ref()).await {
                raw_samples.extend(samples);
            }
        }
        let enhanced_samples = match &self.tunnel {
            Some(tunnel) => tunnel.drain_route_telemetry().await,
            None => self.enhanced.drain_route_telemetry().await,
        };
        raw_samples.extend(enhanced_samples);

        if !self.is_route_dispatch_active() || in_backoff || raw_samples.is_empty() {
            return;
        }
        // Guard against empty `report_token` calls to the dedicated telemetry
        // origin before the initial `route-dispatch` snapshot has arrived.
        if self.auth.api().has_dedicated_telemetry_origin() && report_token.is_none() {
            tracing::debug!(
                "route reports: skipping window until route-dispatch supplies a report_token"
            );
            return;
        }
        let batch = merge_telemetry_samples(raw_samples);
        if batch.is_empty() {
            return;
        }

        let team_for_req = team_id.clone();
        let report_token_for_req = report_token.clone();
        let result = self
            .bearer_api(session, move |token| {
                let team = team_for_req.clone();
                let batch = batch.clone();
                let rtok = report_token_for_req.clone();
                async move {
                    self.auth
                        .api()
                        .route_reports(&token, &team, rtok.as_deref(), &batch)
                        .await
                }
            })
            .await;

        let mut wake_dispatch = None;
        {
            let mut ctrl = self.route_dispatch_ctrl();
            match result {
                Ok(resp) => {
                    ctrl.report_denied_until = None;
                    ctrl.report_backoff_secs = 0;
                    ctrl.report_backoff_until = None;
                    let cached_carrier = ctrl
                        .cached
                        .as_ref()
                        .filter(|c| c.api_base == active_api_base && c.team_id == team_id)
                        .map(|c| c.dispatch.carrier.as_str());
                    let carrier_changed =
                        observed_carrier_changed(resp.observed_carrier.as_deref(), cached_carrier);
                    if carrier_changed {
                        let now = Instant::now();
                        let cooled = ctrl.last_carrier_refresh.is_none_or(|last| {
                            now.saturating_duration_since(last) >= REPORT_TOKEN_REFRESH_COOLDOWN
                        });
                        if cooled {
                            ctrl.last_carrier_refresh = Some(now);
                            ctrl.pending_force_refresh = true;
                            wake_dispatch = Some(ctrl.refresh_notify.clone());
                        }
                    }
                }
                Err(error) => {
                    let (http_status, retry_after, rate_limited) = match &error {
                        crate::session::BearerApiError::Api(api_err) => (
                            api_err.status().map(|s| s.as_u16()),
                            api_err.retry_after(),
                            api_err.is_rate_limited(),
                        ),
                        crate::session::BearerApiError::Session(_) => (None, None, false),
                    };
                    if matches!(http_status, Some(401 | 403)) {
                        // An expired `report_token` after prolonged offline/sleep
                        // backs off report submission and triggers one throttled
                        // background `route-dispatch` refresh to mint a new token.
                        let now = Instant::now();
                        let (next_secs, wait) =
                            next_report_backoff(ctrl.report_backoff_secs, retry_after);
                        ctrl.report_backoff_secs = next_secs;
                        ctrl.report_backoff_until = Some(now + wait);
                        let cooled = ctrl.last_report_token_refresh.is_none_or(|last| {
                            now.saturating_duration_since(last) >= REPORT_TOKEN_REFRESH_COOLDOWN
                        });
                        if cooled {
                            ctrl.last_report_token_refresh = Some(now);
                            ctrl.pending_force_refresh = true;
                            wake_dispatch = Some(ctrl.refresh_notify.clone());
                        }
                        tracing::debug!(
                            backoff_secs = wait.as_secs(),
                            http_status = ?http_status,
                            refresh_queued = wake_dispatch.is_some(),
                            "route reports: 401/403 rejected report_token, backing off and queueing dispatch refresh ({error:?})"
                        );
                    } else if is_deterministic_denial_status(http_status) {
                        let wait = match retry_after {
                            Some(server) if server > DENIED_DISPATCH_COOLDOWN => {
                                server.min(MAX_DISPATCH_TTL)
                            }
                            _ => DENIED_DISPATCH_COOLDOWN,
                        };
                        ctrl.report_denied_until = Some(Instant::now() + wait);
                        ctrl.report_backoff_until = None;
                        ctrl.report_backoff_secs = 0;
                        tracing::debug!(
                            backoff_secs = wait.as_secs(),
                            http_status = ?http_status,
                            "route reports: deterministic denial, suspending window ({error:?})"
                        );
                    } else {
                        let (next_secs, wait) =
                            next_report_backoff(ctrl.report_backoff_secs, retry_after);
                        ctrl.report_backoff_secs = next_secs;
                        ctrl.report_backoff_until = Some(Instant::now() + wait);
                        tracing::debug!(
                            backoff_secs = wait.as_secs(),
                            rate_limited,
                            "route reports: submission failed, dropping window and backing off ({error:?})"
                        );
                    }
                }
            }
        }
        if let Some(notify) = wake_dispatch {
            notify.notify_one();
        }
    }

    /// Seeds the initial process-ephemeral network token observed at core
    /// startup without forcing a refresh or overwriting an existing token.
    pub(crate) fn seed_initial_network_token(&self, token: u64) {
        let mut ctrl = self.route_dispatch_ctrl();
        if ctrl.last_online_token.is_none() {
            ctrl.last_online_token = Some(token);
        }
    }

    #[cfg(test)]
    pub(crate) fn current_ephemeral_network_token(&self) -> Option<u64> {
        let ctrl = self.route_dispatch_ctrl();
        if ctrl.offline_since.is_some() {
            None
        } else {
            ctrl.last_online_token
        }
    }

    #[cfg(test)]
    pub(crate) fn has_pending_route_dispatch_force_refresh(&self) -> bool {
        self.route_dispatch_ctrl().pending_force_refresh
    }

    /// Evaluates an ephemeral per-process network token reported by desktop or
    /// mobile link monitors (#1087):
    /// - Going offline (`None`) records `offline_since` without firing requests.
    /// - Moving to a distinct online token (including same-medium switches) or
    ///   returning after `>= 120s` offline marks `pending_force_refresh = true`.
    /// - Returning from a brief `< 120s` offline blip to the exact same token
    ///   preserves a fresh cached plan while still clearing transport backoff.
    pub(crate) fn on_route_dispatch_network_token(&self, ephemeral_token: Option<u64>) {
        self.on_route_dispatch_network_token_at(ephemeral_token, Instant::now());
    }

    pub(crate) fn on_route_dispatch_network_token_at(
        &self,
        ephemeral_token: Option<u64>,
        now: Instant,
    ) {
        let is_active = self.is_route_dispatch_active();
        let notify = {
            let mut ctrl = self.route_dispatch_ctrl();
            let mut should_wake = false;
            match ephemeral_token {
                None => {
                    ctrl.offline_since.get_or_insert(now);
                }
                Some(tok) => {
                    let offline_dur = ctrl
                        .offline_since
                        .take()
                        .map(|since| now.saturating_duration_since(since));
                    let distinct_move = match ctrl.last_online_token {
                        None => false,
                        Some(prev) => {
                            prev != tok || offline_dur.is_some_and(|d| d >= BRIEF_OFFLINE_BLIP)
                        }
                    };
                    ctrl.last_online_token = Some(tok);
                    if distinct_move {
                        ctrl.pending_force_refresh = true;
                        should_wake = true;
                    }
                    if ctrl.dispatch_last_error_transport {
                        ctrl.dispatch_backoff_until = None;
                        ctrl.dispatch_backoff_secs = 0;
                        ctrl.dispatch_last_error_transport = false;
                        should_wake = true;
                    }
                }
            }
            (is_active && should_wake).then(|| ctrl.refresh_notify.clone())
        };
        if let Some(notify) = notify {
            notify.notify_one();
        }
    }

    /// Wakes the refresh loop without forcing a cache bypass when a connection
    /// becomes active or a profile finishes loading while connected. No-op
    /// while disconnected.
    pub(crate) fn wake_route_dispatch_if_active(&self) {
        if !self.is_route_dispatch_active() {
            return;
        }
        let notify = self.route_dispatch_ctrl().refresh_notify.clone();
        notify.notify_one();
    }

    /// Marks `pending_force_refresh` (e.g. after system wake or core network
    /// event) and wakes the refresh loop only if a connection is active.
    pub(crate) fn request_route_dispatch_force_refresh(&self) {
        let is_active = self.is_route_dispatch_active();
        let notify = {
            let mut ctrl = self.route_dispatch_ctrl();
            ctrl.pending_force_refresh = true;
            is_active.then(|| ctrl.refresh_notify.clone())
        };
        if let Some(notify) = notify {
            notify.notify_one();
        }
    }

    /// Clears `403`/`404` denial suspension and error backoff after an explicit
    /// user `proxy-profile` refresh or an actual profile revision update.
    pub(crate) fn on_route_dispatch_profile_recovered(&self) {
        let mut ctrl = self.route_dispatch_ctrl();
        ctrl.dispatch_denied_until = None;
        ctrl.dispatch_backoff_until = None;
        ctrl.dispatch_backoff_secs = 0;
        ctrl.dispatch_last_error_transport = false;
        ctrl.report_denied_until = None;
        ctrl.report_backoff_until = None;
        ctrl.report_backoff_secs = 0;
    }

    /// Clears route dispatch state on session end or team switch.
    pub(crate) fn clear_route_dispatch(&self, remove_file: bool) {
        {
            let mut ctrl = self.route_dispatch_ctrl();
            if let Some(task) = ctrl.refresh_task.take() {
                task.abort();
            }
            if let Some(task) = ctrl.report_task.take() {
                task.abort();
            }
            ctrl.cached = None;
            ctrl.last_unknown_profile_refresh = None;
            ctrl.last_report_token_refresh = None;
            ctrl.last_carrier_refresh = None;
            ctrl.last_online_token = None;
            ctrl.offline_since = None;
            ctrl.pending_force_refresh = false;
            ctrl.dispatch_denied_until = None;
            ctrl.dispatch_backoff_until = None;
            ctrl.dispatch_backoff_secs = 0;
            ctrl.dispatch_last_error_transport = false;
            ctrl.report_denied_until = None;
            ctrl.report_backoff_until = None;
            ctrl.report_backoff_secs = 0;
        }
        self.route_dispatch_cell
            .set(AppliedRouteDispatch::default());
        if remove_file {
            route_dispatch_cache::remove(&self.config.data_dir);
            self.bootstrap_relay.invalidate();
        }
    }
}

#[cfg(test)]
mod tests {
    use ppvpn_account::route_dispatch::{
        RouteDispatchEntry, RouteDispatchInstance, RouteDispatchPolicy, RouteHealthState,
        RouteReportsRequest,
    };

    use super::*;

    fn telemetry(ep: &str, attempts: u32, successes: u32, rtt_p50: u32) -> RouteTelemetrySample {
        RouteTelemetrySample {
            endpoint_key: ep.into(),
            sampled_at: "2026-12-18T12:00:00Z".into(),
            window_seconds: 60,
            attempts,
            successes,
            handshake_timeouts: attempts.saturating_sub(successes),
            rtt_p50_ms: rtt_p50,
            rtt_p90_ms: rtt_p50 + 20,
            loss_ppm: 0,
            download_bps_p50: 500_000,
            stall_events: 1,
            download_bytes: 2_500_000,
            download_sample_count: 1,
        }
    }

    #[test]
    fn merge_telemetry_combines_cores_enforces_16_cap_and_contains_zero_pii() {
        let mut raw = vec![telemetry("ep-00", 4, 3, 40), telemetry("ep-00", 6, 5, 60)];
        for i in 1..25 {
            raw.push(telemetry(&format!("ep-{i:02}"), 2, 2, 30));
        }
        let batch = merge_telemetry_samples(raw);
        assert_eq!(batch.len(), MAX_ROUTE_REPORT_SAMPLES);
        assert_eq!(batch[0].endpoint_key, "ep-00");
        assert_eq!(batch[0].attempts, 10);
        assert_eq!(batch[0].successes, 8);
        assert_eq!(batch[0].handshake_timeouts, 2);
        assert_eq!(batch[0].loss_ppm, 200_000);
        assert_eq!(batch[0].stall_events, 2);
        assert_eq!(batch[0].network_type, NetworkType::Unknown);

        let req = RouteReportsRequest::from_samples_truncated(&batch);
        let value = serde_json::to_value(&req.samples[0]).unwrap();
        let obj = value.as_object().unwrap();
        for forbidden in ["ip", "client_ip", "user_id", "device_id", "email", "host"] {
            assert!(
                !obj.contains_key(forbidden),
                "unexpected PII field {forbidden}"
            );
        }
    }

    #[test]
    fn merge_telemetry_weights_download_bps_by_carried_volume_and_ignores_idle_cores() {
        // 1. Auxiliary core has 0 valid throughput samples (`download_bps_p50 == 0`),
        //    primary TUN core has 12 MB/s over 60 MB: merged keeps 12 MB/s.
        let mut aux_idle = telemetry("ep-tun", 2, 2, 45);
        aux_idle.download_bps_p50 = 0;
        aux_idle.download_bytes = 0;
        aux_idle.download_sample_count = 0;
        aux_idle.stall_events = 0;

        let mut primary_tun = telemetry("ep-tun", 40, 40, 42);
        primary_tun.download_bps_p50 = 12_000_000;
        primary_tun.download_bytes = 60_000_000;
        primary_tun.download_sample_count = 12;
        primary_tun.stall_events = 0;

        let merged_idle = merge_telemetry_samples(vec![aux_idle.clone(), primary_tun.clone()]);
        assert_eq!(merged_idle.len(), 1);
        assert_eq!(merged_idle[0].download_bps_p50, 12_000_000);
        assert_eq!(merged_idle[0].stall_events, 0);

        // 2. Auxiliary core carried one small 200 KB download at 200 KB/s while
        //    primary TUN core carried 60 MB at 12 MB/s: volume-weighted average
        //    reflects the primary data plane (~11.96 MB/s) instead of `.min()` (200 KB/s).
        let mut aux_light = aux_idle.clone();
        aux_light.download_bps_p50 = 200_000;
        aux_light.download_bytes = 200_000;
        aux_light.download_sample_count = 1;

        let merged_weighted = merge_telemetry_samples(vec![aux_light, primary_tun]);
        assert!(
            merged_weighted[0].download_bps_p50 > 11_900_000,
            "expected primary-dominated weighted bps, got {}",
            merged_weighted[0].download_bps_p50
        );

        // 3. When neither core observed a bulk download, merged `download_bps_p50` stays 0.
        let mut second_idle = aux_idle.clone();
        second_idle.attempts = 5;
        second_idle.successes = 5;
        let merged_zero = merge_telemetry_samples(vec![aux_idle, second_idle]);
        assert_eq!(merged_zero[0].download_bps_p50, 0);
    }

    #[test]
    fn merge_telemetry_keeps_distinct_5m_windows_separate_while_minimizing_network_type() {
        let mut prior_window = telemetry("ep-00", 3, 2, 45);
        prior_window.sampled_at = "2026-12-18T12:00:00Z".into();
        let mut current_window = telemetry("ep-00", 4, 4, 38);
        current_window.sampled_at = "2026-12-18T12:05:00Z".into();

        let batch = merge_telemetry_samples(vec![prior_window, current_window]);
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[0].sampled_at, "2026-12-18T12:00:00Z");
        assert_eq!(batch[0].attempts, 3);
        assert_eq!(batch[0].network_type, NetworkType::Unknown);
        assert_eq!(batch[1].sampled_at, "2026-12-18T12:05:00Z");
        assert_eq!(batch[1].attempts, 4);
        assert_eq!(batch[1].network_type, NetworkType::Unknown);
    }

    #[test]
    fn report_backoff_honors_retry_after_and_exponentially_caps_at_600s() {
        let (s1, w1) = next_report_backoff(0, None);
        assert_eq!((s1, w1), (60, Duration::from_secs(60)));
        let (s2, w2) = next_report_backoff(s1, None);
        assert_eq!((s2, w2), (120, Duration::from_secs(120)));
        let (s3, w3) = next_report_backoff(s2, Some(Duration::from_secs(45)));
        assert_eq!((s3, w3), (240, Duration::from_secs(45)));
        let (s4, w4) = next_report_backoff(480, None);
        assert_eq!((s4, w4), (600, Duration::from_secs(600)));
        // Excessive Retry-After is capped to 600s.
        let (_, w5) = next_report_backoff(60, Some(Duration::from_secs(9999)));
        assert_eq!(w5, Duration::from_secs(600));
    }

    #[test]
    fn to_core_policy_maps_thresholds_and_fills_safe_defaults_for_zeroes() {
        let dispatch = RouteDispatchResponse {
            schema_version: 1,
            generated_at: "2026-12-18T12:00:00Z".into(),
            carrier: "ct".into(),
            period: "peak".into(),
            ttl_seconds: 300,
            report_token: Some("rtok-test".into()),
            policy: RouteDispatchPolicy {
                min_dwell_seconds: 0,
                recovery_hysteresis_seconds: 240,
                handshake_timeout_ms: 3000,
                stall_window_seconds: 15,
                stall_min_bps: 65536,
            },
            instances: vec![RouteDispatchInstance {
                instance_id: "inst-1".into(),
                node_id: "node-1".into(),
                entry_key: "hk".into(),
                ttl_seconds: 300,
                primary: RouteDispatchEntry {
                    endpoint_key: "ep-1".into(),
                    tier_rank: 1,
                    entry_latency_threshold_ms: 110,
                    health_state: RouteHealthState::Healthy,
                },
                backups: vec![RouteDispatchEntry {
                    endpoint_key: "ep-2".into(),
                    tier_rank: 2,
                    entry_latency_threshold_ms: 160,
                    health_state: RouteHealthState::Degraded,
                }],
            }],
        };
        let policy = to_core_policy(&dispatch);
        assert_eq!(policy.min_dwell_seconds, 90);
        assert_eq!(policy.recovery_hysteresis_seconds, 240);
        assert_eq!(policy.handshake_timeout_ms, 3000);
        assert_eq!(policy.stall_window_seconds, 15);
        assert_eq!(policy.stall_min_bps, 65536);
        assert_eq!(policy.latency_threshold_ms("ep-1"), 110);
        assert_eq!(policy.latency_threshold_ms("ep-2"), 160);
        assert_eq!(policy.latency_threshold_ms("ep-unknown"), 200);
    }

    #[test]
    fn dispatch_backoff_suspends_30m_on_403_404_and_scales_exponentially_on_5xx() {
        // Deterministic denials: 30m (1800s) regardless of current transient backoff.
        for code in [401u16, 403, 404] {
            let (secs, wait, denied) = next_dispatch_backoff(0, Some(code), None);
            assert!(
                denied,
                "status {code} must be treated as deterministic denial"
            );
            assert_eq!(secs, 1800);
            assert_eq!(wait, Duration::from_secs(1800));
        }
        // Longer Retry-After on 403 is honored up to MAX_DISPATCH_TTL (3600s).
        let (_, wait_longer, denied) =
            next_dispatch_backoff(0, Some(403), Some(Duration::from_secs(2400)));
        assert!(denied);
        assert_eq!(wait_longer, Duration::from_secs(2400));
        let (_, wait_capped, _) =
            next_dispatch_backoff(0, Some(403), Some(Duration::from_secs(9999)));
        assert_eq!(wait_capped, Duration::from_secs(3600));

        // Transient / 5xx / transport errors: 60 -> 120 -> 240 -> 480 -> 600.
        let (s1, w1, d1) = next_dispatch_backoff(0, Some(503), None);
        assert!(!d1);
        assert_eq!((s1, w1), (60, Duration::from_secs(60)));
        let (s2, w2, _) = next_dispatch_backoff(s1, Some(502), None);
        assert_eq!((s2, w2), (120, Duration::from_secs(120)));
        let (s3, w3, _) = next_dispatch_backoff(s2, None, None);
        assert_eq!((s3, w3), (240, Duration::from_secs(240)));
        let (s4, w4, _) = next_dispatch_backoff(s3, Some(500), None);
        assert_eq!((s4, w4), (480, Duration::from_secs(480)));
        let (s5, w5, _) = next_dispatch_backoff(s4, Some(429), None);
        assert_eq!((s5, w5), (600, Duration::from_secs(600)));
        let (s6, w6, _) = next_dispatch_backoff(s5, Some(503), None);
        assert_eq!((s6, w6), (600, Duration::from_secs(600)));

        // Retry-After on 429 is clamped to [30s, 3600s].
        let (_, w_ra, d_ra) = next_dispatch_backoff(60, Some(429), Some(Duration::from_secs(90)));
        assert!(!d_ra);
        assert_eq!(w_ra, Duration::from_secs(90));
    }

    #[test]
    fn route_reports_response_deserializes_wire_carrier_and_ignores_unknown_echo() {
        let without: ppvpn_account::route_dispatch::RouteReportsResponse =
            serde_json::from_str(r#"{"accepted":2,"dropped":0}"#).unwrap();
        assert_eq!(without.observed_carrier, None);

        let with_wire_carrier: ppvpn_account::route_dispatch::RouteReportsResponse =
            serde_json::from_str(r#"{"accepted":2,"dropped":0,"carrier":"carrier_b"}"#).unwrap();
        assert_eq!(
            with_wire_carrier.observed_carrier.as_deref(),
            Some("carrier_b")
        );

        let with_alias: ppvpn_account::route_dispatch::RouteReportsResponse =
            serde_json::from_str(r#"{"accepted":2,"dropped":0,"observed_carrier":"cu"}"#).unwrap();
        assert_eq!(with_alias.observed_carrier.as_deref(), Some("cu"));

        assert!(!observed_carrier_changed(None, Some("ct")));
        assert!(!observed_carrier_changed(Some(""), Some("ct")));
        assert!(!observed_carrier_changed(Some("unknown"), Some("ct")));
        assert!(!observed_carrier_changed(Some(" UNKNOWN "), Some("ct")));
        assert!(!observed_carrier_changed(Some("ct"), Some("CT")));
        assert!(!observed_carrier_changed(Some("cu"), None));
        assert!(observed_carrier_changed(Some("cu"), Some("ct")));
        assert!(observed_carrier_changed(Some("cu"), Some("unknown")));
    }
}
