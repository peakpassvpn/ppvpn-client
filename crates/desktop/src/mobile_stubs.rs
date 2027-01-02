//! Minimal compile-time stubs for desktop-only subsystems on Android and iOS.
//!
//! Mobile builds run the system VPN engine in the platform extension/service
//! process via [`crate::tunnel_mode::TunnelMode`] (`cores::PHONE == true`) and
//! never use the desktop privileged-service IPC (`service`, `enhanced`), OS
//! system-proxy writer (`sysproxy`, `compat`), desktop firewall kill switch
//! (`killswitch`), or host process/route conflict scanner (`detect` + `sysinfo`).

pub(crate) mod detect {
    /// Competing proxy or VPN tunnels and processes observed on the host.
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct ConflictReport {
        pub competitors: Vec<String>,
        pub observed: Vec<String>,
        pub fake_ip_interfaces: Vec<String>,
        pub foreign_default_route: Option<String>,
        pub fake_ip_dns: Vec<String>,
    }
}

pub(crate) mod killswitch {
    #[derive(Clone, Debug, Default)]
    pub(crate) struct KillSwitchCell(());

    impl KillSwitchCell {
        pub(crate) fn new(_enabled: bool) -> Self {
            Self(())
        }

        pub(crate) fn get(&self) -> bool {
            false
        }

        pub(crate) fn set(&self, _enabled: bool) {}
    }
}

pub(crate) mod service {
    pub(crate) trait ServiceApi: Send + Sync {
        fn set_api_origin(&self, _origin: crate::bootstrap::ApiOriginCell) {}
    }

    #[derive(Default)]
    pub(crate) struct ServiceClient(());

    impl ServiceClient {
        pub(crate) fn with_rule_set_hosts(self, _hosts: Vec<String>) -> Self {
            self
        }
    }

    impl ServiceApi for ServiceClient {}
}

pub(crate) mod sysproxy {
    use std::sync::Arc;

    pub(crate) trait SystemProxyWriter: Send + Sync {}

    struct NoopWriter;

    impl SystemProxyWriter for NoopWriter {}

    pub(crate) fn platform_writer() -> Arc<dyn SystemProxyWriter> {
        Arc::new(NoopWriter)
    }
}

pub(crate) mod compat {
    use std::sync::Arc;

    use crate::errors::{ClientError, ClientErrorInfo, ErrorCode};
    use crate::standard::StandardCore;
    use crate::sysproxy::SystemProxyWriter;
    use crate::{ClientConfig, ConnectionPhase};

    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    pub(crate) struct CompatState {
        pub phase: ConnectionPhase,
        pub reason: Option<ClientErrorInfo>,
        pub retryable: bool,
        pub proxy_was_foreign: bool,
        pub proxy_owner: Option<String>,
    }

    pub(crate) type StateSink = Arc<dyn Fn(CompatState) + Send + Sync>;
    pub(crate) type EndpointSink = Arc<dyn Fn(Option<(String, u16)>) + Send + Sync>;

    #[derive(Clone, Default)]
    pub(crate) struct Compat(());

    impl Compat {
        pub(crate) fn new(
            _config: &ClientConfig,
            _writer: Arc<dyn SystemProxyWriter>,
            _standard: StandardCore,
            _on_state: StateSink,
            _on_endpoint: EndpointSink,
        ) -> Self {
            Self(())
        }

        pub(crate) async fn connect(&self) -> Result<(), ClientError> {
            Err(ClientError::failed(
                ErrorCode::SystemProxyUnavailable,
                "SYSTEM_PROXY_UNSUPPORTED_OS",
            ))
        }

        pub(crate) async fn disconnect(&self) -> Result<(), ClientError> {
            Ok(())
        }

        pub(crate) async fn restore_leftovers(&self) {}

        pub(crate) async fn clear_stale_proxy(&self) {}

        pub(crate) async fn reconcile(&self) {}
    }
}

pub(crate) mod enhanced {
    use std::sync::Arc;

    use crate::core_ipc::{CoreStatus, CoreTraffic, CoreTransport};
    use crate::errors::{ClientError, ClientErrorInfo, ErrorCode};
    use crate::killswitch::KillSwitchCell;
    use crate::service::ServiceApi;
    use crate::standard::StandardCore;
    use crate::{ClientConfig, EnhancedState, PlatformHooks};

