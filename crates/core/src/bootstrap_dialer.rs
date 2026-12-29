//! Ephemeral headless `sail::embed::Instance` dialer for Level 2 out-of-band
//! control-plane bootstrap relays (#1084).
//!
//! Opens raw TCP streams through up to three cached proxy ingresses (preferring
//! `Healthy` entries from route-dispatch cache) with no TUN inbound, no local
//! listening port, no rule-set downloads, and automatic idle teardown.

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use sail::embed::{Address, Config, DialStream, Instance, Options, RunDir, Threads};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::task::JoinSet;

use crate::config::SocketProtect;
use crate::physical_net::{detect_snapshot, is_virtual_tunnel_interface, PhysicalNetSnapshot};
use crate::profile::{self, Node, Profile, Routing, RoutingAction, Selection};
use crate::request::RoutingMode;
use crate::translate;

/// Maximum candidate ingresses raced concurrently per bootstrap dial.
pub const MAX_BOOTSTRAP_CANDIDATES: usize = 3;
/// Default handshake budget per candidate ingress.
pub const DEFAULT_DIAL_TIMEOUT: Duration = Duration::from_secs(5);
/// Default idle lifetime before stopping the ephemeral `sail` instance.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Input configuration for [`BootstrapDialer`].
#[derive(Clone)]
pub struct BootstrapConfig {
    /// Raw profile JSON previously accepted by a core (`saved-profile.json`).
    pub profile_raw: Vec<u8>,
    /// `(node_id, endpoint_key)` pairs marked healthy in `entry-route-cache.json`.
    pub preferred_healthy: Vec<(String, String)>,
    /// Secondary `(node_id, endpoint_key)` pairs from `entry-route-cache.json`.
    pub preferred_other: Vec<(String, String)>,
    /// Maximum number of candidate ingresses selected (clamped to `1..=3`).
    pub max_candidates: usize,
    /// Per-attempt dial budget.
    pub dial_timeout: Duration,
    /// Idle delay after the last relayed stream drops before stopping `sail`.
    pub idle_timeout: Duration,
    /// Optional platform socket protection hook (Android `:tunnel` / iOS).
    pub socket_protect: Option<SocketProtect>,
    /// Optional explicit physical interface name (rejected if virtual).
    pub interface_override: Option<String>,
}

impl BootstrapConfig {
    pub fn new(profile_raw: Vec<u8>) -> Self {
        Self {
            profile_raw,
            preferred_healthy: Vec::new(),
            preferred_other: Vec::new(),
            max_candidates: MAX_BOOTSTRAP_CANDIDATES,
            dial_timeout: DEFAULT_DIAL_TIMEOUT,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            socket_protect: None,
            interface_override: None,
        }
    }
}

/// Selected bootstrap candidate metadata (no credentials included).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedCandidate {
    pub node_id: String,
    pub endpoint_key: String,
    pub protocol: String,
    pub outbound_tag: String,
}

/// Prepared minimal headless `sail` configuration and ordered candidate tags.
#[derive(Debug)]
struct PreparedPlan {
    sail_json: String,
    candidates: Vec<SelectedCandidate>,
    #[cfg_attr(not(any(target_os = "ios", test)), allow(dead_code))]
    all_loopback: bool,
}

struct LiveInstance {
    instance: Instance,
    candidates: Vec<SelectedCandidate>,
    generation: u64,
    active_streams: Arc<AtomicUsize>,
    last_used: Arc<Mutex<Instant>>,
}

struct DialerState {
    config: Option<BootstrapConfig>,
    live: Option<Arc<LiveInstance>>,
    generation: u64,
}

/// Ephemeral `sail` bootstrap dialer with bounded candidate racing and idle
/// instance teardown.
#[derive(Clone)]
pub struct BootstrapDialer {
    inner: Arc<DialerInner>,
}

struct DialerInner {
    state: Mutex<DialerState>,
    lifecycle: tokio::sync::Mutex<()>,
    reaper_epoch: AtomicU64,
    #[cfg(test)]
    allow_loopback_profile: std::sync::atomic::AtomicBool,
}

