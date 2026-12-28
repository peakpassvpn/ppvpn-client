//! The network as sail sees it (one monitor, #214): NetworkChanged, the
//! offline state (Degraded{NoDefaultInterface}, probes failing fast with
//! NO_DEFAULT_INTERFACE) and, on a TUN instance, the host IPv6 re-probe
//! REPROBE_DELAY after the last change of a burst.
//!
//! On mobile the host pushes the network (`Engine::set_network_state`):
//! the engine keeps the last and gives it to sail at each start, and sail
//! reports it as it reports its own detection, so everything below is the
//! same on both.
//!
//! Transitional (rust-parity, "过渡实现"): the source is sail's network
//! watch (`Runtime::network_changes`), which keeps the latest change only.
//! A reader that falls behind sees a jump in `generation`; when the change's
//! `old` is not the network last seen, the step in between is replayed
//! from it, so offline-and-back still shows as both. Shorter blips inside
//! one jump are lost until sail::embed's bounded `Event::Network` lands.

use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use tokio::task::JoinHandle;

use super::Inner;
use crate::config::Role;
use crate::runtime::{NetworkChange, NetworkSnapshot};

/// How long the network must stay unchanged before the host's IPv6 path is
/// probed again (Go: ReprobeDelay): a burst of changes probes once.
pub(super) const REPROBE_DELAY: Duration = Duration::from_secs(2);
/// Maximum offline blip duration after which returning to the exact same
/// ephemeral network token preserves failover state instead of treating the
/// brief drop as a new network attachment.
pub(super) const BRIEF_OFFLINE_BLIP: Duration = Duration::from_secs(120);

/// What the Engine follows of sail's network.
#[derive(Default)]
pub(super) struct NetworkState {
    track: Mutex<Track>,
    /// The mobile host's last network, as sail's network state JSON.
    host: Mutex<Option<String>>,
}

#[derive(Default)]
struct Track {
    /// The last change's generation in this run (0 before the first: sail
    /// counts from 1 at each start).
    generation: u64,
    /// The network last seen in this run, from the start's snapshot or a
    /// change.
    last: Option<NetworkSnapshot>,
    /// Ephemeral per-process random-keyed token of the last online network.
    last_online_token: Option<u64>,
    /// Monotonic timestamp when the runtime most recently went offline.
    offline_since: Option<Instant>,
    /// The re-probe timer while it still sleeps; once it fires it leaves
    /// here, so a later change never cancels a re-probe under way.
    timer: Option<JoinHandle<()>>,
    /// Which arming the sleeping timer belongs to.
    armed: u64,
}

impl NetworkState {
    fn track(&self) -> MutexGuard<'_, Track> {
        self.track.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn host(&self) -> MutexGuard<'_, Option<String>> {
        self.host.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The default interface of `snapshot` as `on_network` takes it: none when
/// offline. Offline is sail's word only: before sail knows a network the
/// snapshot names no interface yet and is not offline.
fn interface(snapshot: &NetworkSnapshot) -> Option<(&str, u32)> {
    interface_if(snapshot, snapshot.offline)
}

fn interface_if(snapshot: &NetworkSnapshot, offline: bool) -> Option<(&str, u32)> {
    if offline {
        return None;
    }
    Some((
        snapshot.interface.as_deref().unwrap_or(""),
        snapshot.index.unwrap_or(0),
    ))
}

fn kind_if(snapshot: &NetworkSnapshot, offline: bool) -> Option<crate::mobile::NetworkKind> {
    if offline {
        None
    } else {
        snapshot.kind
    }
}

/// What says where the network is: offline, and which interface. Addresses
/// and the gateway may differ in a way that is no step of its own.
fn same_place(s: &NetworkSnapshot) -> (bool, Option<&str>, Option<u32>) {
    (s.offline, s.interface.as_deref(), s.index)
}

fn snapshot_ephemeral_token(snapshot: &NetworkSnapshot, offline: bool) -> Option<u64> {
    if offline || snapshot.offline {
        return None;
    }
    let iface = snapshot.interface.as_deref()?.trim();
    if iface.is_empty() {
        return None;
    }
    Some(crate::mobile::compute_ephemeral_network_token(
        iface,
        snapshot.index,
        snapshot.kind,
        &snapshot.addresses,
        snapshot.gateway,
    ))
}

fn address_families(addresses: &[String]) -> (bool, bool) {
    let mut has_v4 = false;
    let mut has_v6 = false;
    for raw in addresses {
        let ip_str = raw.trim().split_once('/').map_or(raw.trim(), |(ip, _)| ip);
        match ip_str.parse::<std::net::IpAddr>() {
            Ok(std::net::IpAddr::V4(v4)) if !v4.is_loopback() && !v4.is_unspecified() => {
                has_v4 = true;
            }
            Ok(std::net::IpAddr::V6(v6)) if !v6.is_loopback() && !v6.is_unspecified() => {
                has_v6 = true;
            }
            _ => {}
        }
    }
    (has_v4, has_v6)
}

/// Go's `default interface` line: `event=start|changed`, then the
/// interface, or `name=none`. Logs only address-family presence booleans—never
/// raw local or public IPv4/IPv6 addresses (#1087).
fn log_default_interface(event: &str, snapshot: &NetworkSnapshot) {
    match interface(snapshot) {
        Some((name, index)) => {
            let (has_ipv4, has_ipv6) = address_families(&snapshot.addresses);
            tracing::info!(event, name, index, has_ipv4, has_ipv6, "default interface");
        }
        None => tracing::info!(event, name = "none", "default interface"),
    }
}

impl Inner {
    /// The mobile host's network: kept for the next start, and given to
    /// the runtime now if it runs. One that stops in between misses it;
    /// its next start gives it again.
    pub(super) fn set_host_network(&self, state: &crate::mobile::NetworkState) {
        let json = serde_json::to_string(state).expect("network state");
        *self.network.host() = Some(json.clone());
        let running = {
            let live = self.live();
            live.running && !live.restarting
        };
        if running {
            if let Err(e) = self.runtime.set_network_state(&json) {
                tracing::warn!(error = %e, "host network not taken");
            }
        }
    }

