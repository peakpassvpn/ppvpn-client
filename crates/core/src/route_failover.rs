//! Soft-degradation ingress failover state machine and anonymized 60s telemetry
//! aggregation.
//!
//! Works purely on top of Sail's existing runtime signals (`Kinds::CONNECTION`
//! interim/closed records, `Kinds::DIAL` failures, and `groups()` health
//! snapshots) without modifying Sail. Manual `pins` always keep highest
//! priority; failover switches only the node's fallback group while keeping
//! `interrupt_exist_connections: false` so healthy long-lived connections are
//! never torn down.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, Utc};

use crate::request::RouteFailoverPolicy;
pub use crate::route_failover_telemetry::RouteTelemetrySample;
use crate::route_failover_telemetry::{
    drain_windows, is_local_unreachability_error, is_timeout_error, rotate_if_due,
    CompletedTelemetryWindow, EndpointTelemetryBucket,
};
use crate::runtime::{ConnectionRecordSample, DialFailed, GroupInfo};

/// Minimum cumulative download bytes before a connection is treated as an
/// active transfer eligible for soft throughput-stall detection. Tiny
/// keepalive/heartbeat streams stay below this threshold and never trigger
/// false stall failovers.
const ACTIVE_TRANSFER_MIN_BYTES: u64 = 32 * 1024;
/// Single-interval download burst that immediately qualifies a connection as
/// an active transfer.
const ACTIVE_TRANSFER_BURST_BYTES: u64 = 16 * 1024;
/// Minimum bytes moved within a sampling interval for a previously active
/// connection to be treated as actively transferring rather than sitting idle
/// on HTTP keep-alive / HTTP/2 / WebSocket between requests.
const MIN_ACTIVE_INTERVAL_BYTES: u64 = 1024;
/// Active connection sampling interval bounds (ms). Sail's interim record
/// cadence is 5s; intervals wider than 15s span an idle gap (e.g. a quiet
/// keep-alive connection closing later) and are excluded from rate math.
const MIN_ACTIVE_SAMPLE_INTERVAL_MS: u128 = 500;
const MAX_ACTIVE_SAMPLE_INTERVAL_MS: u128 = 15_000;
/// Minimum cumulative download bytes on a connection and minimum download
/// bytes moved within one active interval before recording a `download_bps`
/// throughput sample. Filters out DNS, IM, heartbeats, and small web/API
/// responses whose apparent `bytes / poll_interval` reflects payload size
/// rather than link capacity.
const MIN_THROUGHPUT_FLOW_DOWN_BYTES: u64 = 128 * 1024;
const MIN_THROUGHPUT_INTERVAL_DOWN_BYTES: u64 = 64 * 1024;
/// Consecutive handshake timeouts (within [`HANDSHAKE_WINDOW`]) required to
/// declare an ingress degraded.
const HANDSHAKE_TIMEOUT_TRIGGER: u32 = 2;
/// Sliding window for counting consecutive handshake timeouts.
const HANDSHAKE_WINDOW: Duration = Duration::from_secs(30);
/// Consecutive high-RTT group health samples required to declare degradation.
const HIGH_RTT_TRIGGER: u32 = 2;
/// Maximum tracked in-flight connections in memory.
const MAX_TRACKED_CONNECTIONS: usize = 2048;
/// Post-wake settling window during which zombie connection teardowns are
/// ignored for failover triggers and telemetry accounting.
const WAKE_GRACE_DURATION: Duration = Duration::from_secs(10);

/// Action requested by [`RouteFailoverTracker`] for the Engine to execute on
/// the runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FailoverAction {
    /// Switch the node's fallback group to the next ordered backup member
    /// (`runtime.select(&group_tag, &member_tag)`).
    SelectBackup {
        node_id: String,
        group_tag: String,
        member_tag: String,
        endpoint_key: String,
        previous_endpoint_key: String,
    },
    /// Return the node's fallback group to automatic primary selection
    /// (`runtime.unfix(&group_tag)`), either after recovery hysteresis elapsed
    /// or when all backups were exhausted so Sail's automatic health check can
    /// take over without deadlocking on a failed fixed backup.
    Unfix {
        node_id: String,
        group_tag: String,
        recovered_primary: bool,
    },
}