/// Wrapper keeping `active_streams` and `last_used` accurate so the idle
/// reaper never tears down an instance with an active SSE or HTTPS relay.
pub struct BootstrapStream {
    inner: DialStream,
    active_streams: Arc<AtomicUsize>,
    last_used: Arc<Mutex<Instant>>,
}

impl Drop for BootstrapStream {
    fn drop(&mut self) {
        *self.last_used.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
        self.active_streams.fetch_sub(1, Ordering::SeqCst);
    }
}

impl AsyncRead for BootstrapStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for BootstrapStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

struct ProtectPlatform(SocketProtect);

impl sail::embed::Platform for ProtectPlatform {
    fn log(&self, line: &str) {
        tracing::debug!(target: "sail", "{line}");
    }

    fn protects_sockets(&self) -> bool {
        true
    }

    fn protect_socket(&self, fd: i32) -> io::Result<()> {
        self.0.protect(fd)
    }
}

impl Default for BootstrapDialer {
    fn default() -> Self {
        Self::new()
    }
}

impl BootstrapDialer {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(DialerInner {
                state: Mutex::new(DialerState {
                    config: None,
                    live: None,
                    generation: 0,
                }),
                lifecycle: tokio::sync::Mutex::new(()),
                reaper_epoch: AtomicU64::new(0),
                #[cfg(test)]
                allow_loopback_profile: std::sync::atomic::AtomicBool::new(false),
            }),
        }
    }

    /// Replaces the cached bootstrap configuration; the next dial starts a
    /// fresh headless instance if candidates changed.
    pub fn update_config(&self, config: Option<BootstrapConfig>) {
        let stale = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            st.generation = st.generation.wrapping_add(1);
            st.config = config;
            st.live.take()
        };
        if let Some(live) = stale {
            spawn_stop(live.instance.clone());
        }
    }

    /// Returns `true` when a bootstrap profile configuration is loaded.
    pub fn is_configured(&self) -> bool {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .config
            .is_some()
    }

    /// Returns `true` when an ephemeral `sail` instance is currently alive.
    pub fn is_running(&self) -> bool {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .live
            .is_some()
    }

    /// Stops any live instance so the next dial re-binds to the new physical
    /// network interface.
    pub fn notify_network_changed(&self) {
        let stale = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            st.generation = st.generation.wrapping_add(1);
            st.live.take()
        };
        if let Some(live) = stale {
            spawn_stop(live.instance.clone());
        }
    }

    /// Stops any live instance and awaits teardown.
    pub async fn stop(&self) {
        let stale = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            st.generation = st.generation.wrapping_add(1);
            st.live.take()
        };
        if let Some(live) = stale {
            let _ = live.instance.stop().await;
        }
    }

    /// Opens a raw TCP stream to `(host, port)` through the fastest responding
    /// cached proxy ingress (up to 3 raced concurrently).
    pub async fn dial_tcp(
        &self,
        host: &str,
        port: u16,
        timeout: Duration,
    ) -> io::Result<BootstrapStream> {
        let (live, dial_timeout, idle_timeout) = self.ensure_instance().await?;
        let budget = timeout.min(dial_timeout);
        if live.candidates.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "bootstrap relay has no candidate ingresses",
            ));
        }

        // Increment before dialing so idle teardown cannot race stream handoff.
        live.active_streams.fetch_add(1, Ordering::SeqCst);
        let mut set = JoinSet::new();
        for cand in &live.candidates {
            let instance = live.instance.clone();
            let tag = cand.outbound_tag.clone();
            let host = host.to_string();
            set.spawn(async move {
                let target = Address::Domain(host, port);
                instance.dial_tcp(&tag, target, budget).await
            });
        }

        let mut last_err = None;
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok(Ok(stream)) => {
                    *live.last_used.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
                    // Dropping `set` aborts remaining losing dials.
                    self.schedule_idle_reaper(live.clone(), idle_timeout);
                    return Ok(BootstrapStream {
                        inner: stream,
                        active_streams: live.active_streams.clone(),
                        last_used: live.last_used.clone(),
                    });
                }
                Ok(Err(err)) => last_err = Some(err.to_string()),
                Err(join_err) => last_err = Some(join_err.to_string()),
            }
        }
        *live.last_used.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
        live.active_streams.fetch_sub(1, Ordering::SeqCst);
        self.schedule_idle_reaper(live, idle_timeout);
        Err(io::Error::other(format!(
            "bootstrap relay failed on all candidates: {}",
            last_err.unwrap_or_else(|| "unknown error".into())
        )))
    }

    async fn ensure_instance(&self) -> io::Result<(Arc<LiveInstance>, Duration, Duration)> {
        let _guard = self.inner.lifecycle.lock().await;
        let (config, existing, gen) = {
            let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(cfg) = st.config.clone() else {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "no saved proxy profile available for bootstrap relay",
                ));
            };
            (cfg, st.live.clone(), st.generation)
        };
        if let Some(live) = existing {
            if live.generation == gen {
                *live.last_used.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
                return Ok((live, config.dial_timeout, config.idle_timeout));
            }
        }

        let snapshot = self.snapshot();
        #[cfg(test)]
        let skip_validate = self.inner.allow_loopback_profile.load(Ordering::Relaxed);
        #[cfg(not(test))]
        let skip_validate = false;
        let plan = build_plan_inner(&config, &snapshot, skip_validate)?;
        let mut options = Options::new()
            .run_dir(RunDir::Off)
            .threads(Threads::One)
            .log_lines(0)
            .stop_within(Duration::from_secs(2));
        if cfg!(target_os = "android") {
            if let Some(protect) = config.socket_protect.clone() {
                options = options.platform(Arc::new(ProtectPlatform(protect)));
            }
        }
        let instance = Instance::new(options)
            .map_err(|e| io::Error::other(format!("bootstrap sail init: {e}")))?;
        #[cfg(target_os = "ios")]
        if !plan.all_loopback {
            let iface_name = config
                .interface_override
                .clone()
                .filter(|n| !is_virtual_tunnel_interface(n))
                .or_else(|| snapshot.physical_default.as_ref().map(|p| p.name.clone()));
            if let Some(name) = iface_name {
                let net = crate::mobile::NetworkState::new(name, crate::mobile::NetworkKind::Other);
                if let Ok(json) = serde_json::to_string(&net) {
                    let _ = instance.set_network_state(&json);
                }
            }
        }
        instance
            .start(Config::Json(plan.sail_json))
            .await
            .map_err(|e| io::Error::other(format!("bootstrap sail start: {e}")))?;

        let live = Arc::new(LiveInstance {
            instance: instance.clone(),
            candidates: plan.candidates,
            generation: gen,
            active_streams: Arc::new(AtomicUsize::new(0)),
            last_used: Arc::new(Mutex::new(Instant::now())),
        });
        let committed = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.generation == gen {
                st.live = Some(live.clone());
                true
            } else {
                false
            }
        };
        if !committed {
            let _ = instance.stop().await;
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "bootstrap relay config changed during startup",
            ));
        }
        self.schedule_idle_reaper(live.clone(), config.idle_timeout);
        Ok((live, config.dial_timeout, config.idle_timeout))
    }

    fn schedule_idle_reaper(&self, live: Arc<LiveInstance>, idle_timeout: Duration) {
        let epoch = self.inner.reaper_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        let inner = self.inner.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(idle_timeout).await;
                if inner.reaper_epoch.load(Ordering::SeqCst) != epoch {
                    return;
                }
                let active = live.active_streams.load(Ordering::SeqCst);
                let elapsed = live
                    .last_used
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .elapsed();
                if active > 0 || elapsed < idle_timeout {
                    continue;
                }
                let should_stop = {
                    let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                    match st.live.as_ref() {
                        Some(current) if Arc::ptr_eq(current, &live) => {
                            st.live = None;
                            true
                        }
                        _ => false,
                    }
                };
                if should_stop {
                    let _ = live.instance.stop().await;
                }
                return;
            }
        });
    }

    fn snapshot(&self) -> PhysicalNetSnapshot {
        detect_snapshot()
    }

    #[cfg(test)]
    pub(crate) fn set_allow_loopback_profile(&self, allow: bool) {
        self.inner
            .allow_loopback_profile
            .store(allow, Ordering::Relaxed);
    }
}

