//! Three-tier control-plane recovery state machine and hyper HTTP/1.1
//! transport (#1084):
//!
//! - Tier 0 (`Direct`): regular `reqwest` fast path (zero extra DoH queries).
//! - Tier 1 (`DohEch`): automatic IP-addressed DoH (`A`/`AAAA`/`HTTPS`) +
//!   `rustls` ECH (or ECH GREASE) over physically bound sockets.
//! - Tier 2 (`BootstrapRelay`): out-of-band TCP stream through a cached proxy
//!   ingress with full end-to-end WebPKI TLS verification performed here.

use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;
use tokio_rustls::TlsConnector;

use crate::doh_https::{self, DohAnswer};
use crate::hpke_ring;
use crate::physical_net::{connect_tcp_physical, PhysicalBindPolicy};
use crate::reachability::Target;
pub(crate) use crate::recovery_http::{
    send_http1, BufferedRequest, RecoveryBody, RecoveryError, RecoveryResponse,
};
use crate::relay::{ControlPlaneRelay, RelayStream};

/// How long a promoted recovery tier stays sticky before re-probing Tier 0.
pub(crate) const TIER_MEMORY_TTL: Duration = Duration::from_secs(4 * 60);
/// Per-step connect / TLS / DoH deadline inside recovery paths.
pub(crate) const STEP_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum number of DoH-resolved edge IPs tried per Tier 1 attempt.
const MAX_CANDIDATE_IPS: usize = 4;
/// Offline cooldown backoff bounds when all recovery tiers fail.
const INITIAL_COOLDOWN: Duration = Duration::from_secs(3);
const MAX_COOLDOWN: Duration = Duration::from_secs(30);

/// Active transport tier for one control-plane origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryTier {
    /// Normal `reqwest` fast path (system DNS / OS proxy minus self-proxy).
    Direct = 0,
    /// IP-addressed DoH + ECH (or ECH GREASE) over physically bound sockets.
    DohEch = 1,
    /// Out-of-band proxy ingress relay with end-to-end WebPKI TLS.
    BootstrapRelay = 2,
}

/// Optional test hook overriding DoH lookup for deterministic L1/L2 tests.
pub(crate) type DohLookupFn =
    Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = DohAnswer> + Send>> + Send + Sync>;

struct RecoveryState {
    tier: RecoveryTier,
    promoted_at: Option<Instant>,
    cooldown_until: Option<Instant>,
    consecutive_failures: u32,
    generation: u64,
}

impl Default for RecoveryState {
    fn default() -> Self {
        Self {
            tier: RecoveryTier::Direct,
            promoted_at: None,
            cooldown_until: None,
            consecutive_failures: 0,
            generation: 0,
        }
    }
}

impl RecoveryState {
    fn active_tier(&mut self, now: Instant) -> RecoveryTier {
        if self.tier != RecoveryTier::Direct {
            let expired = self
                .promoted_at
                .is_none_or(|at| now.saturating_duration_since(at) >= TIER_MEMORY_TTL);
            if expired {
                self.tier = RecoveryTier::Direct;
                self.promoted_at = None;
            }
        }
        self.tier
    }

    fn promote(&mut self, tier: RecoveryTier, start_gen: u64, now: Instant) {
        if self.generation != start_gen {
            return;
        }
        self.consecutive_failures = 0;
        self.cooldown_until = None;
        if tier == RecoveryTier::Direct {
            self.tier = RecoveryTier::Direct;
            self.promoted_at = None;
        } else if self.tier != tier {
            // Fixed TTL from promotion time so Tier 0 is re-probed after TTL.
            self.tier = tier;
            self.promoted_at = Some(now);
        }
    }

    fn record_total_failure(&mut self, start_gen: u64, now: Instant) {
        if self.generation != start_gen {
            return;
        }
        let exp = self.consecutive_failures.min(4);
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let backoff = INITIAL_COOLDOWN
            .saturating_mul(1u32 << exp)
            .min(MAX_COOLDOWN);
        self.cooldown_until = Some(now + backoff);
    }