    pub(crate) type StateSink = Arc<dyn Fn(EnhancedState) + Send + Sync>;
    pub(crate) type ErrorSink = Arc<dyn Fn(ClientErrorInfo) + Send + Sync>;

    #[derive(Debug, Clone, Default)]
    pub(crate) struct EnhancedConfig {
        pub api_origin: Option<crate::bootstrap::ApiOriginCell>,
        pub routing: crate::routing::RoutingModeCell,
        pub ingress_pins: crate::ingress::PinsCell,
        pub route_dispatch: crate::route_dispatch::RouteDispatchCell,
        pub kill_switch: KillSwitchCell,
        pub selection: crate::session::SelectionSource,
        pub _desktop_only: (),
    }

    impl EnhancedConfig {
        pub(crate) fn from_client(_config: &ClientConfig) -> Self {
            Self::default()
        }
    }

    #[derive(Clone, Default)]
    pub(crate) struct Enhanced(());

    impl Enhanced {
        pub(crate) fn new(
            config: EnhancedConfig,
            _service: Arc<dyn ServiceApi>,
            _hooks: Arc<dyn PlatformHooks>,
            _standard: Option<StandardCore>,
            _on_state: StateSink,
            _on_error: ErrorSink,
        ) -> Self {
            let _ = (
                config.api_origin,
                config.routing,
                config.ingress_pins,
                config.route_dispatch,
                config.kill_switch,
                config.selection,
                config._desktop_only,
            );
            Self(())
        }

        pub(crate) fn network_changed(&self) {}

        pub(crate) async fn restore(&self) {}

        pub(crate) async fn set_profile(
            &self,
            _profile: &[u8],
            _revision: &str,
        ) -> Result<(), ClientError> {
            Ok(())
        }

        pub(crate) async fn reapply(&self) -> Result<(), ClientError> {
            Ok(())
        }

        pub(crate) async fn enable(&self) -> Result<(), ClientError> {
            Err(ClientError::failed(
                ErrorCode::ServiceUnavailable,
                "ENHANCED_MODE_DESKTOP_ONLY",
            ))
        }

        pub(crate) async fn set_kill_switch_live(&self, _enabled: bool) -> Result<(), ClientError> {
            Ok(())
        }

        pub(crate) async fn install_service(&self) -> Result<(), ClientError> {
            Err(ClientError::failed(
                ErrorCode::ServiceInstallFailed,
                "ENHANCED_MODE_DESKTOP_ONLY",
            ))
        }

        pub(crate) async fn take_over(&self) -> Result<(), ClientError> {
            Err(ClientError::failed(
                ErrorCode::ServiceBusy,
                "TAKE_OVER_NOT_AVAILABLE",
            ))
        }

        pub(crate) async fn retry(&self) -> Result<(), ClientError> {
            Err(ClientError::failed(
                ErrorCode::ServiceUnavailable,
                "ENHANCED_MODE_DESKTOP_ONLY",
            ))
        }

        pub(crate) async fn disable(&self) -> Result<(), ClientError> {
            Ok(())
        }

        pub(crate) async fn select_node(&self, _node_id: &str) -> Result<(), ClientError> {
            Ok(())
        }

        pub(crate) async fn pin_ingress_live(&self, _node_id: &str, _endpoint_key: Option<&str>) {}

        pub(crate) fn active_transport(&self) -> Option<Arc<dyn CoreTransport>> {
            None
        }

        pub(crate) async fn core_status(&self) -> Option<CoreStatus> {
            None
        }

        pub(crate) async fn traffic_sample(&self) -> Option<CoreTraffic> {
            None
        }

        pub(crate) async fn drain_route_telemetry(&self) -> Vec<ppvpn_core::RouteTelemetrySample> {
            Vec::new()
        }

        pub(crate) async fn drain_block_notices(&self) -> Vec<ppvpn_core::BlockNoticeEvent> {
            Vec::new()
        }

        pub(crate) async fn shutdown(&self) {}
    }
}