fn spawn_stop(instance: Instance) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            let _ = instance.stop().await;
        });
    }
}

/// Selects up to `max_candidates` (clamped `1..=3`) cached ingresses,
/// prioritizing `preferred_healthy`, then `preferred_other`, then profile order,
/// preferring distinct nodes on the first pass.
fn select_ingresses(
    profile: &Profile,
    preferred_healthy: &[(String, String)],
    preferred_other: &[(String, String)],
    max_candidates: usize,
) -> Vec<(Node, profile::Ingress)> {
    let cap = max_candidates.clamp(1, MAX_BOOTSTRAP_CANDIDATES);
    let mut all: Vec<(&Node, &profile::Ingress)> = Vec::new();
    for node in &profile.nodes {
        for ingress in &node.ingresses {
            all.push((node, ingress));
        }
    }
    let mut ranked: Vec<(&Node, &profile::Ingress)> = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut push_match = |node_id: &str, endpoint_key: &str| {
        if let Some(&(node, ing)) = all
            .iter()
            .find(|(n, i)| n.id == node_id && i.endpoint_key == endpoint_key)
        {
            if seen.insert((node.id.clone(), ing.endpoint_key.clone())) {
                ranked.push((node, ing));
            }
        }
    };
    for (n, k) in preferred_healthy {
        push_match(n, k);
    }
    for (n, k) in preferred_other {
        push_match(n, k);
    }
    for (node, ing) in all {
        if seen.insert((node.id.clone(), ing.endpoint_key.clone())) {
            ranked.push((node, ing));
        }
    }

    // First pass: one ingress per node for failure-domain diversity.
    let mut chosen: Vec<(Node, profile::Ingress)> = Vec::new();
    let mut used_nodes: HashSet<String> = HashSet::new();
    let mut chosen_keys: HashSet<(String, String)> = HashSet::new();
    for &(node, ing) in &ranked {
        if chosen.len() >= cap {
            break;
        }
        if used_nodes.insert(node.id.clone()) {
            chosen_keys.insert((node.id.clone(), ing.endpoint_key.clone()));
            chosen.push((node.clone(), ing.clone()));
        }
    }
    // Second pass: fill remaining slots with backup ingresses.
    for &(node, ing) in &ranked {
        if chosen.len() >= cap {
            break;
        }
        if chosen_keys.insert((node.id.clone(), ing.endpoint_key.clone())) {
            chosen.push((node.clone(), ing.clone()));
        }
    }
    chosen
}