    fn in_cooldown(&self, now: Instant) -> bool {
        self.cooldown_until.is_some_and(|until| now < until)
    }

    fn reset_for_network_change(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.tier = RecoveryTier::Direct;
        self.promoted_at = None;
        self.cooldown_until = None;
        self.consecutive_failures = 0;
    }
}

/// Per-origin recovery coordinator and hyper HTTP/1.1 + rustls transport.
pub(crate) struct RecoveryOrigin {
    target: Option<Target>,
    ech_config_list_hint: Option<Vec<u8>>,
    relay: Arc<Mutex<Option<Arc<dyn ControlPlaneRelay>>>>,
    physical_policy: PhysicalBindPolicy,
    state: Mutex<RecoveryState>,
    flight: tokio::sync::Mutex<()>,
    custom_roots: Mutex<Option<rustls::RootCertStore>>,
    doh_override: Mutex<Option<DohLookupFn>>,
    disable_doh: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    test_step_timeout: Mutex<Option<Duration>>,
}

impl RecoveryOrigin {
    pub(crate) fn new(
        base: &str,
        relay: Arc<Mutex<Option<Arc<dyn ControlPlaneRelay>>>>,
        physical_policy: PhysicalBindPolicy,
    ) -> Self {
        Self::with_ech_hint(base, relay, physical_policy, None)
    }

    pub(crate) fn with_ech_hint(
        base: &str,
        relay: Arc<Mutex<Option<Arc<dyn ControlPlaneRelay>>>>,
        physical_policy: PhysicalBindPolicy,
        ech_config_list_hint: Option<Vec<u8>>,
    ) -> Self {
        let target = crate::reachability::api_target(base).filter(|t| t.tls.is_some());
        Self {
            target,
            ech_config_list_hint,
            relay,
            physical_policy,
            state: Mutex::new(RecoveryState::default()),
            flight: tokio::sync::Mutex::new(()),
            custom_roots: Mutex::new(None),
            doh_override: Mutex::new(None),
            disable_doh: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            test_step_timeout: Mutex::new(None),
        }
    }

    pub(crate) fn is_enabled(&self) -> bool {
        self.target.is_some()
    }

    pub(crate) fn current_tier(&self) -> RecoveryTier {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_tier(Instant::now())
    }

    pub(crate) fn generation(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation
    }

    pub(crate) fn promote_manual_doh(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let gen = st.generation;
        st.promote(RecoveryTier::DohEch, gen, Instant::now());
    }

