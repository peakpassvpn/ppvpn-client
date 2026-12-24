//! Desktop system sleep/wake observation via wall-clock drift.
//!
//! Default-interface and [`ppvpn_account::route_dispatch::NetworkType`] tracking
//! come directly from `ppvpn-core` (`Engine::network_kind()` and
//! `Event::NetworkChanged`), avoiding duplicate OS interface polling or name
//! heuristics in the host. This module only detects laptop sleep/wake jumps
//! when wall-clock elapsed time exceeds an awaited timer interval by more than
//! [`SLEEP_WAKE_DRIFT`], so waking onto the same Wi-Fi address still grants
//! Enhanced Mode its post-wake settle window and refreshes route-dispatch.

use std::sync::Weak;
use std::time::{Duration, SystemTime};

use crate::session::ClientRef;
use crate::Client;

/// Minimum excess wall-clock elapsed time beyond an awaited timer interval that
/// indicates the host OS suspended execution (laptop sleep / S3 / S0ix).
pub(crate) const SLEEP_WAKE_DRIFT: Duration = Duration::from_secs(15);

const WAKE_OBSERVER_INTERVAL: Duration = Duration::from_secs(10);

/// Returns `true` when wall-clock time advanced by more than `expected + SLEEP_WAKE_DRIFT`,
/// indicating the machine woke from system sleep while a timer was parked.
pub(crate) fn detected_system_wake(expected: Duration, wall_elapsed: Option<Duration>) -> bool {
    let Some(elapsed) = wall_elapsed else {
        return false;
    };
    elapsed > expected.saturating_add(SLEEP_WAKE_DRIFT)
}

/// Spawns the lightweight desktop sleep-wake drift observer on `Client`'s Tokio
/// runtime (production non-mobile builds only).
pub(crate) fn spawn_desktop_wake_observer(weak: Weak<Client>, handle: &tokio::runtime::Handle) {
    handle.spawn(async move {
        loop {
            let wall_before = SystemTime::now();
            tokio::time::sleep(WAKE_OBSERVER_INTERVAL).await;
            let woke = detected_system_wake(WAKE_OBSERVER_INTERVAL, wall_before.elapsed().ok());
            let Some(client) = ClientRef::upgrade(&weak) else {
                return;
            };
            if client.is_shut_down() {
                return;
            }
            if woke {
                tracing::info!("desktop wake observer: system sleep/wake jump detected");
                client.on_desktop_system_wake();
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sleep_wake_drift_threshold_ignores_normal_jitter_and_catches_suspend() {
        let base = Duration::from_secs(10);
        assert!(!detected_system_wake(base, None));
        assert!(!detected_system_wake(base, Some(Duration::from_secs(10))));
        assert!(!detected_system_wake(base, Some(base + SLEEP_WAKE_DRIFT)));
        assert!(detected_system_wake(
            base,
            Some(base + SLEEP_WAKE_DRIFT + Duration::from_millis(1))
        ));
    }
}