    /// Whether the mobile host's last network reaches the IPv6 internet
    /// (`mobile::NetworkState::ipv6_route`): None before it pushed one, and
    /// offline.
    pub(super) fn host_ipv6_route(&self) -> Option<bool> {
        let json = self.network.host().clone()?;
        serde_json::from_str::<crate::mobile::NetworkState>(&json)
            .ok()?
            .ipv6_route()
    }

    /// At each start of the runtime, before its network is read: the mobile
    /// host's network, which sail goes by from now on in this run.
    fn give_host_network(&self) {
        let Some(json) = self.network.host().clone() else {
            return;
        };
        if let Err(e) = self.runtime.set_network_state(&json) {
            tracing::warn!(error = %e, "host network not taken");
        }
    }

    /// After a start: the network as sail has it now. Not a change, so no
    /// NetworkChanged; the offline state follows it. A change this run has
    /// already reported is newer than the snapshot and stays.
    pub(super) fn network_started(&self) {
        self.give_host_network();
        let mut track = self.network.track();
        if track.generation > 0 {
            return;
        }
        let snapshot = self.runtime.network();
        track.last = snapshot.clone();
        track.last_online_token = snapshot
            .as_ref()
            .and_then(|s| snapshot_ephemeral_token(s, s.offline));
        track.offline_since = snapshot
            .as_ref()
            .filter(|s| s.offline)
            .map(|_| Instant::now());
        drop(track);
        // sail's start returns with its first detection done: a known
        // interface, or offline (then `Restored`). A snapshot that knows
        // neither says nothing; it should not happen.
        match snapshot.filter(|s| s.offline || s.interface.is_some()) {
            Some(snapshot) => {
                log_default_interface("start", &snapshot);
                self.local_dns_network(&snapshot);
                let _ = self
                    .route_failover
                    .lock()
                    .expect("route_failover")
                    .on_network_transition(false, snapshot.offline, chrono::Utc::now());
                let mut live = self.live();
                live.offline = snapshot.offline;
                self.settle(&mut live);
            }
            None => tracing::warn!("sail started without knowing the network"),
        }
    }

    /// At stop or shutdown: the run's network goes with it. A sleeping
    /// re-probe is cancelled (one under way holds the operation lock and
    /// ends first), and the network is unknown again: offline no longer
    /// holds once sail no longer runs.
    /// Returns whether a re-probe was waiting (a full restart arms it again).
    pub(super) fn network_stopped(&self) -> bool {
        let waiting = {
            let mut track = self.network.track();
            let waiting = track.timer.take().map(|timer| timer.abort()).is_some();
            track.armed += 1;
            track.generation = 0;
            track.last = None;
            track.last_online_token = None;
            track.offline_since = None;
            waiting
        };
        let mut live = self.live();
        if live.offline {
            live.offline = false;
            self.settle(&mut live);
        }
        waiting
    }

