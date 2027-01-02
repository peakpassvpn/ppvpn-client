//! The host's word on system sleep (docs/host-integration.md, 休眠与唤醒):
//! `sleep` and `wake` go to the running sail (embed `Instance::sleep` and
//! `wake`, libbox's `Pause` and `Wake`). From the first `sleep` of a run,
//! sail leaves its own detection of sleeps to the host, so a wake an
//! out-of-process desktop host misses (it quit or crashed meanwhile, or the
//! system did not sleep after all) would leave sail's timed checks waiting.
//! On desktop platforms a lease covers that: a `sleep` not followed by a
//! `wake` within [`LEASE`] of time awake (above sail's 120 s long-sleep
//! idle-carrier cleanup threshold) wakes sail by itself. Tokio's clock does
//! not run while the system sleeps (macOS, Linux), so the lease ends that
//! long after the real wake; where it does run, it ends at the wake. On
//! mobile platforms (`Ios`, `Android`) the engine runs in-process inside the
//! OS packet-tunnel lifecycle where `sleep` and `wake` come directly from
//! the system and the CPU can stay active while sleeping, so no synthetic
//! auto-wake lease is armed.

use std::sync::Mutex;
use std::time::Duration;

use tokio::task::JoinHandle;

use super::Inner;

/// How long a desktop `sleep` holds without a `wake`, in time awake. Kept
/// strictly above sail's 120 s long-sleep threshold so an orphaned IPC sleep
/// still sweeps idle multiplexed carriers on auto-wake.
pub(super) const LEASE: Duration = Duration::from_secs(180);

/// The lease of the last `sleep`, while it holds.
#[derive(Default)]
pub(super) struct SleepLease(Mutex<Option<JoinHandle<()>>>);

impl SleepLease {
    fn replace(&self, task: Option<JoinHandle<()>>) {
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = std::mem::replace(&mut *slot, task) {
            old.abort();
        }
    }

    /// Whether a lease holds (tests).
    #[cfg(test)]
    pub(super) fn holds(&self) -> bool {
        let slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        slot.as_ref().is_some_and(|task| !task.is_finished())
    }
}

impl Inner {
    pub(super) fn host_sleep(&self) {
        if !self.live().running {
            return;
        }
        if let Err(error) = self.runtime.sleep() {
            tracing::debug!(%error, "sleep not told");
            return;
        }
        self.route_failover
            .lock()
            .expect("route_failover")
            .on_sleep(chrono::Utc::now());
        tracing::info!("the system goes to sleep");
        if crate::mobile::mobile(self.config.platform) {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let weak = self.this.clone();
        self.sleep_lease.replace(Some(handle.spawn(async move {
            tokio::time::sleep(LEASE).await;
            let Some(inner) = weak.upgrade() else { return };
            tracing::warn!("no wake from the host since its sleep; waking");
            inner.tell_wake();
        })));
    }

    pub(super) fn host_wake(&self) {
        self.sleep_lease.replace(None);
        self.tell_wake();
    }

    fn tell_wake(&self) {
        // Not running, or no sleep told to this run: nothing to wake.
        match self.runtime.wake() {
            Ok(()) => {
                self.route_failover
                    .lock()
                    .expect("route_failover")
                    .on_wake(std::time::Instant::now(), chrono::Utc::now());
                tracing::info!("the system woke");
            }
            Err(error) => tracing::debug!(%error, "wake not told"),
        }
    }
}
