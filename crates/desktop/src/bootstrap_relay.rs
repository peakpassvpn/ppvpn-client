//! Adapter exposing `ppvpn_core::bootstrap_dialer::BootstrapDialer` as the
//! Level 2 [`ControlPlaneRelay`] for `ppvpn-account` (#1084).

use std::io;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use ppvpn_account::physical_net::PhysicalBindPolicy;
use ppvpn_account::relay::{ControlPlaneRelay, RelayFuture, RelayStream};
use ppvpn_account::route_dispatch::RouteHealthState;
use ppvpn_core::bootstrap_dialer::{BootstrapConfig, BootstrapDialer};

use crate::storage::SAVED_PROFILE_FILE;

struct RelayCacheState {
    dirty: bool,
    last_egress: Option<(Option<String>, bool)>,
}

/// Out-of-band bootstrap relay backed by `saved-profile.json` and
/// `entry-route-cache.json` inside `data_dir`.
pub(crate) struct BootstrapRelay {
    data_dir: String,
    api_origin: crate::bootstrap::ApiOriginCell,
    physical_policy: PhysicalBindPolicy,
    dialer: BootstrapDialer,
    state: Mutex<RelayCacheState>,
}

impl BootstrapRelay {
    pub(crate) fn new(
        data_dir: String,
        api_origin: crate::bootstrap::ApiOriginCell,
        physical_policy: PhysicalBindPolicy,
    ) -> Self {
        Self {
            data_dir,
            api_origin,
            physical_policy,
            dialer: BootstrapDialer::new(),
            state: Mutex::new(RelayCacheState {
                dirty: true,
                last_egress: None,
            }),
        }
    }

    /// Marks the cached profile, route-dispatch ranking, or egress interface
    /// as stale so the next bootstrap dial reloads fresh state.
    pub(crate) fn invalidate(&self) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.dirty = true;
            st.last_egress = None;
        }
        self.dialer.notify_network_changed();
    }

    /// Stops any live ephemeral `sail` instance cleanly.
    pub(crate) async fn stop(&self) {
        self.dialer.stop().await;
    }

    fn reload_if_needed(&self) -> io::Result<()> {
        let egress = self.physical_policy.resolve_bootstrap_egress();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (physical_interface, default_route_is_virtual) = match egress {
            Ok(pair) => pair,
            Err(err) => {
                st.dirty = true;
                st.last_egress = None;
                self.dialer.update_config(None);
                return Err(err);
            }
        };
        if !st.dirty
            && st.last_egress.as_ref().is_some_and(|prev| {
                prev.0 == physical_interface && prev.1 == default_route_is_virtual
            })
        {
            return Ok(());
        }
        st.dirty = false;
        st.last_egress = Some((physical_interface.clone(), default_route_is_virtual));

        let api_base = self.api_origin.get();
        let Some(saved) = crate::saved_profile::load(&self.data_dir, &api_base) else {
            self.dialer.update_config(None);
            return Ok(());
        };
        let mut config = BootstrapConfig::new((*saved.raw).clone());
        config.physical_interface = physical_interface;
        config.default_route_is_virtual = default_route_is_virtual;
        if let Some(cached) =
            crate::route_dispatch_cache::load_for_api_base(&self.data_dir, &api_base)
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
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn resolve_egress_for_test(&self) -> io::Result<(Option<String>, bool)> {
        self.reload_if_needed()?;
        Ok(self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_egress
            .clone()
            .expect("populated after reload_if_needed"))
    }
}

impl ControlPlaneRelay for BootstrapRelay {
    fn is_available(&self) -> bool {
        Path::new(&self.data_dir).join(SAVED_PROFILE_FILE).exists()
    }

    fn dial_tcp<'a>(&'a self, host: &'a str, port: u16, timeout: Duration) -> RelayFuture<'a> {
        Box::pin(async move {
            self.reload_if_needed()?;
            let stream = self.dialer.dial_tcp(host, port, timeout).await?;
            let boxed: Box<dyn RelayStream> = Box::new(stream);
            Ok::<_, io::Error>(boxed)
        })
    }

    fn notify_network_changed(&self) {
        self.invalidate();
    }
}