    /// The active default interface's network kind while running, as Sail's
    /// monitor last reported it (`None` when stopped, offline, or unknown).
    pub(super) fn network_kind(&self) -> Option<crate::mobile::NetworkKind> {
        if !self.live().running {
            return None;
        }
        self.network
            .track()
            .last
            .as_ref()
            .filter(|s| !s.offline)
            .and_then(|s| s.kind)
    }

    /// Process-ephemeral randomly keyed token for the active online network
    /// (`None` when stopped or offline).
    pub(super) fn ephemeral_network_token(&self) -> Option<u64> {
        if !self.live().running {
            return None;
        }
        self.network
            .track()
            .last
            .as_ref()
            .and_then(|s| snapshot_ephemeral_token(s, s.offline))
    }

    /// One change from sail's network watch, while it runs.
    pub(super) fn on_network_change(self: &Arc<Self>, change: NetworkChange) {
        {
            let live = self.live();
            if !live.running || live.restarting {
                // Late, from a run that has stopped (or is being replaced:
                // the new run reads the network when it starts).
                return;
            }
        }
        // The change's kind decides offline (sail's one definition).
        let offline = change.change == "offline";
        let now_inst = Instant::now();
        let (missed, distinct_move) = {
            let mut track = self.network.track();
            let jumped = change.generation > track.generation + 1;
            let missed =
                jumped && track.last.as_ref().map(same_place) != Some(same_place(&change.old));
            if missed && change.old.offline && track.offline_since.is_none() {
                track.offline_since = Some(now_inst);
            }
            let new_token = snapshot_ephemeral_token(&change.new, offline);
            let distinct = match new_token {
                None => {
                    track.offline_since.get_or_insert(now_inst);
                    false
                }
                Some(tok) => {
                    let offline_dur = track
                        .offline_since
                        .take()
                        .map(|since| now_inst.saturating_duration_since(since));
                    let moved = match track.last_online_token {
                        None => false,
                        Some(prev) => {
                            prev != tok || offline_dur.is_some_and(|d| d >= BRIEF_OFFLINE_BLIP)
                        }
                    };
                    track.last_online_token = Some(tok);
                    moved
                }
            };
            track.generation = change.generation;
            track.last = Some(change.new.clone());
            (missed, distinct)
        };
        if missed {
            // The watch kept only this change: the step that led to `old`
            // happened unseen.
            log_default_interface("changed", &change.old);
            self.on_network_with_kind(
                interface(&change.old),
                kind_if(&change.old, change.old.offline),
            );
        }
        let failover_actions = self
            .route_failover
            .lock()
            .expect("route_failover")
            .on_network_transition(distinct_move, offline, chrono::Utc::now());
        if !failover_actions.is_empty() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let inner = self.clone();
                handle.spawn(async move {
                    for action in failover_actions {
                        inner.execute_failover_action(action).await;
                    }
                });
            }
        }
        log_default_interface("changed", &change.new);
        self.local_dns_network(&change.new);
        self.on_network_with_kind(
            interface_if(&change.new, offline),
            kind_if(&change.new, offline),
        );
        self.guard_check("network changed");
        self.arm_reprobe();
    }

    /// (Re)arms the host IPv6 re-probe on a TUN instance: REPROBE_DELAY
    /// after the last change. Only a timer that still sleeps is cancelled;
    /// a re-probe under way runs to its end, and the next waits for it on
    /// the operation lock. The re-probe itself skips while offline.
    pub(super) fn arm_reprobe(self: &Arc<Self>) {
        if self.config.role != Role::Tun {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let weak: Weak<Inner> = Arc::downgrade(self);
        let mut track = self.network.track();
        if let Some(previous) = track.timer.take() {
            previous.abort();
        }
        track.armed += 1;
        let armed = track.armed;
        track.timer = Some(handle.spawn(async move {
            tokio::time::sleep(REPROBE_DELAY).await;
            let Some(inner) = weak.upgrade() else { return };
            {
                let mut track = inner.network.track();
                if track.armed != armed {
                    return;
                }
                // Fired: no longer cancellable.
                track.timer = None;
            }
            inner.reprobe_host_ipv6().await;
        }));
    }
}

#[cfg(test)]
#[path = "network_tests.rs"]
mod tests;