/// One multi-ingress node's fallback group topology fed into the tracker.
#[derive(Debug, Clone)]
pub(crate) struct NodeFailoverTopology {
    pub node_id: String,
    pub group_tag: String,
    /// Ordered `(member_tag, endpoint_key)` pairs (`[primary, ...backups]`).
    pub members: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
struct NodeState {
    node_id: String,
    group_tag: String,
    /// Ordered `(member_tag, endpoint_key)` pairs.
    members: Vec<(String, String)>,
    /// Current active index in `members`.
    active_index: usize,
    /// Whether the fallback group is currently `fixed` via `runtime.select`.
    fixed: bool,
    /// When the last switch (failover or recovery) occurred.
    last_switched_at: Option<Instant>,
    /// When `members[0]` (primary) continuously became healthy enough for
    /// recovery while we are failed over (`active_index > 0`).
    primary_healthy_since: Option<Instant>,
}

impl NodeState {
    fn active_endpoint(&self) -> Option<&str> {
        self.members
            .get(self.active_index)
            .map(|(_, key)| key.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DegradationKind {
    /// Unambiguous failure (`alive == Some(false)`, dial handshake failures,
    /// or `WriteStall`): advances immediately on a fixed backup and may
    /// `Unfix` back to automatic probing when all backups are exhausted.
    Hard,
    /// Active transfer collapsed below `stall_min_bps`: switches only to a
    /// non-dead backup, respects `min_dwell_seconds`, and never `Unfix`es
    /// when backups are exhausted.
    SoftStall,
    /// Probe RTT exceeded `latency_threshold_ms` while alive: switches only
    /// to a confirmed-alive backup whose RTT is strictly healthier, respects
    /// `min_dwell_seconds`, and never `Unfix`es when backups are exhausted.
    SoftHighRtt { active_delay_ms: u32 },
}

#[derive(Debug, Default)]
struct EndpointHealthState {
    handshake_timeouts: u32,
    last_handshake_timeout: Option<Instant>,
    consecutive_high_rtt: u32,
    stalled_since: Option<Instant>,
    last_stall_sample_at: Option<Instant>,
    last_probe_check: Option<SystemTime>,
    last_alive: Option<bool>,
    last_delay_ms: Option<u32>,
}

#[derive(Debug, Clone)]
struct ConnProgress {
    up_total: u64,
    down_total: u64,
    last_at: SystemTime,
    active_transfer: bool,
}

/// Deterministic soft-degradation failover state machine + anonymized
/// per-endpoint telemetry aggregator.
pub(crate) struct RouteFailoverTracker {
    policy: RouteFailoverPolicy,
    /// `node_id` -> failover state (only multi-ingress nodes with >= 2 members).
    nodes: HashMap<String, NodeState>,
    /// `group_tag` -> `node_id` reverse index.
    group_to_node: HashMap<String, String>,
    /// `member_tag` -> `(node_id, endpoint_key)` reverse index.
    member_to_endpoint: HashMap<String, (String, String)>,
    /// `endpoint_key` -> `node_id` (for endpoints belonging to multi-ingress nodes).
    endpoint_to_node: HashMap<String, String>,
    /// Manually pinned `node_id` -> `endpoint_key`. Pinned nodes are never
    /// touched by automatic failover.
    pins: BTreeMap<String, String>,
    /// Currently selected `node_id` in the Engine (`None` evaluates all
    /// configured nodes in standalone unit tests).
    selected_node_id: Option<String>,
    /// Per-endpoint degradation counters.
    health: HashMap<String, EndpointHealthState>,
    /// Active connection byte trackers keyed by `(run_ms, conn_id)`.
    conns: HashMap<(u64, u64), ConnProgress>,
    /// Whether the host currently has no default network interface.
    offline: bool,
    /// Monotonic deadline until which post-wake zombie connection closures are ignored.
    wake_grace_until: Option<Instant>,
    /// Current telemetry aggregation window start.
    window_started_at: DateTime<Utc>,
    /// Per-endpoint telemetry buckets for the current open window.
    telemetry: BTreeMap<String, EndpointTelemetryBucket>,
    /// Most recent autonomously rotated clean 300s telemetry window, if undrained.
    completed_window: Option<CompletedTelemetryWindow>,
}

impl Default for RouteFailoverTracker {
    fn default() -> Self {
        Self::new(RouteFailoverPolicy::default(), Utc::now())
    }
}

impl RouteFailoverTracker {
    pub(crate) fn new(policy: RouteFailoverPolicy, now_utc: DateTime<Utc>) -> Self {
        Self {
            policy: policy.normalized(),
            nodes: HashMap::new(),
            group_to_node: HashMap::new(),
            member_to_endpoint: HashMap::new(),
            endpoint_to_node: HashMap::new(),
            pins: BTreeMap::new(),
            selected_node_id: None,
            health: HashMap::new(),
            conns: HashMap::new(),
            offline: false,
            wake_grace_until: None,
            window_started_at: now_utc,
            telemetry: BTreeMap::new(),
            completed_window: None,
        }
    }

    /// Reconfigures the tracker after a profile apply or policy update,
    /// preserving live backup selection and probe state when a node's primary
    /// and active ingress remain in the topology.
    pub(crate) fn configure(
        &mut self,
        policy: RouteFailoverPolicy,
        topologies: Vec<NodeFailoverTopology>,
        pins: BTreeMap<String, String>,
    ) {
        self.policy = policy.normalized();
        self.pins = pins;
        let old_nodes = std::mem::take(&mut self.nodes);
        self.group_to_node.clear();
        self.member_to_endpoint.clear();
        self.endpoint_to_node.clear();

        for topo in topologies {
            if topo.members.len() < 2 {
                continue;
            }
            self.group_to_node
                .insert(topo.group_tag.clone(), topo.node_id.clone());
            for (member_tag, endpoint_key) in &topo.members {
                self.member_to_endpoint.insert(
                    member_tag.clone(),
                    (topo.node_id.clone(), endpoint_key.clone()),
                );
                self.endpoint_to_node
                    .insert(endpoint_key.clone(), topo.node_id.clone());
            }
            let preserved = (!self.pins.contains_key(&topo.node_id))
                .then(|| old_nodes.get(&topo.node_id))
                .flatten()
                .and_then(|old| {
                    let same_primary = old.members.first().map(|(_, ep)| ep)
                        == topo.members.first().map(|(_, ep)| ep);
                    if !same_primary {
                        return None;
                    }
                    let active_ep = old.active_endpoint()?;
                    let new_idx = topo.members.iter().position(|(_, ep)| ep == active_ep)?;
                    Some((
                        new_idx,
                        old.fixed && new_idx > 0,
                        old.last_switched_at,
                        old.primary_healthy_since,
                    ))
                });
            let (active_index, fixed, last_switched_at, primary_healthy_since) =
                preserved.unwrap_or((0, false, None, None));
            self.nodes.insert(
                topo.node_id.clone(),
                NodeState {
                    node_id: topo.node_id,
                    group_tag: topo.group_tag,
                    members: topo.members,
                    active_index,
                    fixed,
                    last_switched_at,
                    primary_healthy_since,
                },
            );
        }
        self.health
            .retain(|ep, _| self.endpoint_to_node.contains_key(ep));
    }

    /// Returns `(group_tag, member_tag)` pairs for nodes currently fixed on a
    /// backup ingress so a runtime reload can re-apply group selections.
    pub(crate) fn fixed_selections(&self) -> Vec<(String, String)> {
        self.nodes
            .values()
            .filter(|n| n.fixed && !self.pins.contains_key(&n.node_id))
            .filter_map(|n| {
                n.members
                    .get(n.active_index)
                    .map(|(member_tag, _)| (n.group_tag.clone(), member_tag.clone()))
            })
            .collect()
    }

    /// Updates the manual pin map without resetting healthy failover state.
    pub(crate) fn set_pins(&mut self, pins: BTreeMap<String, String>) {
        self.pins = pins;
    }

    /// Updates which node is currently selected for traffic routing.
    pub(crate) fn set_selected_node(&mut self, selected: Option<String>) {
        self.selected_node_id = selected;
    }

    /// Clears transient per-connection/degradation state on stop or network move.
    pub(crate) fn reset_runtime_state(&mut self) {
        self.health.clear();
        self.conns.clear();
        self.offline = false;
        self.wake_grace_until = None;
        for node in self.nodes.values_mut() {
            node.active_index = 0;
            node.fixed = false;
            node.last_switched_at = None;
            node.primary_healthy_since = None;
        }
    }

    fn is_suppressed(&self, now: Instant) -> bool {
        self.offline || self.wake_grace_until.is_some_and(|until| now < until)
    }

    fn clear_transient_failure_counters(&mut self) {
        self.conns.clear();
        for h in self.health.values_mut() {
            h.handshake_timeouts = 0;
            h.last_handshake_timeout = None;
            h.consecutive_high_rtt = 0;
            h.stalled_since = None;
            h.last_stall_sample_at = None;
        }
    }

    /// Discards the open partial telemetry bucket and resets the window origin.
    pub(crate) fn discard_open_telemetry(&mut self, now_utc: DateTime<Utc>) {
        self.telemetry.clear();
        self.window_started_at = now_utc;
    }

    /// Autonomously rotates a completed clean 300s telemetry window (or drops
    /// a sleep-tainted open bucket) during periodic engine status refreshes.
    pub(crate) fn rotate_telemetry_if_due(&mut self, now_utc: DateTime<Utc>) {
        rotate_if_due(
            &mut self.telemetry,
            &mut self.window_started_at,
            &mut self.completed_window,
            now_utc,
        );
    }

    /// Handles an OS network transition: discards mixed/offline partial
    /// telemetry, and on a distinct network move resets failover state and
    /// emits `Unfix` actions for any previously fixed groups.
    pub(crate) fn on_network_transition(
        &mut self,
        distinct_move: bool,
        offline: bool,
        now_utc: DateTime<Utc>,
    ) -> Vec<FailoverAction> {
        let was_offline = self.offline;
        self.offline = offline;
        if offline || !was_offline || distinct_move {
            self.discard_open_telemetry(now_utc);
        }
        self.clear_transient_failure_counters();
        if !distinct_move {
            return Vec::new();
        }
        self.health.clear();
        let mut actions = Vec::new();
        for node in self.nodes.values_mut() {
            if node.fixed && !self.pins.contains_key(&node.node_id) {
                actions.push(FailoverAction::Unfix {
                    node_id: node.node_id.clone(),
                    group_tag: node.group_tag.clone(),
                    recovered_primary: false,
                });
            }
            node.active_index = 0;
            node.fixed = false;
            node.last_switched_at = None;
            node.primary_healthy_since = None;
        }
        actions
    }

    /// Discards open partial telemetry and transient connection state on system sleep.
    pub(crate) fn on_sleep(&mut self, now_utc: DateTime<Utc>) {
        self.clear_transient_failure_counters();
        self.discard_open_telemetry(now_utc);
    }

    /// Discards sleep-spanning partial telemetry and grants a post-wake grace
    /// window so zombie connection closures on wake do not trigger failovers.
    pub(crate) fn on_wake(&mut self, now: Instant, now_utc: DateTime<Utc>) {
        self.clear_transient_failure_counters();
        self.discard_open_telemetry(now_utc);
        self.wake_grace_until = Some(now + WAKE_GRACE_DURATION);
    }

    /// Synchronizes active index when Sail's own fallback group switches.
    pub(crate) fn on_group_switched(&mut self, group_tag: &str, to_member_tag: &str) {
        let Some(node_id) = self.group_to_node.get(group_tag).cloned() else {
            return;
        };
        if let Some(node) = self.nodes.get_mut(&node_id) {
            if let Some(idx) = node.members.iter().position(|(m, _)| m == to_member_tag) {
                node.active_index = idx;
            }
        }
    }

    /// Processes a `DialFailed` event from Sail (`Kinds::DIAL`).
    pub(crate) fn on_dial_failed(
        &mut self,
        failed: &DialFailed,
        now: Instant,
    ) -> Option<FailoverAction> {
        // Post-connect relay closes/resets (`DialStage::Transfer`), offline /
        // post-wake grace spans, and local OS unreachability errors are not
        // remote ingress dial failures.
        if failed.stage == "transfer"
            || self.is_suppressed(now)
            || is_local_unreachability_error(&failed.error)
        {
            return None;
        }
        let (node_id, endpoint_key) = self.resolve_chain_str(&failed.chain)?;
        let count = u32::try_from(failed.count.max(1)).unwrap_or(u32::MAX);
        let is_timeout = is_timeout_error(&failed.error);
        let is_handshake_failure = is_timeout || failed.stage == "handshake";

        let bucket = self.telemetry.entry(endpoint_key.clone()).or_default();
        bucket.attempts = bucket.attempts.saturating_add(count);
        if is_timeout {
            bucket.handshake_timeouts = bucket.handshake_timeouts.saturating_add(count);
        }

        let health = self.health.entry(endpoint_key.clone()).or_default();
        if is_handshake_failure {
            let within_window = health
                .last_handshake_timeout
                .is_some_and(|last| now.saturating_duration_since(last) <= HANDSHAKE_WINDOW);
            health.handshake_timeouts = if within_window {
                health.handshake_timeouts.saturating_add(count)
            } else {
                count
            };
            health.last_handshake_timeout = Some(now);
            if health.handshake_timeouts >= HANDSHAKE_TIMEOUT_TRIGGER {
                health.handshake_timeouts = 0;
                return self.evaluate_degradation(
                    &node_id,
                    &endpoint_key,
                    DegradationKind::Hard,
                    now,
                );
            }
        } else if !failed.more_to_try && count >= 2 {
            return self.evaluate_degradation(&node_id, &endpoint_key, DegradationKind::Hard, now);
        }
        None
    }

    /// Processes an interim or closed `ConnectionRecordSample` (`Kinds::CONNECTION`).
    pub(crate) fn on_connection_record(
        &mut self,
        sample: &ConnectionRecordSample,
        now: Instant,
    ) -> Option<FailoverAction> {
        let (node_id, endpoint_key) = self.resolve_chain_slice(&sample.chain)?;
        let key = (sample.run_ms, sample.id);
        let suppressed = self.is_suppressed(now);

        // Successful dial attempts are counted once on connection close;
        // failed dial attempts (`Outcome::DialFailed`) are already counted per
        // member attempt in `on_dial_failed` (`Kinds::DIAL`).
        if sample.is_closed && sample.outcome_ok && !suppressed {
            let bucket = self.telemetry.entry(endpoint_key.clone()).or_default();
            bucket.attempts = bucket.attempts.saturating_add(1);
            bucket.successes = bucket.successes.saturating_add(1);
        }

        let prev = self.conns.get(&key).cloned();
        let mut active_transfer = prev.as_ref().is_some_and(|p| p.active_transfer);
        let mut interval_bps: Option<u64> = None;

        let total_bytes = sample.down_total.saturating_add(sample.up_total);
        if let Some(prev) = &prev {
            let delta_down = sample.down_total.saturating_sub(prev.down_total);
            let delta_up = sample.up_total.saturating_sub(prev.up_total);
            let delta_bytes = delta_down.saturating_add(delta_up);
            let dt_ms = sample
                .at
                .duration_since(prev.last_at)
                .ok()
                .map(|dt| dt.as_millis());
            let valid_window = dt_ms.is_some_and(|ms| {
                (MIN_ACTIVE_SAMPLE_INTERVAL_MS..=MAX_ACTIVE_SAMPLE_INTERVAL_MS).contains(&ms)
            });
            if !valid_window || delta_bytes < MIN_ACTIVE_INTERVAL_BYTES {
                // Connection paused or sat idle on keep-alive: unlatch active
                // transfer state until a fresh >= 16 KiB burst arrives.
                active_transfer = false;
            } else if delta_bytes >= ACTIVE_TRANSFER_BURST_BYTES {
                active_transfer = true;
            }
            if let Some(ms) = dt_ms.filter(|_| valid_window && !suppressed) {
                if sample.down_total >= MIN_THROUGHPUT_FLOW_DOWN_BYTES
                    && delta_down >= MIN_THROUGHPUT_INTERVAL_DOWN_BYTES
                {
                    let down_bps = ((delta_down as u128) * 1000) / ms;
                    let down_bps = u64::try_from(down_bps).unwrap_or(u64::MAX);
                    self.telemetry
                        .entry(endpoint_key.clone())
                        .or_default()
                        .push_download_bps(down_bps, delta_down);
                }
                if active_transfer && delta_bytes >= MIN_ACTIVE_INTERVAL_BYTES {
                    let bps = ((delta_bytes as u128) * 1000) / ms;
                    interval_bps = Some(u64::try_from(bps).unwrap_or(u64::MAX));
                }
            }
        } else if total_bytes >= ACTIVE_TRANSFER_MIN_BYTES {
            active_transfer = true;
        }

        if sample.is_closed {
            self.conns.remove(&key);
        } else {
            if self.conns.len() >= MAX_TRACKED_CONNECTIONS && !self.conns.contains_key(&key) {
                // Evict one arbitrary entry to keep memory strictly bounded.
                if let Some(evict) = self.conns.keys().next().copied() {
                    self.conns.remove(&evict);
                }
            }
            self.conns.insert(
                key,
                ConnProgress {
                    up_total: sample.up_total,
                    down_total: sample.down_total,
                    last_at: sample.at,
                    active_transfer,
                },
            );
        }

        if suppressed {
            return None;
        }

        // WriteStall on an active connection is an unambiguous degradation signal.
        if sample.is_write_stall && total_bytes > 0 {
            self.telemetry
                .entry(endpoint_key.clone())
                .or_default()
                .stall_events = self
                .telemetry
                .entry(endpoint_key.clone())
                .or_default()
                .stall_events
                .saturating_add(1);
            return self.evaluate_degradation(&node_id, &endpoint_key, DegradationKind::Hard, now);
        }

        // Soft throughput collapse: only evaluated for active transfers, never
        // for idle or low-byte keepalive/heartbeat connections.
        if let Some(bps) = interval_bps {
            let health = self.health.entry(endpoint_key.clone()).or_default();
            if bps < self.policy.stall_min_bps {
                let max_gap = Duration::from_millis(MAX_ACTIVE_SAMPLE_INTERVAL_MS as u64);
                if health
                    .last_stall_sample_at
                    .is_some_and(|last| now.saturating_duration_since(last) > max_gap)
                {
                    health.stalled_since = None;
                }
                health.last_stall_sample_at = Some(now);
                let started = *health.stalled_since.get_or_insert(now);
                let window = Duration::from_secs(self.policy.stall_window_seconds);
                if now.saturating_duration_since(started) >= window {
                    health.stalled_since = None;
                    health.last_stall_sample_at = None;
                    self.telemetry
                        .entry(endpoint_key.clone())
                        .or_default()
                        .stall_events = self
                        .telemetry
                        .entry(endpoint_key.clone())
                        .or_default()
                        .stall_events
                        .saturating_add(1);
                    return self.evaluate_degradation(
                        &node_id,
                        &endpoint_key,
                        DegradationKind::SoftStall,
                        now,
                    );
                }
            } else {
                health.stalled_since = None;
                health.last_stall_sample_at = None;
            }
        }
        None
    }

    /// Processes a runtime `groups()` health snapshot, recording RTT telemetry
    /// and checking both high-RTT degradation and primary recovery hysteresis.
    pub(crate) fn on_groups_snapshot(
        &mut self,
        groups: &[GroupInfo],
        now: Instant,
    ) -> Vec<FailoverAction> {
        if self.is_suppressed(now) {
            return Vec::new();
        }
        let mut actions = Vec::new();
        for group in groups {
            let Some(node_id) = self.group_to_node.get(&group.tag).cloned() else {
                continue;
            };
            let active_tag_for_node = self
                .nodes
                .get(&node_id)
                .and_then(|n| n.members.get(n.active_index))
                .map(|(tag, _)| tag.as_str());
            let mut active_is_fresh_probe = false;

            // Record latest member health and deduplicated RTT telemetry once
            // per distinct `last_check` probe timestamp.
            for member in &group.members {
                if let Some((_, ep)) = self.member_to_endpoint.get(&member.tag) {
                    let health = self.health.entry(ep.clone()).or_default();
                    health.last_alive = member.alive;
                    health.last_delay_ms = member.delay_ms;
                    let is_fresh_probe =
                        member.last_check.is_some() && health.last_probe_check != member.last_check;
                    if is_fresh_probe {
                        health.last_probe_check = member.last_check;
                        if active_tag_for_node == Some(member.tag.as_str()) {
                            active_is_fresh_probe = true;
                        }
                        if let Some(delay_ms) = member.delay_ms {
                            self.telemetry
                                .entry(ep.clone())
                                .or_default()
                                .push_rtt(delay_ms);
                        }
                    }
                }
            }
            if self.pins.contains_key(&node_id) {
                continue;
            }
            if self
                .selected_node_id
                .as_deref()
                .is_some_and(|selected| selected != node_id)
            {
                continue;
            }
            let Some(node) = self.nodes.get(&node_id).cloned() else {
                continue;
            };
            let Some((active_tag, active_ep)) = node.members.get(node.active_index) else {
                continue;
            };

            // 1. Check active ingress health (unhealthy or sustained high RTT).
            if let Some(member) = group.members.iter().find(|m| &m.tag == active_tag) {
                if member.alive == Some(false) {
                    if let Some(action) =
                        self.evaluate_degradation(&node_id, active_ep, DegradationKind::Hard, now)
                    {
                        actions.push(action);
                        continue;
                    }
                } else if active_is_fresh_probe && member.alive == Some(true) {
                    if let Some(delay_ms) = member.delay_ms {
                        let threshold = self.policy.latency_threshold_ms(active_ep);
                        let health = self.health.entry(active_ep.clone()).or_default();
                        if delay_ms > threshold {
                            health.consecutive_high_rtt =
                                health.consecutive_high_rtt.saturating_add(1);
                            if health.consecutive_high_rtt >= HIGH_RTT_TRIGGER {
                                health.consecutive_high_rtt = 0;
                                if let Some(action) = self.evaluate_degradation(
                                    &node_id,
                                    active_ep,
                                    DegradationKind::SoftHighRtt {
                                        active_delay_ms: delay_ms,
                                    },
                                    now,
                                ) {
                                    actions.push(action);
                                    continue;
                                }
                            }
                        } else {
                            health.consecutive_high_rtt = 0;
                        }
                    }
                }
            }

            // 2. If failed over to a backup, check primary recovery hysteresis.
            if node.active_index > 0 {
                let (primary_tag, primary_ep) = &node.members[0];
                let primary_threshold = self.policy.latency_threshold_ms(primary_ep);
                // Recovery threshold is strictly tighter (80% of switch-away
                // threshold) to prevent oscillation.
                let recover_threshold = (primary_threshold.saturating_mul(80) / 100).max(1);
                let primary_ok = group
                    .members
                    .iter()
                    .find(|m| &m.tag == primary_tag)
                    .is_some_and(|m| {
                        m.alive == Some(true)
                            && m.delay_ms.is_some_and(|ms| ms <= recover_threshold)
                    });
                let hysteresis = Duration::from_secs(self.policy.recovery_hysteresis_seconds);
                let dwell_ok = node
                    .last_switched_at
                    .is_none_or(|at| now.saturating_duration_since(at) >= hysteresis);

                if let Some(node_mut) = self.nodes.get_mut(&node_id) {
                    if primary_ok {
                        let healthy_since = *node_mut.primary_healthy_since.get_or_insert(now);
                        if dwell_ok && now.saturating_duration_since(healthy_since) >= hysteresis {
                            node_mut.active_index = 0;
                            node_mut.fixed = false;
                            node_mut.last_switched_at = Some(now);
                            node_mut.primary_healthy_since = None;
                            actions.push(FailoverAction::Unfix {
                                node_id: node_id.clone(),
                                group_tag: node_mut.group_tag.clone(),
                                recovered_primary: true,
                            });
                        }
                    } else {
                        node_mut.primary_healthy_since = None;
                    }
                }
            }
        }
        actions
    }

    /// Drains anonymized per-endpoint telemetry samples for any completed 300s
    /// window and the current open window (if clean and within bounds).
    pub(crate) fn drain_telemetry(&mut self, now_utc: DateTime<Utc>) -> Vec<RouteTelemetrySample> {
        drain_windows(
            &mut self.telemetry,
            &mut self.window_started_at,
            &mut self.completed_window,
            now_utc,
        )
    }

    fn evaluate_degradation(
        &mut self,
        node_id: &str,
        endpoint_key: &str,
        kind: DegradationKind,
        now: Instant,
    ) -> Option<FailoverAction> {
        // Manual pin keeps 100% priority.
        if self.pins.contains_key(node_id) {
            return None;
        }
        if self
            .selected_node_id
            .as_deref()
            .is_some_and(|selected| selected != node_id)
        {
            return None;
        }
        let hard = matches!(kind, DegradationKind::Hard);
        let (active_index, members) = {
            let node = self.nodes.get(node_id)?;
            if node.active_endpoint() != Some(endpoint_key) {
                return None;
            }
            let min_dwell = Duration::from_secs(self.policy.min_dwell_seconds);
            let in_cooldown = node
                .last_switched_at
                .is_some_and(|at| now.saturating_duration_since(at) < min_dwell);

            // Soft degradations strictly respect `min_dwell_seconds` to prevent
            // flapping. Hard failures on a `fixed` backup are allowed to advance
            // immediately so we never deadlock on a broken fixed backup.
            if in_cooldown && !(hard && node.fixed) {
                return None;
            }
            (node.active_index, node.members.clone())
        };

        let candidate = ((active_index + 1)..members.len()).find(|&idx| {
            let (_, cand_ep) = &members[idx];
            self.is_candidate_eligible(cand_ep, kind)
        });

        let node = self.nodes.get_mut(node_id)?;
        if let Some(next_index) = candidate {
            let (next_member_tag, next_endpoint_key) = node.members[next_index].clone();
            let previous_endpoint_key = endpoint_key.to_string();
            node.active_index = next_index;
            node.fixed = true;
            node.last_switched_at = Some(now);
            node.primary_healthy_since = None;
            return Some(FailoverAction::SelectBackup {
                node_id: node.node_id.clone(),
                group_tag: node.group_tag.clone(),
                member_tag: next_member_tag,
                endpoint_key: next_endpoint_key,
                previous_endpoint_key,
            });
        }

        // All backups exhausted while fixed on a genuinely broken backup:
        // unfix so Sail's automatic health check takes over rather than staying
        // stuck on the last broken backup. Soft degradations (where the current
        // ingress is still alive and no healthier candidate exists) stay put so
        // multi-hop nodes never oscillate every `min_dwell_seconds`.
        if hard && node.fixed {
            node.active_index = 0;
            node.fixed = false;
            node.last_switched_at = Some(now);
            node.primary_healthy_since = None;
            return Some(FailoverAction::Unfix {
                node_id: node.node_id.clone(),
                group_tag: node.group_tag.clone(),
                recovered_primary: false,
            });
        }
        None
    }

    fn is_candidate_eligible(&self, candidate_ep: &str, kind: DegradationKind) -> bool {
        let cand_health = self.health.get(candidate_ep);
        match kind {
            DegradationKind::Hard | DegradationKind::SoftStall => {
                cand_health.and_then(|h| h.last_alive) != Some(false)
            }
            DegradationKind::SoftHighRtt { active_delay_ms } => {
                if cand_health.and_then(|h| h.last_alive) != Some(true) {
                    return false;
                }
                let Some(cand_delay_ms) = cand_health.and_then(|h| h.last_delay_ms) else {
                    return false;
                };
                if cand_delay_ms >= active_delay_ms {
                    return false;
                }
                let cand_threshold = self.policy.latency_threshold_ms(candidate_ep);
                cand_delay_ms <= cand_threshold
                    || (active_delay_ms.saturating_sub(cand_delay_ms) >= 100
                        && u64::from(cand_delay_ms) * 100 <= u64::from(active_delay_ms) * 75)
            }
        }
    }

    fn resolve_chain_str(&self, chain: &str) -> Option<(String, String)> {
        chain
            .rsplit('>')
            .find_map(|tag| self.member_to_endpoint.get(tag.trim()).cloned())
    }

    fn resolve_chain_slice(&self, chain: &[String]) -> Option<(String, String)> {
        chain
            .iter()
            .rev()
            .find_map(|tag| self.member_to_endpoint.get(tag).cloned())
    }
}

#[cfg(test)]
#[path = "route_failover_tests.rs"]
mod tests;