    pub(crate) fn note_direct_success(&self, start_gen: u64) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .promote(RecoveryTier::Direct, start_gen, Instant::now());
    }

    pub(crate) fn notify_network_changed(&self) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset_for_network_change();
    }

    pub(crate) fn has_relay(&self) -> bool {
        self.relay
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|relay| relay.is_available())
    }

    /// Configures a custom trust anchor store (used by integration tests with
    /// ephemeral CA certificates while keeping full WebPKI verification on).
    pub(crate) fn set_custom_roots(&self, roots: Option<rustls::RootCertStore>) {
        *self.custom_roots.lock().unwrap_or_else(|e| e.into_inner()) = roots;
    }

    /// Overrides DoH resolution (used by tests to simulate DNS poisoning,
    /// `HTTPS` RR ECH configs, or total DoH outages).
    #[cfg(test)]
    pub(crate) fn set_doh_override(&self, lookup: Option<DohLookupFn>) {
        *self.doh_override.lock().unwrap_or_else(|e| e.into_inner()) = lookup;
    }

    pub(crate) fn set_disable_doh(&self, disabled: bool) {
        self.disable_doh
            .store(disabled, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn set_test_step_timeout(&self, timeout: Option<Duration>) {
        *self
            .test_step_timeout
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = timeout;
    }

    fn step_timeout(&self) -> Duration {
        #[cfg(test)]
        if let Some(t) = *self
            .test_step_timeout
            .lock()
            .unwrap_or_else(|e| e.into_inner())
        {
            return t;
        }
        STEP_TIMEOUT
    }

    fn roots(&self) -> rustls::RootCertStore {
        if let Some(custom) = self
            .custom_roots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return custom;
        }
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        roots
    }

    pub(crate) fn in_cooldown(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .in_cooldown(Instant::now())
    }

    /// Sends `request` directly through the currently remembered recovery tier
    /// (`DohEch` or `BootstrapRelay`), escalating across remaining tiers on
    /// eligible failures.
    pub(crate) async fn execute_elevated(
        &self,
        request: &BufferedRequest,
        initial_tier: RecoveryTier,
        start_gen: u64,
    ) -> Result<RecoveryResponse, RecoveryError> {
        let result = match initial_tier {
            RecoveryTier::DohEch => self.send_doh_ech(request).await,
            RecoveryTier::BootstrapRelay => self.send_relay(request).await,
            RecoveryTier::Direct => unreachable!("execute_elevated requires elevated tier"),
        };
        match result {
            Ok(resp) => {
                self.state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .promote(initial_tier, start_gen, Instant::now());
                Ok(resp)
            }
            Err(err) if !err.may_retry(request) => Err(err),
            Err(first_err) => {
                let fallback = match initial_tier {
                    RecoveryTier::DohEch => RecoveryTier::BootstrapRelay,
                    RecoveryTier::BootstrapRelay => RecoveryTier::DohEch,
                    RecoveryTier::Direct => unreachable!(),
                };
                self.recover_from_direct_failure(request, start_gen, Some(fallback), first_err)
                    .await
            }
        }
    }

    /// Single-flight recovery entry point invoked after a Tier 0 failure.
    pub(crate) async fn recover_after_direct_failure(
        &self,
        request: &BufferedRequest,
        start_gen: u64,
        direct_error: String,
    ) -> Result<RecoveryResponse, RecoveryError> {
        let _guard = self.flight.lock().await;
        let now = Instant::now();
        let (active_tier, in_cooldown, cur_gen) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (st.active_tier(now), st.in_cooldown(now), st.generation)
        };
        if cur_gen != start_gen {
            return Err(RecoveryError::PreWrite(direct_error));
        }
        // Coalesce concurrent failures onto the tier a sibling request just promoted.
        if active_tier != RecoveryTier::Direct {
            let res = match active_tier {
                RecoveryTier::DohEch => self.send_doh_ech(request).await,
                RecoveryTier::BootstrapRelay => self.send_relay(request).await,
                RecoveryTier::Direct => unreachable!(),
            };
            match res {
                Ok(resp) => return Ok(resp),
                Err(err) if !err.may_retry(request) => return Err(err),
                Err(_) => {}
            }
        } else if in_cooldown {
            return Err(RecoveryError::PreWrite(format!(
                "control-plane recovery cooling down: {direct_error}"
            )));
        }
        self.recover_from_direct_failure(
            request,
            start_gen,
            None,
            RecoveryError::PreWrite(direct_error),
        )
        .await
    }

    async fn recover_from_direct_failure(
        &self,
        request: &BufferedRequest,
        start_gen: u64,
        only_tier: Option<RecoveryTier>,
        prior_error: RecoveryError,
    ) -> Result<RecoveryResponse, RecoveryError> {
        let order: &[RecoveryTier] = match only_tier {
            Some(RecoveryTier::BootstrapRelay) => &[RecoveryTier::BootstrapRelay],
            Some(RecoveryTier::DohEch) => &[RecoveryTier::DohEch],
            _ => &[RecoveryTier::DohEch, RecoveryTier::BootstrapRelay],
        };
        let mut last_error = prior_error;
        for &tier in order {
            let attempt = match tier {
                RecoveryTier::DohEch => self.send_doh_ech(request).await,
                RecoveryTier::BootstrapRelay => {
                    if !self.has_relay() {
                        continue;
                    }
                    self.send_relay(request).await
                }
                RecoveryTier::Direct => continue,
            };
            match attempt {
                Ok(resp) => {
                    tracing::info!(
                        host = %request.url.host_str().unwrap_or_default(),
                        tier = ?tier,
                        "control-plane recovery succeeded"
                    );
                    self.state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .promote(tier, start_gen, Instant::now());
                    return Ok(resp);
                }
                Err(err) => {
                    let retryable = err.may_retry(request);
                    tracing::warn!(
                        host = %request.url.host_str().unwrap_or_default(),
                        tier = ?tier,
                        retryable,
                        error = %err.clone().into_message(),
                        "control-plane recovery tier failed"
                    );
                    last_error = err;
                    if !retryable {
                        return Err(last_error);
                    }
                }
            }
        }
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record_total_failure(start_gen, Instant::now());
        Err(last_error)
    }

    async fn resolve_doh(&self, host: &str) -> DohAnswer {
        if self.disable_doh.load(std::sync::atomic::Ordering::Relaxed) {
            return DohAnswer::default();
        }
        let override_fn = self
            .doh_override
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(override_fn) = override_fn {
            return override_fn(host.to_string()).await;
        }
        let roots = self.roots();
        doh_https::resolve_doh_with_ech(
            host,
            doh_https::default_resolvers(),
            &roots,
            &self.physical_policy,
            self.step_timeout(),
        )
        .await
    }

    async fn send_doh_ech(
        &self,
        request: &BufferedRequest,
    ) -> Result<RecoveryResponse, RecoveryError> {
        let Some(target) = self.target.as_ref() else {
            return Err(RecoveryError::PreWrite(
                "DoH/ECH recovery unavailable for non-HTTPS origin".into(),
            ));
        };
        let host = request
            .url
            .host_str()
            .unwrap_or(&target.host)
            .trim_matches(['[', ']']);
        let port = request.url.port_or_known_default().unwrap_or(target.port);
        if host.parse::<IpAddr>().is_ok() {
            return Err(RecoveryError::PreWrite(
                "DoH/ECH skipped for literal IP origin".into(),
            ));
        }

        let answer = self.resolve_doh(host).await;
        if answer.addresses.is_empty() {
            return Err(RecoveryError::PreWrite(
                "DoH lookup returned no reachable addresses".into(),
            ));
        }

        let ech_bytes = answer
            .ech_config_list
            .as_deref()
            .or(self.ech_config_list_hint.as_deref());
        let ech_mode = match ech_bytes {
            Some(list) => match hpke_ring::ech_mode_from_config_list(list) {
                Ok(mode) => mode,
                Err(error) => {
                    tracing::warn!(%error, "ignoring unsupported ECHConfigList; using GREASE");
                    hpke_ring::grease_ech_mode()
                        .map_err(|e| RecoveryError::PreWrite(format!("ECH GREASE init: {e}")))?
                }
            },
            None => hpke_ring::grease_ech_mode()
                .map_err(|e| RecoveryError::PreWrite(format!("ECH GREASE init: {e}")))?,
        };
        let roots = self.roots();
        let initial_tls = hpke_ring::tls_config_with_ech(ech_mode, roots.clone())
            .map_err(|e| RecoveryError::PreWrite(format!("ECH TLS init: {e}")))?;

        let mut last_err = RecoveryError::PreWrite("no DoH candidate IPs succeeded".into());
        for ip in answer.addresses.into_iter().take(MAX_CANDIDATE_IPS) {
            match self
                .dial_doh_ech_and_send(
                    SocketAddr::new(ip, port),
                    host,
                    initial_tls.clone(),
                    &roots,
                    request,
                )
                .await
            {
                Ok(resp) => return Ok(resp),
                Err(err) => {
                    let retryable = err.may_retry(request);
                    last_err = err;
                    if !retryable {
                        return Err(last_err);
                    }
                }
            }
        }
        Err(last_err)
    }

    async fn dial_doh_ech_and_send(
        &self,
        addr: SocketAddr,
        host: &str,
        initial_tls: rustls::ClientConfig,
        roots: &rustls::RootCertStore,
        request: &BufferedRequest,
    ) -> Result<RecoveryResponse, RecoveryError> {
        let timeout = self.step_timeout();
        let tls_stream = match self
            .connect_tls_physical(addr, host, initial_tls, timeout)
            .await
        {
            Ok(stream) => stream,
            Err(TlsConnectFailure::EchRetry(retry_configs)) => {
                // RFC 9849: retry once with server-provided retry_configs (still PreWrite).
                let retry_mode =
                    hpke_ring::ech_mode_from_config_list(&retry_configs).map_err(|e| {
                        RecoveryError::PreWrite(format!("ECH retry config invalid: {e}"))
                    })?;
                let retry_tls = hpke_ring::tls_config_with_ech(retry_mode, roots.clone())
                    .map_err(|e| RecoveryError::PreWrite(format!("ECH retry TLS init: {e}")))?;
                self.connect_tls_physical(addr, host, retry_tls, timeout)
                    .await
                    .map_err(TlsConnectFailure::into_recovery_error)?
            }
            Err(other) => return Err(other.into_recovery_error()),
        };
        send_http1(tls_stream, request).await
    }

    async fn connect_tls_physical(
        &self,
        addr: SocketAddr,
        host: &str,
        tls_cfg: rustls::ClientConfig,
        timeout: Duration,
    ) -> Result<tokio_rustls::client::TlsStream<tokio::net::TcpStream>, TlsConnectFailure> {
        let tcp = connect_tcp_physical(addr, timeout, &self.physical_policy)
            .await
            .map_err(|e| TlsConnectFailure::Other(format!("physical connect {addr}: {e}")))?;
        let server_name = ServerName::try_from(host.to_string())
            .map_err(|_| TlsConnectFailure::Other("invalid TLS server name".into()))?;
        let connector = TlsConnector::from(Arc::new(tls_cfg));
        match tokio::time::timeout(timeout, connector.connect(server_name, tcp)).await {
            Ok(Ok(stream)) => Ok(stream),
            Ok(Err(err)) => {
                if let Some(retry) = hpke_ring::extract_ech_retry_configs(&err) {
                    Err(TlsConnectFailure::EchRetry(retry))
                } else if hpke_ring::is_certificate_error(&err) {
                    Err(TlsConnectFailure::Certificate(format!(
                        "TLS certificate rejected: {err}"
                    )))
                } else {
                    Err(TlsConnectFailure::Other(format!("TLS handshake: {err}")))
                }
            }
            Err(_) => Err(TlsConnectFailure::Other("TLS handshake timed out".into())),
        }
    }

    async fn send_relay(
        &self,
        request: &BufferedRequest,
    ) -> Result<RecoveryResponse, RecoveryError> {
        let Some(relay) = self.relay.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
            return Err(RecoveryError::PreWrite(
                "out-of-band bootstrap relay is unavailable".into(),
            ));
        };
        let host = request
            .url
            .host_str()
            .ok_or_else(|| RecoveryError::PreWrite("request URL missing host".into()))?
            .trim_matches(['[', ']']);
        let port = request.url.port_or_known_default().unwrap_or(443);
        let timeout = self.step_timeout();
        let raw_stream: Box<dyn RelayStream> = relay
            .dial_tcp(host, port, timeout)
            .await
            .map_err(|e| RecoveryError::PreWrite(format!("bootstrap relay dial: {e}")))?;
        let tls_cfg = hpke_ring::tls_config_standard(self.roots())
            .map_err(|e| RecoveryError::PreWrite(format!("relay TLS init: {e}")))?;
        let server_name = ServerName::try_from(host.to_string())
            .map_err(|_| RecoveryError::PreWrite("invalid relay TLS server name".into()))?;
        let connector = TlsConnector::from(Arc::new(tls_cfg));
        let tls_stream = tokio::time::timeout(timeout, connector.connect(server_name, raw_stream))
            .await
            .map_err(|_| RecoveryError::PreWrite("relay end-to-end TLS timed out".into()))?
            .map_err(|err| {
                if hpke_ring::is_certificate_error(&err) {
                    RecoveryError::Certificate(format!(
                        "relay end-to-end certificate rejected: {err}"
                    ))
                } else {
                    RecoveryError::PreWrite(format!("relay end-to-end TLS: {err}"))
                }
            })?;
        send_http1(tls_stream, request).await
    }
}

