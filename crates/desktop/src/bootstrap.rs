//! Runtime L3 connection bootstrap code support (`ppvpn://bootstrap`, #1098):
//! startup reload of `bootstrap-override.json`, live hot-switching of the
//! control-plane and write-only telemetry origins without restarting the host
//! process, and dynamic `allowed_rule_set_hosts` propagation across all cores.

use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};
use std::time::SystemTime;

use ppvpn_account::bootstrap_code::{
    apply_and_persist_override, clear_persisted_override, load_persisted_override,
};
pub use ppvpn_account::bootstrap_code::{
    BootstrapError, BootstrapStatus, BootstrapTrustConfig, VerifiedBootstrapCode,
};

use crate::errors::ErrorCode;
use crate::{AuthState, Client};

/// Shared live control-plane `api_base` cell read by `BootstrapRelay`,
/// `StandardCore`, `ServiceClient`, `Enhanced`, and `TunnelMode` so a runtime
/// bootstrap code switch takes effect immediately without process restart.
#[derive(Clone, Debug)]
pub(crate) struct ApiOriginCell(Arc<RwLock<(String, bool)>>);

impl ApiOriginCell {
    pub(crate) fn new(initial: impl Into<String>) -> Self {
        Self(Arc::new(RwLock::new((initial.into(), false))))
    }

    pub(crate) fn get(&self) -> String {
        self.0
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .0
            .clone()
    }

    /// True once a startup or runtime bootstrap override (or subsequent clear)
    /// has updated the control-plane origin dynamically.
    pub(crate) fn was_updated(&self) -> bool {
        self.0
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .1
    }

    pub(crate) fn set(&self, next: impl Into<String>) {
        *self
            .0
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = (next.into(), true);
    }

    pub(crate) fn rule_set_hosts(&self) -> Vec<String> {
        crate::core_ipc::rule_set_hosts(&self.get())
    }
}

pub(crate) struct BootstrapState {
    trust: RwLock<BootstrapTrustConfig>,
    active: Mutex<Option<VerifiedBootstrapCode>>,
}

impl BootstrapState {
    /// Loads and re-verifies `<data_dir>/bootstrap-override.json` at launch,
    /// applying it to `api` and `origin_cell` when valid, or deleting it and
    /// keeping the compiled default origin when expired or superseded by a
    /// newer `min_revision`.
    pub(crate) fn load_initial(
        data_dir: &str,
        trust: BootstrapTrustConfig,
        api: &ppvpn_account::api::Api,
        origin_cell: &ApiOriginCell,
    ) -> Self {
        let loaded = load_persisted_override(Path::new(data_dir), &trust, SystemTime::now());
        if let Some(ref verified) = loaded {
            tracing::info!(
                revision = verified.payload.revision,
                api_base = %verified.payload.api_base,
                "bootstrap override: loaded verified override at startup"
            );
            api.apply_origin_override(
                &verified.payload.api_base,
                verified.payload.telemetry_base.as_deref(),
                verified.ech_config_list_bytes.as_deref(),
            );
            origin_cell.set(api.base());
        }
        Self {
            trust: RwLock::new(trust),
            active: Mutex::new(loaded),
        }
    }