fn endpoint_is_loopback(ing: &profile::Ingress) -> bool {
    let target = if !ing.endpoint.ip.is_empty() {
        ing.endpoint.ip.as_str()
    } else {
        ing.endpoint.domain.as_str()
    };
    target.eq_ignore_ascii_case("localhost")
        || target.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

#[cfg(test)]
fn build_plan(
    config: &BootstrapConfig,
    snapshot: &PhysicalNetSnapshot,
) -> io::Result<PreparedPlan> {
    build_plan_inner(config, snapshot, false)
}

fn build_plan_inner(
    config: &BootstrapConfig,
    snapshot: &PhysicalNetSnapshot,
    allow_loopback_profile: bool,
) -> io::Result<PreparedPlan> {
    let profile = profile::parse(&config.profile_raw).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("bootstrap profile: {e}"),
        )
    })?;
    // Validate structure/credentials without blocking recovery if the cached
    // profile's refresh TTL expired during an outage.
    if !allow_loopback_profile {
        let validate_at = profile
            .generated_at
            .map(|dt| dt.with_timezone(&chrono::Utc))
            .unwrap_or_else(chrono::Utc::now);
        profile::validate(&profile, validate_at).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("bootstrap profile: {e}"),
            )
        })?;
    }

    let chosen = select_ingresses(
        &profile,
        &config.preferred_healthy,
        &config.preferred_other,
        config.max_candidates,
    );
    if chosen.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "bootstrap profile contains no usable ingresses",
        ));
    }
    let all_loopback = chosen.iter().all(|(_, ing)| endpoint_is_loopback(ing));

    // One synthetic single-ingress node per candidate suppresses fallback group
    // background URL probes and gives each candidate a direct dialable tag.
    let mut synthetic_nodes = Vec::with_capacity(chosen.len());
    let mut meta = Vec::with_capacity(chosen.len());
    for (idx, (node, mut ing)) in chosen.into_iter().enumerate() {
        let synthetic_id = format!("boot-{idx}");
        ing.role = "primary".into();
        ing.replica_ordinal = 0;
        meta.push((
            synthetic_id.clone(),
            node.id.clone(),
            ing.endpoint_key.clone(),
            ing.protocol.clone(),
        ));
        let mut single = node;
        single.id = synthetic_id;
        single.ingresses = vec![ing];
        synthetic_nodes.push(single);
    }
    let default_node_id = synthetic_nodes[0].id.clone();
    let subset = Profile {
        schema_version: profile.schema_version,
        revision: profile.revision,
        generated_at: profile.generated_at,
        expires_at: profile.expires_at,
        selection: Selection {
            mode: profile.selection.mode.clone(),
            default_node_id,
        },
        nodes: synthetic_nodes,
        routing: Routing {
            rule_sets: Vec::new(),
            rules: Vec::new(),
            final_action: RoutingAction {
                kind: "direct".into(),
                target: String::new(),
                node_id: String::new(),
            },
            block_notices: Vec::new(),
        },
        all_nodes_unsupported: false,
    };
    let opts = translate::Options {
        mode: RoutingMode::Rules,
        selected_node_id: None,
        pins: HashMap::new(),
        ingress_order: HashMap::new(),
        local_proxy: None,
        local_proxy_left_out: false,
        system_proxy_port: None,
        rule_sets: HashMap::new(),
        bypass_hosts: Vec::new(),
        health_check: translate::HealthCheck::default(),
        tun: None,
        log_level: String::new(),
    };
    let translation = translate::translate(&subset, &opts)
        .map_err(|e| io::Error::other(format!("bootstrap translate: {e}")))?;

    let mut candidates = Vec::with_capacity(meta.len());
    for (synthetic_id, node_id, endpoint_key, protocol) in meta {
        if let Some(outbound_tag) = translation.node_tags.get(&synthetic_id) {
            candidates.push(SelectedCandidate {
                node_id,
                endpoint_key,
                protocol,
                outbound_tag: outbound_tag.clone(),
            });
        }
    }

    let mut doc: serde_json::Value = serde_json::from_str(&translation.json)
        .map_err(|e| io::Error::other(format!("bootstrap JSON: {e}")))?;
    doc.as_object_mut().expect("object").remove("inbounds");
    let route = doc
        .get_mut("route")
        .and_then(serde_json::Value::as_object_mut)
        .expect("route object");
    route.remove("rule_set");
    route.remove("rules");

    if !all_loopback {
        if let Some(ref explicit) = config.interface_override {
            if is_virtual_tunnel_interface(explicit) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("refusing to bind bootstrap dialer to virtual interface {explicit}"),
                ));
            }
            route.insert("default_interface".into(), explicit.clone().into());
        } else if cfg!(not(any(target_os = "android", target_os = "ios"))) {
            if let Some(ref physical) = snapshot.physical_default {
                route.insert("default_interface".into(), physical.name.clone().into());
            } else if snapshot.default_route_is_virtual && config.socket_protect.is_none() {
                return Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "virtual TUN owns default route and no physical interface was found for bootstrap relay",
                ));
            } else {
                route.insert("auto_detect_interface".into(), true.into());
            }
        }
    }

    let sail_json = serde_json::to_string(&doc)
        .map_err(|e| io::Error::other(format!("bootstrap JSON encode: {e}")))?;
    Ok(PreparedPlan {
        sail_json,
        candidates,
        all_loopback,
    })
}

#[cfg(test)]
#[path = "bootstrap_dialer_tests.rs"]
mod tests;