enum TlsConnectFailure {
    EchRetry(Vec<u8>),
    Certificate(String),
    Other(String),
}

impl TlsConnectFailure {
    fn into_recovery_error(self) -> RecoveryError {
        match self {
            Self::EchRetry(_) => RecoveryError::PreWrite("ECH rejected by server".into()),
            Self::Certificate(msg) => RecoveryError::Certificate(msg),
            Self::Other(msg) => RecoveryError::PreWrite(msg),
        }
    }
}

#[cfg(test)]
#[path = "recovery_tests.rs"]
mod recovery_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use http::header::HeaderMap;
    use http::Method;

    #[test]
    fn idempotency_rules_allow_prewrite_posts_and_block_postwrite_posts() {
        let req = |method: Method, is_sse: bool| BufferedRequest {
            method,
            url: reqwest::Url::parse("https://api.example.com/x").unwrap(),
            headers: HeaderMap::new(),
            body: Some(Bytes::from_static(b"{}")),
            timeout: Some(Duration::from_secs(5)),
            is_sse,
        };
        let post = req(Method::POST, false);
        let get = req(Method::GET, false);
        let head = req(Method::HEAD, false);
        let sse = req(Method::GET, true);

        assert!(RecoveryError::PreWrite("rst".into()).may_retry(&post));
        assert!(RecoveryError::Certificate("bad".into()).may_retry(&post));
        assert!(!RecoveryError::PostWrite("eof".into()).may_retry(&post));

        assert!(RecoveryError::PostWrite("eof".into()).may_retry(&get));
        assert!(RecoveryError::PostWrite("eof".into()).may_retry(&head));
        assert!(RecoveryError::PostWrite("eof".into()).may_retry(&sse));
    }

    #[test]
    fn state_memory_expires_after_ttl_and_resets_immediately_on_network_change() {
        let mut st = RecoveryState::default();
        let t0 = Instant::now();
        assert_eq!(st.active_tier(t0), RecoveryTier::Direct);

        let g0 = st.generation;
        st.promote(RecoveryTier::DohEch, g0, t0);
        assert_eq!(
            st.active_tier(t0 + Duration::from_secs(60)),
            RecoveryTier::DohEch
        );
        // Fixed TTL: expires after TIER_MEMORY_TTL.
        assert_eq!(st.active_tier(t0 + TIER_MEMORY_TTL), RecoveryTier::Direct);

        // Stale generation from before a network switch cannot re-promote.
        st.promote(RecoveryTier::BootstrapRelay, g0, t0);
        st.reset_for_network_change();
        assert_eq!(st.active_tier(t0), RecoveryTier::Direct);
        assert!(!st.in_cooldown(t0));
        st.promote(RecoveryTier::BootstrapRelay, g0, t0);
        assert_eq!(st.active_tier(t0), RecoveryTier::Direct);

        // Cooldown backs off exponentially and caps at MAX_COOLDOWN.
        let g1 = st.generation;
        for _ in 0..10 {
            st.record_total_failure(g1, t0);
        }
        assert!(st.in_cooldown(t0 + MAX_COOLDOWN - Duration::from_millis(1)));
        assert!(!st.in_cooldown(t0 + MAX_COOLDOWN));
        st.reset_for_network_change();
        assert!(!st.in_cooldown(t0));
    }
}