    fn trust(&self) -> BootstrapTrustConfig {
        self.trust
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl Client {
    /// Active control-plane API base URL (`bootstrap-override.json` when active,
    /// else `ClientConfig::api_base`).
    pub(crate) fn active_api_base(&self) -> String {
        self.auth.api().base()
    }

    /// Current connection bootstrap code override state.
    pub fn bootstrap_status(&self) -> BootstrapStatus {
        let trust = self.bootstrap.trust();
        let active_guard = self
            .bootstrap
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match active_guard.as_ref() {
            Some(verified) => BootstrapStatus {
                key_configured: trust.is_configured(),
                min_revision: trust.min_revision,
                active: true,
                revision: Some(verified.payload.revision),
                api_base: self.active_api_base(),
                default_api_base: self.config.api_base.clone(),
                telemetry_base: self.auth.api().dedicated_telemetry_base(),
                issued_at: Some(verified.payload.issued_at.clone()),
                expires_at: Some(verified.payload.expires_at.clone()),
            },
            None => BootstrapStatus {
                key_configured: trust.is_configured(),
                min_revision: trust.min_revision,
                active: false,
                revision: None,
                api_base: self.active_api_base(),
                default_api_base: self.config.api_base.clone(),
                telemetry_base: self.auth.api().dedicated_telemetry_base(),
                issued_at: None,
                expires_at: None,
            },
        }
    }

    /// Verifies an offline Ed25519-signed `ppvpn://bootstrap?...` URI, persists
    /// `<data_dir>/bootstrap-override.json` atomically (`0600` on Unix), and
    /// hot-switches the control-plane and telemetry origins without restarting.
    pub async fn apply_bootstrap_code(
        &self,
        code: String,
    ) -> Result<BootstrapStatus, BootstrapError> {
        let _guard = self.settings_change.lock().await;
        let trust = self.bootstrap.trust();
        let verified = apply_and_persist_override(
            Path::new(&self.config.data_dir),
            &code,
            &trust,
            SystemTime::now(),
        )?;
        tracing::info!(
            revision = verified.payload.revision,
            api_base = %verified.payload.api_base,
            "bootstrap override: applied verified code"
        );
        {
            let mut active = self
                .bootstrap
                .active
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *active = Some(verified.clone());
        }
        self.switch_active_control_plane_origin(Some(&verified))
            .await;
        Ok(self.bootstrap_status())
    }

    /// Removes `<data_dir>/bootstrap-override.json` and restores the default
    /// `ClientConfig::api_base` and telemetry origin live.
    pub async fn clear_bootstrap_override(&self) -> Result<BootstrapStatus, BootstrapError> {
        let _guard = self.settings_change.lock().await;
        let removed = clear_persisted_override(Path::new(&self.config.data_dir))?;
        {
            let mut active = self
                .bootstrap
                .active
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *active = None;
        }
        if removed || self.auth.api().has_origin_override() {
            tracing::info!("bootstrap override: cleared, reverting to default origin");
            self.switch_active_control_plane_origin(None).await;
        }
        Ok(self.bootstrap_status())
    }

    async fn switch_active_control_plane_origin(&self, next: Option<&VerifiedBootstrapCode>) {
        let previous_base = self.active_api_base();
        self.cancel_login();
        match next {
            Some(verified) => {
                self.auth.api().apply_origin_override(
                    &verified.payload.api_base,
                    verified.payload.telemetry_base.as_deref(),
                    verified.ech_config_list_bytes.as_deref(),
                );
            }
            None => {
                self.auth.api().clear_origin_override();
            }
        }
        let next_base = self.active_api_base();
        self.api_origin.set(next_base.clone());
        self.bootstrap_relay.invalidate();

        let origin_changed = ppvpn_account::auth::normalize_api_origin(&previous_base)
            != ppvpn_account::auth::normalize_api_origin(&next_base);
        if origin_changed && self.is_signed_in() {
            let usable = self
                .auth
                .has_credential_for_current_origin()
                .unwrap_or(false);
            if !usable {
                self.drop_session_for_origin_change();
                self.stop_cores().await;
            }
        }

        // Clear stale transport reachability errors from the previous dead origin
        // so the signed-out UI is ready to retry immediately.
        self.update(|snapshot| {
            if matches!(snapshot.auth, AuthState::SignedOut)
                && snapshot.last_error.as_ref().is_some_and(|err| {
                    matches!(
                        err.code,
                        ErrorCode::NetworkUnreachable | ErrorCode::ServerUnavailable
                    )
                })
            {
                snapshot.last_error = None;
            }
        });
    }

    /// Injects an explicit [`BootstrapTrustConfig`] for deterministic unit and
    /// integration tests without touching compile-time defaults or global state.
    #[cfg(test)]
    pub(crate) fn set_bootstrap_trust_for_test(&self, trust: BootstrapTrustConfig) {
        *self
            .bootstrap
            .trust
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = trust;
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::{Arc, Mutex};

    use ppvpn_account::bootstrap_code::{
        format_rfc3339_utc, generate_signing_keypair, sign_bootstrap_payload, system_time_unix,
        BootstrapPayload, BOOTSTRAP_OVERRIDE_FILE,
    };
    use rcgen::generate_simple_self_signed;
    use rustls::pki_types::PrivatePkcs8KeyDer;
    use serde_json::{json, Value};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;

    use super::*;
    use crate::auth::test_support::{jwt, MemoryPlatform};
    use crate::cores::test_support::{FakeLauncher, NoService};
    use crate::{
        ClientConfig, ClientListener, ClientSnapshot, ProbeResult, ProfileStatus, StandardState,
        TrafficSample,
    };

    #[derive(Default)]
    struct DummyListener;

    impl ClientListener for DummyListener {
        fn on_snapshot(&self, _: ClientSnapshot) {}
        fn on_probe_result(&self, _: ProbeResult) {}
        fn on_traffic(&self, _: TrafficSample) {}
    }

    async fn spawn_recovery_https_backend(
        host: &str,
        profile_json: String,
    ) -> (
        u16,
        Vec<u8>,
        Arc<Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let certified = generate_simple_self_signed(vec![host.to_string()]).unwrap();
        let cert_der = certified.cert.der().to_vec();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let server_cfg = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![certified.cert.der().clone()],
                PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der()).into(),
            )
            .unwrap();

        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        std_listener.set_nonblocking(true).unwrap();
        let port = std_listener.local_addr().unwrap().port();
        let acceptor = TlsAcceptor::from(Arc::new(server_cfg));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_reqs = seen.clone();
        let base_url = format!("https://{host}:{port}");

        let handle = tokio::spawn(async move {
            let listener = TcpListener::from_std(std_listener).unwrap();
            while let Ok((tcp, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                let seen_reqs = seen_reqs.clone();
                let base_url = base_url.clone();
                let profile_json = profile_json.clone();
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    loop {
                        let Ok(n) = tls.read(&mut chunk).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if header_end.is_none() {
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                header_end = Some(pos + 4);
                                let head = String::from_utf8_lossy(&buf[..pos]);
                                for line in head.lines() {
                                    if let Some((k, v)) = line.split_once(':') {
                                        if k.eq_ignore_ascii_case("content-length") {
                                            content_len = v.trim().parse().unwrap_or(0);
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(end) = header_end {
                            if buf.len() >= end + content_len {
                                break;
                            }
                        }
                    }
                    let req_text = String::from_utf8_lossy(&buf);
                    let first_line = req_text.lines().next().unwrap_or_default();
                    let mut parts = first_line.split(' ');
                    let method = parts.next().unwrap_or_default();
                    let target = parts.next().unwrap_or_default();
                    let path = target.split('?').next().unwrap_or(target);
                    seen_reqs.lock().unwrap().push(format!("{method} {path}"));

                    let (status, body) = match (method, path) {
                        ("POST", "/api/v1/auth/device/code") => (
                            "200 OK",
                            json!({
                                "device_code": "dc_bootstrap_recovery_0123456789abcdef",
                                "user_code": "BOOT-1098",
                                "verification_uri": format!("{base_url}/dashboard/device/authorize"),
                                "verification_uri_complete": format!("{base_url}/dashboard/device/authorize?user_code=BOOT-1098"),
                                "expires_in": 600,
                                "interval": 1,
                            })
                            .to_string(),
                        ),
                        ("POST", "/api/v1/auth/device/token") => (
                            "200 OK",
                            json!({
                                "status": "authorized",
                                "refresh_token": "rt_pending_bootstrap_0123456789abcdef0123456789"
                            })
                            .to_string(),
                        ),
                        ("POST", "/api/v1/auth/device/activate") => (
                            "200 OK",
                            json!({
                                "access_token": jwt(r#"{"aud":["ppvpn"],"exp":4102444800}"#),
                                "refresh_token": "rt_active_bootstrap_0123456789abcdef0123456789",
                                "expires_in": 900,
                            })
                            .to_string(),
                        ),
                        ("POST", "/api/v1/auth/device/refresh") => (
                            "200 OK",
                            json!({
                                "refresh_token": "rt_prepared_bootstrap_0123456789abcdef012345678"
                            })
                            .to_string(),
                        ),
                        ("POST", "/api/v1/auth/device/refresh/commit") => (
                            "200 OK",
                            json!({
                                "access_token": jwt(r#"{"aud":["ppvpn"],"exp":4102444800}"#),
                                "refresh_token": "rt_committed_bootstrap_0123456789abcdef01234567",
                                "expires_in": 900,
                            })
                            .to_string(),
                        ),
                        ("GET", "/api/v1/users/me") => (
                            "200 OK",
                            r#"{"id":"u-1098","name":"ColdStartRecovered"}"#.to_string(),
                        ),
                        ("GET", "/api/v1/me/teams") => (
                            "200 OK",
                            r#"{"items":[{"id":"team-1098","name":"Personal","is_personal":true,"is_default":true}]}"#.to_string(),
                        ),
                        ("GET", "/api/v1/me/proxy-profile") => ("200 OK", profile_json),
                        ("GET", "/api/v1/messages/unread-count") => {
                            ("200 OK", r#"{"count":0}"#.to_string())
                        }
                        ("GET", "/api/v1/messages/unread-stream") => {
                            let sse = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nConnection: close\r\n\r\nevent: unread\ndata: {\"total\":0,\"ticket\":0}\n\n";
                            let _ = tls.write_all(sse).await;
                            let _ = tls.shutdown().await;
                            return;
                        }
                        ("POST", "/api/v1/devices/register") => (
                            "200 OK",
                            r#"{"id":99,"platform":"desktop-linux","push_token":"ppd_1098"}"#
                                .to_string(),
                        ),
                        _ => ("404 Not Found", r#"{"code":"NOT_FOUND"}"#.to_string()),
                    };

                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = tls.write_all(resp.as_bytes()).await;
                    let _ = tls.shutdown().await;
                });
            }
        });

        (port, cert_der, seen, handle)
    }

    #[test]
    fn cold_start_unlogged_client_recovers_live_via_signed_bootstrap_code_and_persists_across_restart(
    ) {
        let data_dir = crate::test_backend::temp_dir("ppvpn-l3-bootstrap-coldstart");
        let dead_port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let default_base = format!("https://unreachable-default.example.test:{dead_port}");
        let recovery_host = "recovery-edge.example.test";

        // Profile containing a relative rule-set path to prove live `allowed_rule_set_hosts`
        // and rule-set URL rewriting both follow the new bootstrap origin without restart.
        let mut profile_doc: Value = serde_json::from_str(include_str!(
            "../../account/tests/fixtures/proxy-profile.json"
        ))
        .unwrap();
        profile_doc["routing"]["rule_sets"] = json!([{
            "id": "ads",
            "format": "srs",
            "url": "/api/v1/proxy-profile/rule-sets/ads/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef.srs",
            "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        }]);
        let profile_json = serde_json::to_string(&profile_doc).unwrap();

        let platform = Arc::new(MemoryPlatform::default());
        let launcher = FakeLauncher::new();
        let config = ClientConfig {
            api_base: default_base.clone(),
            data_dir: data_dir.clone(),
            log_dir: format!("{data_dir}/logs"),
            platform: "linux".into(),
            app_version: "0.8.8".into(),
        };
        let client = Client::with_parts(
            config.clone(),
            platform.clone(),
            Arc::new(DummyListener),
            Arc::new(NoService),
            launcher.clone(),
            launcher.writer.clone(),
        );

        let (port, cert_der, seen_reqs, server_task) = client
            .runtime
            .block_on(spawn_recovery_https_backend(recovery_host, profile_json));
        let recovery_base = format!("https://{recovery_host}:{port}");

        // Map DNS for both hosts to 127.0.0.1 and trust only the ephemeral CA for
        // `recovery-edge.example.test` (strict WebPKI hostname + chain check stays on).
        ppvpn_account::internal::configure_test_tls_and_dns(
            client.auth.api(),
            vec![cert_der.clone()],
            vec![
                (
                    "unreachable-default.example.test".to_string(),
                    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), dead_port),
                ),
                (
                    recovery_host.to_string(),
                    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
                ),
            ],
            true,
        );

        crate::test_backend::wait_until(|| matches!(client.snapshot().auth, AuthState::SignedOut));
        assert!(!Path::new(&data_dir)
            .join(crate::storage::SAVED_PROFILE_FILE)
            .exists());

        // 1. Cold-start sign-in against unreachable default origin fails with NetworkUnreachable.
        let err = client.runtime.block_on(client.auth_start()).unwrap_err();
        assert_eq!(
            err.info().map(|i| i.code),
            Some(ErrorCode::NetworkUnreachable)
        );
        assert_eq!(
            client.snapshot().last_error.map(|e| e.code),
            Some(ErrorCode::NetworkUnreachable)
        );

        // 2. Without configured public key, bootstrap verification fails closed.
        let (seed, pubkey) = generate_signing_keypair().unwrap();
        let now_secs = system_time_unix(SystemTime::now());
        let valid_code = sign_bootstrap_payload(
            &seed,
            &BootstrapPayload {
                v: 1,
                revision: 7,
                issued_at: format_rfc3339_utc(now_secs - 60),
                expires_at: format_rfc3339_utc(now_secs + 3600),
                api_base: recovery_base.clone(),
                telemetry_base: None,
                ech_config_list: None,
            },
        )
        .unwrap();
        assert_eq!(
            client
                .runtime
                .block_on(client.apply_bootstrap_code(valid_code.clone())),
            Err(BootstrapError::KeyNotConfigured)
        );

        // 3. Configure trusted Ed25519 key and apply the signed bootstrap code live (zero restart).
        client.set_bootstrap_trust_for_test(BootstrapTrustConfig::with_keys(vec![pubkey], 1));
        let status = client
            .runtime
            .block_on(client.apply_bootstrap_code(valid_code))
            .unwrap();
        assert!(status.active);
        assert_eq!(status.revision, Some(7));
        assert_eq!(status.api_base, recovery_base);
        assert_eq!(
            client.site_url("/dashboard/tickets"),
            format!("{recovery_base}/dashboard/tickets")
        );
        assert!(
            client.snapshot().last_error.is_none(),
            "stale NetworkUnreachable must clear when new bootstrap origin is applied"
        );
        assert!(Path::new(&data_dir).join(BOOTSTRAP_OVERRIDE_FILE).exists());

        // 4. Complete device login & profile fetch immediately without restarting the client!
        let device = client.runtime.block_on(client.auth_start()).unwrap();
        assert_eq!(device.user_code, "BOOT-1098");
        assert!(device.verification_url.starts_with(&recovery_base));

        crate::test_backend::wait_until(|| {
            let snap = client.snapshot();
            matches!(snap.auth, AuthState::SignedIn)
                && snap.profile_status == ProfileStatus::Ready
                && matches!(snap.standard, StandardState::Ready { .. })
        });

        let snap = client.snapshot();
        assert_eq!(
            snap.account.as_ref().map(|a| a.name.as_str()),
            Some("ColdStartRecovered")
        );
        assert_eq!(client.nodes().len(), 3);

        // Verify `StandardCore` received the updated `allowed_rule_set_hosts` for the new origin
        // and the profile's relative rule-set URL resolved onto `recovery_base`.
        let apply_calls: Vec<Value> = launcher
            .core
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, _)| p == "/v1/apply-profile")
            .map(|(_, b)| b.clone())
            .collect();
        assert!(!apply_calls.is_empty());
        let last_apply = apply_calls.last().unwrap();
        assert_eq!(
            last_apply["allowed_rule_set_hosts"],
            json!([format!("{recovery_host}:{port}")])
        );
        assert_eq!(
            last_apply["profile"]["routing"]["rule_sets"][0]["url"],
            json!(format!(
                "{recovery_base}/api/v1/proxy-profile/rule-sets/ads/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef.srs"
            ))
        );
        assert!(
            crate::saved_profile::load(&data_dir, &recovery_base).is_some(),
            "saved-profile.json must be scoped to the active bootstrap origin"
        );
        assert!(seen_reqs
            .lock()
            .unwrap()
            .contains(&"GET /api/v1/me/proxy-profile".to_string()));

        client.shutdown();
        server_task.abort();
        let _ = std::fs::remove_dir_all(&data_dir);
    }
}
