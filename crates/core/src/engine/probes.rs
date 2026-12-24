//! Entrance and availability probes (docs/host-integration.md, 4.5): the
//! Engine's checks around `crate::probe`, and their events.

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use super::{not_applied, tun, Error, Inner};
use crate::config::Role;
use crate::error::codes;
use crate::localdns::LocalDns;
use crate::probe::{self, Cancel, DefaultInterface, Net, SystemNet};
use crate::runtime::{Runtime, Target};
use crate::translate::DIRECT_TAG;
use crate::types::{
    AvailabilityResult, EntranceResult, ProbeAvailabilityRequest, ProbeEntrancesRequest,
};

/// Direct physical-interface probes for a running desktop `Role::Tun` instance:
/// TCP handshakes dial through Sail's `DIRECT_TAG` outbound (bound to the
/// physical default interface on macOS/Windows/Linux, bypassing the TUN split
/// routes without touching mobile `socket_protect`), and hostnames resolve via
/// `LocalDns`.
struct TunDirectNet<'a> {
    runtime: &'a dyn Runtime,
    local_dns: Option<Arc<LocalDns>>,
    timeout: Duration,
}

#[async_trait]
impl Net for TunDirectNet<'_> {
    async fn connect(&self, to: SocketAddr) -> io::Result<()> {
        match self
            .runtime
            .dial_tcp(DIRECT_TAG, Target::Addr(to), self.timeout)
            .await
        {
            Ok(_stream) => Ok(()),
            // If the runtime stopped between the check and the dial, fall back
            // to the plain OS socket (whose TUN routes are already gone).
            Err(err) if err.code == "not_running" => SystemNet::default().connect(to).await,
            Err(err) if err.code == "timeout" => {
                Err(io::Error::new(io::ErrorKind::TimedOut, err.to_string()))
            }
            Err(err) => Err(io::Error::other(err.to_string())),
        }
    }

    async fn ping(&self, to: IpAddr, timeout: Duration) -> Result<Duration, &'static str> {
        SystemNet::default().ping(to, timeout).await
    }

    async fn resolve(&self, host: &str) -> io::Result<Vec<IpAddr>> {
        match &self.local_dns {
            Some(dns) => dns.lookup_ips(host).await,
            None => SystemNet::default().resolve(host).await,
        }
    }
}

impl Inner {
    pub(super) fn uses_tun_direct_probes(&self) -> bool {
        self.config.role == Role::Tun && tun::desktop(self.config.platform) && self.live().running
    }

    pub(super) async fn probe_entrances_default(
        &self,
        request: ProbeEntrancesRequest,
    ) -> Result<Vec<EntranceResult>, Error> {
        if self.uses_tun_direct_probes() {
            let timeout = probe::timeout_of(request.timeout_ms, probe::ENTRANCE_TIMEOUT);
            let net = TunDirectNet {
                runtime: self.runtime.as_ref(),
                local_dns: self.local_dns(),
                timeout,
            };
            self.probe_entrances(request, &net).await
        } else {
            let net = SystemNet::protected(self.config.socket_protect.clone());
            self.probe_entrances(request, &net).await
        }
    }

    /// What is known of the default interface. Its source is `on_network`
    /// (sail's network events, E1b), not wired yet: until then it is
    /// Unknown, which probes as Present does; offline is Absent.
    pub(super) fn default_interface(&self) -> DefaultInterface {
        if self.live().offline {
            DefaultInterface::Absent
        } else {
            DefaultInterface::Unknown
        }
    }

    /// Every ingress of the applied profile's nodes (`request.node_ids`:
    /// only those), directly; running or not, as Go.
    pub(super) async fn probe_entrances(
        &self,
        request: ProbeEntrancesRequest,
        net: &dyn Net,
    ) -> Result<Vec<EntranceResult>, Error> {
        let profile = {
            let live = self.live();
            live.applied
                .as_ref()
                .map(|a| a.profile.clone())
                .ok_or_else(not_applied)?
        };
        let (results, events) = probe::probe_entrances(
            &profile,
            &request,
            self.default_interface(),
            net,
            &Cancel::never(),
        )
        .await?;
        for event in events {
            self.publish(event);
        }
        Ok(results)
    }

    /// A GET through the node's outbound, which is where its local proxy
    /// user leads. After the instance's LOCAL_PROXY_DISABLED check, as Go:
    /// PROFILE_NOT_APPLIED, then CORE_NOT_RUNNING.
    pub(super) async fn probe_availability(
        &self,
        request: ProbeAvailabilityRequest,
    ) -> Result<AvailabilityResult, Error> {
        let node_tags = {
            let live = self.live();
            let applied = live.applied.as_ref().ok_or_else(not_applied)?;
            if !live.running {
                return Err(Error::new(
                    codes::CORE_NOT_RUNNING,
                    true,
                    "the instance must be started before probing availability",
                ));
            }
            applied.translation.node_tags.clone()
        };
        let (result, event) = probe::probe_availability(
            self.runtime.as_ref(),
            &node_tags,
            &request,
            self.default_interface(),
            &Cancel::never(),
        )
        .await?;
        self.publish(event);
        Ok(result)
    }
}
