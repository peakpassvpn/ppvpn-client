//! Adapter exposing `ppvpn_core::bootstrap_dialer::BootstrapDialer` as the
//! Level 2 [`ControlPlaneRelay`] for `ppvpn-account` (#1084).

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use ppvpn_account::relay::{ControlPlaneRelay, RelayFuture, RelayStream};
use ppvpn_account::route_dispatch::RouteHealthState;
use ppvpn_core::bootstrap_dialer::{BootstrapConfig, BootstrapDialer};

use crate::storage::SAVED_PROFILE_FILE;

/// Out-of-band bootstrap relay backed by `saved-profile.json` and
/// `entry-route-cache.json` inside `data_dir`.
pub(crate) struct BootstrapRelay {
    data_dir: String,
    api_base: String,
    dialer: BootstrapDialer,
    dirty: AtomicBool,
}

impl BootstrapRelay {
    pub(crate) fn new(data_dir: String, api_base: String) -> Self {
        Self {
            data_dir,
            api_base,
            dialer: BootstrapDialer::new(),
            dirty: AtomicBool::new(true),
        }
    }

    /// Marks the cached profile or route-dispatch ranking as stale so the next
    /// bootstrap dial reloads fresh state from disk.
    pub(crate) fn invalidate(&self) {
        self.dirty.store(true, Ordering::Release);
        self.dialer.notify_network_changed();
    }

    /// Stops any live ephemeral `sail` instance cleanly.
    pub(crate) async fn stop(&self) {
        self.dialer.stop().await;
    }

    fn reload_if_needed(&self) {
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return;
        }
        let Some(saved) = crate::saved_profile::load(&self.data_dir, &self.api_base) else {
            self.dialer.update_config(None);
            return;
        };
        let mut config = BootstrapConfig::new((*saved.raw).clone());
        if let Some(cached) =
            crate::route_dispatch_cache::load_for_api_base(&self.data_dir, &self.api_base)
        {
            for instance in &cached.dispatch.instances {
                let entries = std::iter::once(&instance.primary).chain(instance.backups.iter());
                for entry in entries {
                    let pair = (instance.node_id.clone(), entry.endpoint_key.clone());
                    if entry.health_state == RouteHealthState::Healthy {
                        config.preferred_healthy.push(pair);
                    } else {
                        config.preferred_other.push(pair);
                    }
                }
            }
        }
        self.dialer.update_config(Some(config));
    }
}

impl ControlPlaneRelay for BootstrapRelay {
    fn is_available(&self) -> bool {
        self.dialer.is_configured() || Path::new(&self.data_dir).join(SAVED_PROFILE_FILE).exists()
    }

    fn dial_tcp<'a>(&'a self, host: &'a str, port: u16, timeout: Duration) -> RelayFuture<'a> {
        Box::pin(async move {
            self.reload_if_needed();
            let stream = self.dialer.dial_tcp(host, port, timeout).await?;
            let boxed: Box<dyn RelayStream> = Box::new(stream);
            Ok::<_, io::Error>(boxed)
        })
    }

    fn notify_network_changed(&self) {
        self.dialer.notify_network_changed();
    }
}
