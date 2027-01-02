//! Backend HTTP client and response models.
//!
//! A desktop or CLI access token may only call a handful of bearer
//! endpoints; everything else goes through the public device-authorization
//! endpoints ([`crate::auth`]).
//!
//! Errors never carry response bodies or credentials: only the HTTP status and
//! the backend problem `code` travel into [`ApiError`].

use std::sync::Arc;
use std::time::Duration;

use reqwest::{StatusCode, Url};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;

pub const PATH_DEVICE_CODE: &str = "/api/v1/auth/device/code";
pub const PATH_DEVICE_TOKEN: &str = "/api/v1/auth/device/token";
pub const PATH_DEVICE_ACTIVATE: &str = "/api/v1/auth/device/activate";
pub const PATH_DEVICE_REFRESH: &str = "/api/v1/auth/device/refresh";
pub const PATH_DEVICE_REFRESH_COMMIT: &str = "/api/v1/auth/device/refresh/commit";
pub const PATH_DEVICE_REVOKE: &str = "/api/v1/auth/device/revoke";
pub const PATH_USERS_ME: &str = "/api/v1/users/me";
pub const PATH_PROXY_PROFILE: &str = "/api/v1/me/proxy-profile";
pub const PATH_TEAMS: &str = "/api/v1/me/teams";
pub const PATH_SWITCH_TEAM: &str = "/api/v1/me/switch-team";
pub const PATH_MESSAGES: &str = "/api/v1/messages";
pub const PATH_MESSAGES_DELIVERIES: &str = "/api/v1/messages/deliveries";
pub const PATH_MESSAGES_UNREAD: &str = "/api/v1/messages/unread-count";
pub const PATH_MESSAGES_UNREAD_STREAM: &str = "/api/v1/messages/unread-stream";
pub const PATH_MESSAGES_READ_ALL: &str = "/api/v1/messages/read-all";
pub const PATH_DEVICES: &str = "/api/v1/devices";
pub const PATH_DEVICES_REGISTER: &str = "/api/v1/devices/register";
pub const PATH_DEVICES_UNREGISTER: &str = "/api/v1/devices/unregister";
pub const PATH_APPLE_CONFIG: &str = "/api/v1/devices/apple/config";
pub const PATH_APPLE_INSTALLATIONS: &str = "/api/v1/devices/apple/installations";
pub const PATH_TEAMS_BASE: &str = "/api/v1/teams";

/// Longest backend problem code copied into an error detail.
const MAX_PROBLEM_CODE_LEN: usize = 64;
/// Most characters of a problem's `detail` kept for display.
pub const MAX_PROBLEM_DETAIL_LEN: usize = 200;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// `error` and every `source()` under it, joined with `: ` (#537): reqwest's
/// own message only says the request failed, the cause (a reset, a closed
/// pooled connection, an OS error) is further down. A level whose text the
/// previous one already contains is skipped.
pub fn error_chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut chain = error.to_string();
    let mut last = chain.clone();
    let mut source = error.source();
    while let Some(error) = source {
        let text = error.to_string();
        if !last.contains(&text) {
            chain.push_str(": ");
            chain.push_str(&text);
        }
        last = text;
        source = error.source();
    }
    chain
}

/// A failed backend call, kept structured until the caller decides whether it
/// is terminal for the saved credential.
#[derive(Debug)]
pub enum ApiError {
    /// No HTTP response (DNS, TCP, TLS, timeout) from the primary `reqwest` client.
    Transport(reqwest::Error),
    /// No HTTP response from the automatic DoH/ECH or bootstrap-relay transport.
    RecoveryTransport(String),
    /// Non-success status with the backend problem code, if any.
    Status {
        /// `METHOD /path` of the request (no query, no credentials).
        request: String,
        status: StatusCode,
        code: Option<String>,
        /// RFC 3339 end of the subscription, on `SUBSCRIPTION_EXPIRED`
        /// problems that carry one.
        expired_at: Option<String>,
        /// The problem's `detail`, for showing to the user as it is (one
        /// line, at most [`MAX_PROBLEM_DETAIL_LEN`] characters). Never
        /// branch on it: the code says what happened.
        detail: Option<String>,
        /// Parsed integer-seconds `Retry-After` header (e.g. on `429`).
        retry_after: Option<Duration>,
    },
    /// A success status with a body we could not decode.
    Decode(&'static str),
    /// The configured API base cannot be used.
    Config(&'static str),
}

impl ApiError {
    /// 401/403 from a credential endpoint: the saved login can never work
    /// again and must be cleared.
    pub fn is_terminal_credential(&self) -> bool {
        // A disabled team is not a dead login: keep the credential so the
        // user can switch teams.
        !self.is_team_disabled()
            && matches!(
                self,
                Self::Status { status, .. }
                    if *status == StatusCode::UNAUTHORIZED || *status == StatusCode::FORBIDDEN
            )
    }

    /// 403 with problem code `403012`: the current team is disabled.
    pub fn is_team_disabled(&self) -> bool {
        matches!(
            self,
            Self::Status { status, code: Some(code), .. }
                if *status == StatusCode::FORBIDDEN && code == PROBLEM_TEAM_DISABLED
        )
    }

    pub fn is_unauthorized(&self) -> bool {
        matches!(self, Self::Status { status, .. } if *status == StatusCode::UNAUTHORIZED)
    }

    /// True when the request failed at the transport layer (no HTTP status received).
    pub fn is_transport(&self) -> bool {
        matches!(self, Self::Transport(_) | Self::RecoveryTransport(_))
    }

    /// Worth retrying on the next poll or refresh tick.
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Transport(_) | Self::RecoveryTransport(_) => true,
            Self::Status { status, .. } => {
                *status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
            }
            Self::Decode(_) | Self::Config(_) => false,
        }
    }

    pub fn is_rate_limited(&self) -> bool {
        matches!(self, Self::Status { status, .. } if *status == StatusCode::TOO_MANY_REQUESTS)
    }

    /// Server-requested backoff from the `Retry-After` header, when present.
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Status { retry_after, .. } => *retry_after,
            _ => None,
        }
    }

    pub fn status(&self) -> Option<StatusCode> {
        match self {
            Self::Status { status, .. } => Some(*status),
            _ => None,
        }
    }

    pub fn problem_code(&self) -> Option<&str> {
        match self {
            Self::Status { code, .. } => code.as_deref(),
            _ => None,
        }
    }

    /// See [`subscription_problem`].
    pub fn subscription_problem(&self) -> Option<SubscriptionProblem> {
        match self {
            Self::Status { status, code, .. } => subscription_problem(*status, code.as_deref()),
            _ => None,
        }
    }
}

/// `"<METHOD> <path> -> HTTP <status> <problem code>"`; the backend reuses
/// problem codes across endpoints, so the request tells them apart.
pub fn status_detail(request: &str, status: StatusCode, code: Option<&str>) -> String {
    match code {
        Some(code) => format!("{request} -> HTTP {} {code}", status.as_u16()),
        None => format!("{request} -> HTTP {}", status.as_u16()),
    }
}

/// Backend problem code for a suspended team (e.g. switching into one).
pub const PROBLEM_TEAM_DISABLED: &str = "403012";
/// Backend problem code for a dissolved team; shown like a suspended one.
pub const PROBLEM_TEAM_DISSOLVED: &str = "404011";
/// Backend problem code for an expired subscription; may carry its end.
pub const PROBLEM_SUBSCRIPTION_EXPIRED: &str = "SUBSCRIPTION_EXPIRED";
/// Proxy-profile 404: the team has no live subscription.
pub const PROBLEM_SUBSCRIPTION_REQUIRED: &str = "SUBSCRIPTION_REQUIRED";
/// Proxy-profile 404: the subscription exists, but no endpoint is published
/// for it yet.
pub const PROBLEM_PROXY_NODES_NOT_READY: &str = "PROXY_NODES_NOT_READY";

/// What a failed team-scoped call says about the team's service, on any
/// endpoint and status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubscriptionProblem {
    /// The current team is suspended (`403012`) or dissolved (`404011`).
    TeamDisabled,
    /// The subscription has ended.
    Expired,
    /// No (active) subscription, or payment required.
    NoSubscription,
    /// The subscription exists, but its nodes are not published yet
    /// (`PROXY_NODES_NOT_READY`); they usually arrive within minutes.
    NodesNotReady,
}

/// The [`SubscriptionProblem`] a status and problem code stand for, if any.
pub fn subscription_problem(status: StatusCode, code: Option<&str>) -> Option<SubscriptionProblem> {
    match code {
        Some(PROBLEM_TEAM_DISABLED) if status == StatusCode::FORBIDDEN => {
            Some(SubscriptionProblem::TeamDisabled)
        }
        Some(PROBLEM_TEAM_DISSOLVED) if status == StatusCode::NOT_FOUND => {
            Some(SubscriptionProblem::TeamDisabled)
        }
        Some(PROBLEM_SUBSCRIPTION_EXPIRED) => Some(SubscriptionProblem::Expired),
        Some(PROBLEM_PROXY_NODES_NOT_READY) => Some(SubscriptionProblem::NodesNotReady),
        Some(
            PROBLEM_SUBSCRIPTION_REQUIRED
            | "SUBSCRIPTION_NOT_FOUND"
            | "SUBSCRIPTION_NOT_ACTIVE"
            | "POINTS_NO_ACTIVE_SUBSCRIPTION",
        ) => Some(SubscriptionProblem::NoSubscription),
        _ if status == StatusCode::PAYMENT_REQUIRED => Some(SubscriptionProblem::NoSubscription),
        _ => None,
    }
}

#[derive(Deserialize)]
struct ApiProblem {
    #[serde(default)]
    code: Option<String>,
    /// Subscription end on `SUBSCRIPTION_EXPIRED` (accepted as `expired_at`
    /// or `expires_at`).
    #[serde(default, alias = "expires_at")]
    expired_at: Option<String>,
    /// RFC 9457 `detail`: the explanation shown to the user.
    #[serde(default)]
    detail: Option<String>,
    /// Human-readable backend explanation; logged, never put in details.
    #[serde(default)]
    message: Option<String>,
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

/// Dedicated write-only telemetry origin used for `POST /api/v1/teams/{team_id}/route-reports`
/// when running against the compiled-in default production API origin (#1083).
pub const PRODUCTION_TELEMETRY_BASE: &str = "https://telemetry.peakpassvpn.com";

const COMPILED_DEFAULT_API_BASE: Option<&str> = match option_env!("PPVPN_API_BASE_DEFAULT") {
    Some(base) if !base.is_empty() => Some(base),
    _ => None,
};

const COMPILED_DEFAULT_TELEMETRY_BASE: Option<&str> =
    match option_env!("PPVPN_TELEMETRY_BASE_DEFAULT") {
        Some(base) if !base.is_empty() => Some(base),
        _ => None,
    };

fn compile_target_os() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "ios") {
        "ios"
    } else if cfg!(target_os = "android") {
        "android"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        std::env::consts::OS
    }
}

/// Default `<os>/<arch>` platform identifier matching device authorization.
pub fn default_client_platform() -> String {
    format!("{}/{}", compile_target_os(), std::env::consts::ARCH)
}

/// Default client version (`PPVPN_VERSION` when built by CI/release, else crate version).
pub fn default_client_version() -> &'static str {
    match option_env!("PPVPN_VERSION") {
        Some(v) if !v.trim().is_empty() => v.trim(),
        _ => env!("CARGO_PKG_VERSION"),
    }
}

fn same_http_origin(a: &str, b: &str) -> bool {
    let (Ok(ua), Ok(ub)) = (Url::parse(a.trim()), Url::parse(b.trim())) else {
        return false;
    };
    ua.scheme().eq_ignore_ascii_case(ub.scheme())
        && ua
            .host_str()
            .is_some_and(|ha| ub.host_str().is_some_and(|hb| ha.eq_ignore_ascii_case(hb)))
        && ua.port_or_known_default() == ub.port_or_known_default()
}

fn configured_telemetry_override() -> Option<String> {
    if let Ok(raw) = std::env::var("PPVPN_TELEMETRY_BASE") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    COMPILED_DEFAULT_TELEMETRY_BASE
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn is_dev_api_host(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    lower.starts_with("dev.") || lower.contains("-dev.")
}

/// Resolves the default write-only telemetry base for `api_base`:
/// `Some(PRODUCTION_TELEMETRY_BASE)` when `api_base` matches `compiled_default`
/// on a non-loopback, non-dev HTTPS origin, else `None` (falling back to `api_base`).
pub fn resolve_default_telemetry_base(
    api_base: &str,
    compiled_default: Option<&str>,
) -> Option<String> {
    if is_loopback_base(api_base) {
        return None;
    }
    let default_base = compiled_default?.trim();
    if default_base.is_empty() || is_loopback_base(default_base) {
        return None;
    }
    let parsed = Url::parse(api_base.trim()).ok()?;
    let host = parsed.host_str()?;
    if parsed.scheme() != "https"
        || is_dev_api_host(host)
        || !same_http_origin(api_base, default_base)
    {
        return None;
    }
    Some(PRODUCTION_TELEMETRY_BASE.to_string())
}

/// What a host configures an [`Api`] with.
#[derive(Clone, Debug)]
pub struct ApiConfig {
    /// Backend base URL, e.g. `https://api.example.com` (a path prefix is
    /// kept). HTTPS only, except loopback hosts in debug builds or with
    /// `trust_local_backend`.
    pub base: String,
    /// Optional dedicated write-only telemetry origin for `route-reports`.
    /// When `None`, `route-reports` falls back to `base`.
    pub telemetry_base: Option<String>,
    /// Product audience sent as `X-Product-Aud` on device-authorization
    /// calls. `None` sends no header: the backend then runs its CLI device
    /// authorization, which is the only way to obtain a `cli` token (it
    /// rejects `cli` as a header value on purpose).
    pub header_audience: Option<String>,
    /// The audience access tokens must carry, exactly. Usually the header's
    /// value; `cli` for the header-less CLI flow.
    pub token_audience: String,
    /// `Accept-Language` value (e.g. `zh-CN`): the backend localises display
    /// names by it. `None` sends no header.
    pub accept_language: Option<String>,
    /// Semantic client version sent in `X-Client-Version` and `User-Agent`
    /// (e.g. `0.8.7`).
    pub client_version: String,
    /// Client platform `<os>/<arch>` sent in `X-Client-Platform` and
    /// `User-Agent` (e.g. `macos/aarch64`).
    pub client_platform: String,
    /// Client runtime kind included in `User-Agent` (e.g. `flutter` or `cli`).
    pub client_kind: String,
    /// Test relaxations for a local mock backend: plain `http` and
    /// self-signed TLS, the backend's own `http` verification page, short
    /// device codes. Applied only when `base` is a loopback host.
    pub trust_local_backend: bool,
}

/// The desktop apps' product audience: sent as `X-Product-Aud` so the
/// backend issues desktop sessions, and required on their access tokens.
pub const DESKTOP_AUDIENCE: &str = "ppvpn";

/// The CLI's token audience. The backend issues `cli` tokens only through
/// the device authorization that carries no product header (it rejects
/// `cli` as a header value on purpose), so the CLI sends none.
pub const CLI_AUDIENCE: &str = "cli";

impl ApiConfig {
    /// The Flutter desktop & mobile apps: product header and token audience
    /// [`DESKTOP_AUDIENCE`].
    pub fn desktop(base: &str, accept_language: Option<String>, trust_local_backend: bool) -> Self {
        Self {
            base: base.to_string(),
            telemetry_base: configured_telemetry_override()
                .or_else(|| resolve_default_telemetry_base(base, COMPILED_DEFAULT_API_BASE)),
            header_audience: Some(DESKTOP_AUDIENCE.to_string()),
            token_audience: DESKTOP_AUDIENCE.to_string(),
            accept_language,
            client_version: default_client_version().to_string(),
            client_platform: default_client_platform(),
            client_kind: "flutter".to_string(),
            trust_local_backend,
        }
    }

    /// The CLI: no product header, token audience [`CLI_AUDIENCE`].
    pub fn cli(base: &str, accept_language: Option<String>, trust_local_backend: bool) -> Self {
        Self {
            base: base.to_string(),
            telemetry_base: configured_telemetry_override()
                .or_else(|| resolve_default_telemetry_base(base, COMPILED_DEFAULT_API_BASE)),
            header_audience: None,
            token_audience: CLI_AUDIENCE.to_string(),
            accept_language,
            client_version: default_client_version().to_string(),
            client_platform: default_client_platform(),
            client_kind: "cli".to_string(),
            trust_local_backend,
        }
    }

    /// Overrides client version and platform metadata reported in default HTTP headers.
    pub fn with_client_identity(
        mut self,
        version: impl Into<String>,
        platform_os: &str,
        kind: impl Into<String>,
    ) -> Self {
        let raw_ver = version.into();
        let clean_ver = raw_ver
            .trim()
            .strip_suffix("-flutter")
            .unwrap_or(raw_ver.trim())
            .to_string();
        if !clean_ver.is_empty() {
            self.client_version = clean_ver;
        }
        let os = platform_os.trim();
        if !os.is_empty() {
            self.client_platform = if os.contains('/') {
                os.to_string()
            } else {
                format!("{os}/{}", std::env::consts::ARCH)
            };
        }
        let clean_kind = kind.into();
        if !clean_kind.trim().is_empty() {
            self.client_kind = clean_kind.trim().to_string();
        }
        self
    }

    /// Overrides the write-only telemetry origin explicitly.
    pub fn with_telemetry_base(mut self, telemetry_base: Option<String>) -> Self {
        self.telemetry_base = telemetry_base;
        self
    }
}

/// Optional test-only WebPKI CA + static DNS resolution override for L2 HTTPS tests.
#[derive(Clone, Default)]
pub(crate) struct TestTlsDnsOverride {
    pub root_certs_der: Vec<Vec<u8>>,
    pub host_addrs: Vec<(String, std::net::SocketAddr)>,
    pub disable_doh: bool,
    pub sysproxy_url: Option<Url>,
}

/// Consistent immutable snapshot of an [`Api`]'s active control-plane and
/// telemetry origins plus their HTTP/recovery transports. Swapped atomically on
/// runtime emergency bootstrap override updates without restarting the process.
pub(crate) struct ApiOrigins {
    /// Through any foreign OS system proxy ([`crate::sysproxy`]), read at each
    /// request and excluding our own loopback system-proxy listener when
    /// compatible mode is on; used only as a fallback after direct and Tier 1 fail.
    http: reqwest::Client,
    /// Primary direct transport (`no_proxy`), and always for write-only telemetry.
    direct: reqwest::Client,
    /// Streaming HTTP clients without a global request timeout (for SSE).
    stream_http: reqwest::Client,
    stream_direct: reqwest::Client,
    test_sysproxy: Option<Url>,
    dns_recovery: Option<Arc<crate::service_dns::RecoveryDns>>,
    pub(crate) api_recovery: Arc<crate::recovery::RecoveryOrigin>,
    telemetry_recovery: Option<Arc<crate::recovery::RecoveryOrigin>>,
    base: String,
    telemetry_base: Option<String>,
    /// `trust_local_backend` and a loopback base.
    trust_local: bool,
    is_override: bool,
}

/// HTTP client bound to a configured API base (with hot-swappable L3 bootstrap overrides).
pub struct Api {
    default_headers: reqwest::header::HeaderMap,
    self_proxy: crate::sysproxy::SelfProxyEndpoint,
    relay: Arc<std::sync::Mutex<Option<Arc<dyn crate::relay::ControlPlaneRelay>>>>,
    physical_policy: crate::physical_net::PhysicalBindPolicy,
    default_base: String,
    default_telemetry_base: Option<String>,
    config_trust_local_backend: bool,
    test_tls_dns: std::sync::RwLock<Option<TestTlsDnsOverride>>,
    origins: std::sync::RwLock<Arc<ApiOrigins>>,
    header_audience: Option<String>,
    token_audience: String,
}

fn sanitize_header_token(raw: &str, fallback: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed
            .bytes()
            .any(|b| b < 0x20 || b == 0x7f || b == b'\r' || b == b'\n')
    {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

/// Default headers sent on every outbound API, SSE, and telemetry request:
/// `User-Agent`, `X-Client-Version`, `X-Client-Platform`, and optional `Accept-Language`.
fn default_client_headers(config: &ApiConfig) -> reqwest::header::HeaderMap {
    use reqwest::header::{HeaderName, HeaderValue, ACCEPT_LANGUAGE, USER_AGENT};

    let mut headers = reqwest::header::HeaderMap::new();
    if let Some(locale) = config.accept_language.as_deref() {
        if let Ok(value) = HeaderValue::from_str(locale) {
            headers.insert(ACCEPT_LANGUAGE, value);
        }
    }
    let version = sanitize_header_token(&config.client_version, default_client_version());
    let default_platform = default_client_platform();
    let platform = sanitize_header_token(&config.client_platform, &default_platform);
    let kind = sanitize_header_token(&config.client_kind, "client");
    let ua = format!("ppvpn-client/{version} ({platform}; {kind})");
    if let Ok(value) = HeaderValue::from_str(&ua) {
        headers.insert(USER_AGENT, value);
    }
    if let Ok(value) = HeaderValue::from_str(&version) {
        headers.insert(HeaderName::from_static("x-client-version"), value);
    }
    if let Ok(value) = HeaderValue::from_str(&platform) {
        headers.insert(HeaderName::from_static("x-client-platform"), value);
    }
    headers
}

/// `base` names this machine (loopback address or `localhost`).
pub fn is_loopback_base(base: &str) -> bool {
    let Ok(url) = Url::parse(base.trim()) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

impl Api {
    pub fn new(config: ApiConfig) -> Self {
        let headers = default_client_headers(&config);
        let self_proxy = crate::sysproxy::SelfProxyEndpoint::default();
        let default_telemetry_base = config
            .telemetry_base
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let default_base = config.base.trim().to_string();
        let relay: Arc<std::sync::Mutex<Option<Arc<dyn crate::relay::ControlPlaneRelay>>>> =
            Arc::new(std::sync::Mutex::new(None));
        let physical_policy = crate::physical_net::PhysicalBindPolicy::default();
        let initial_origins = Self::build_origins(
            &default_base,
            default_telemetry_base.clone(),
            None,
            false,
            config.trust_local_backend,
            &headers,
            &self_proxy,
            &relay,
            &physical_policy,
            None,
        );
        Self {
            default_headers: headers,
            self_proxy,
            relay,
            physical_policy,
            default_base,
            default_telemetry_base,
            config_trust_local_backend: config.trust_local_backend,
            test_tls_dns: std::sync::RwLock::new(None),
            origins: std::sync::RwLock::new(Arc::new(initial_origins)),
            header_audience: config.header_audience,
            token_audience: config.token_audience,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_origins(
        base: &str,
        telemetry_base: Option<String>,
        ech_config_list: Option<Vec<u8>>,
        is_override: bool,
        config_trust_local_backend: bool,
        headers: &reqwest::header::HeaderMap,
        self_proxy: &crate::sysproxy::SelfProxyEndpoint,
        relay: &Arc<std::sync::Mutex<Option<Arc<dyn crate::relay::ControlPlaneRelay>>>>,
        physical_policy: &crate::physical_net::PhysicalBindPolicy,
        test_tls_dns: Option<&TestTlsDnsOverride>,
    ) -> ApiOrigins {
        let clean_base = base.trim().to_string();
        let clean_tele = telemetry_base
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let trust_local = config_trust_local_backend && is_loopback_base(&clean_base);
        let has_static_host_map = test_tls_dns.is_some_and(|ov| !ov.host_addrs.is_empty());
        let dns_recovery = (!has_static_host_map)
            .then(|| crate::service_dns::RecoveryDns::new(&clean_base).map(Arc::new))
            .flatten();
        // Building only fails when the TLS backend cannot initialise; fall
        // back to the default client instead of panicking (hosts may call
        // this across an FFI boundary).
        let builder = |request_timeout: Option<Duration>| {
            let mut builder = reqwest::Client::builder()
                .default_headers(headers.clone())
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(15))
                // Shorter than the 60 s polls (#537): a connection idle that
                // long is not reused, a path may have dropped it silently.
                .pool_idle_timeout(Duration::from_secs(30))
                // A local mock backend may use a self-signed certificate;
                // only ever for a loopback base under the test switch.
                .danger_accept_invalid_certs(trust_local);
            if let Some(timeout) = request_timeout {
                builder = builder.timeout(timeout);
            }
            if let Some(ov) = test_tls_dns {
                for der in &ov.root_certs_der {
                    if let Ok(cert) = reqwest::Certificate::from_der(der) {
                        builder = builder.add_root_certificate(cert);
                    }
                }
                for (host, addr) in &ov.host_addrs {
                    builder = builder.resolve(host, *addr);
                }
            }
            match &dns_recovery {
                Some(resolver) => builder.dns_resolver(resolver.clone()),
                None => builder,
            }
        };
        // Foreign OS proxy fallback (#476, #1106), skipping our own loopback
        // proxy endpoint when compatible mode is on.
        let test_sysproxy = test_tls_dns.and_then(|ov| ov.sysproxy_url.clone());
        let own_http = self_proxy.clone();
        let test_http_proxy = test_sysproxy.clone();
        let http = builder(Some(Duration::from_secs(20)))
            .proxy(reqwest::Proxy::custom(move |url| {
                crate::sysproxy::for_url_with_override(
                    url,
                    Some(&own_http),
                    test_http_proxy.as_ref(),
                )
            }))
            .build()
            .unwrap_or_default();
        let direct = builder(Some(Duration::from_secs(20)))
            .no_proxy()
            .build()
            .unwrap_or_default();
        let own_stream = self_proxy.clone();
        let test_stream_proxy = test_sysproxy.clone();
        let stream_http = builder(None)
            .proxy(reqwest::Proxy::custom(move |url| {
                crate::sysproxy::for_url_with_override(
                    url,
                    Some(&own_stream),
                    test_stream_proxy.as_ref(),
                )
            }))
            .build()
            .unwrap_or_default();
        let stream_direct = builder(None).no_proxy().build().unwrap_or_default();

        let api_recovery = Arc::new(crate::recovery::RecoveryOrigin::with_ech_hint(
            &clean_base,
            relay.clone(),
            physical_policy.clone(),
            ech_config_list,
        ));
        let telemetry_recovery = clean_tele
            .as_deref()
            .filter(|tele| !same_http_origin(tele, &clean_base))
            .map(|tele| {
                Arc::new(crate::recovery::RecoveryOrigin::new(
                    tele,
                    relay.clone(),
                    physical_policy.clone(),
                ))
            });

        if let Some(ov) = test_tls_dns {
            if !ov.root_certs_der.is_empty() {
                let mut roots = rustls::RootCertStore::empty();
                roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
                for der in &ov.root_certs_der {
                    let _ = roots.add(rustls::pki_types::CertificateDer::from(der.clone()));
                }
                api_recovery.set_custom_roots(Some(roots.clone()));
                if let Some(ref tele) = telemetry_recovery {
                    tele.set_custom_roots(Some(roots));
                }
            }
            if ov.disable_doh {
                api_recovery.set_disable_doh(true);
                if let Some(ref tele) = telemetry_recovery {
                    tele.set_disable_doh(true);
                }
            }
        }

        ApiOrigins {
            http,
            direct,
            stream_http,
            stream_direct,
            test_sysproxy,
            dns_recovery,
            api_recovery,
            telemetry_recovery,
            base: clean_base,
            telemetry_base: clean_tele,
            trust_local,
            is_override,
        }
    }

    fn origins(&self) -> Arc<ApiOrigins> {
        self.origins
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn set_test_tls_and_dns(&self, ov: TestTlsDnsOverride) {
        let current = self.origins();
        *self.test_tls_dns.write().unwrap_or_else(|e| e.into_inner()) = Some(ov.clone());
        let rebuilt = Self::build_origins(
            &current.base,
            current.telemetry_base.clone(),
            None,
            current.is_override,
            self.config_trust_local_backend,
            &self.default_headers,
            &self.self_proxy,
            &self.relay,
            &self.physical_policy,
            Some(&ov),
        );
        *self.origins.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(rebuilt);
    }

    /// Atomically hot-switches the active control-plane `api_base` and optional
    /// dedicated `telemetry_base` (plus optional `ECHConfigList` hint),
    /// rebuilding and resetting the L0/L1/L2 recovery state machines without
    /// restarting the process (#1098).
    pub fn apply_origin_override(
        &self,
        api_base: &str,
        telemetry_base: Option<&str>,
        ech_config_list: Option<&[u8]>,
    ) {
        let test_ov = self
            .test_tls_dns
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let next = Self::build_origins(
            api_base,
            telemetry_base.map(str::to_string),
            ech_config_list.map(<[u8]>::to_vec),
            true,
            self.config_trust_local_backend,
            &self.default_headers,
            &self.self_proxy,
            &self.relay,
            &self.physical_policy,
            test_ov.as_ref(),
        );
        *self.origins.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(next);
        if let Some(relay) = self.relay.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            relay.notify_network_changed();
        }
    }

    /// Clears any runtime origin override and restores the initial configured
    /// `api_base` and `telemetry_base`, resetting L0/L1/L2 recovery state.
    pub fn clear_origin_override(&self) {
        let test_ov = self
            .test_tls_dns
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let next = Self::build_origins(
            &self.default_base,
            self.default_telemetry_base.clone(),
            None,
            false,
            self.config_trust_local_backend,
            &self.default_headers,
            &self.self_proxy,
            &self.relay,
            &self.physical_policy,
            test_ov.as_ref(),
        );
        *self.origins.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(next);
        if let Some(relay) = self.relay.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            relay.notify_network_changed();
        }
    }

    /// Updates the client's own loopback system-proxy endpoint (`(host, port)`)
    /// so outbound control-plane requests never loop through our own proxy.
    pub fn set_self_proxy_endpoint(&self, endpoint: Option<(String, u16)>) {
        self.self_proxy.set(endpoint);
    }

    /// Installs or clears the Level 2 out-of-band bootstrap relay.
    pub fn set_control_plane_relay(&self, relay: Option<Arc<dyn crate::relay::ControlPlaneRelay>>) {
        *self.relay.lock().unwrap_or_else(|e| e.into_inner()) = relay;
    }

    /// Sets the platform socket protection callback (Android `:tunnel` / iOS).
    pub fn set_physical_socket_protect(
        &self,
        protect: Option<crate::physical_net::SocketProtectFn>,
    ) {
        self.physical_policy.set_protect(protect);
    }

    /// Overrides the physical egress interface name used by recovery sockets.
    pub fn set_physical_interface_override(&self, iface: Option<String>) {
        self.physical_policy.set_interface_override(iface);
    }

    /// Returns a shared handle to the physical interface binding policy so host
    /// `BootstrapRelay` adapters share the exact same override and snapshot.
    pub fn physical_policy(&self) -> crate::physical_net::PhysicalBindPolicy {
        self.physical_policy.clone()
    }

    /// Returns the active recovery tier remembered for the primary API origin.
    pub fn recovery_tier(&self) -> crate::recovery::RecoveryTier {
        self.origins().api_recovery.current_tier()
    }

    /// Resets remembered recovery tiers and offline cooldowns immediately back
    /// to Tier 0 (`Direct`) after a physical network change or system wake.
    pub fn notify_network_changed(&self) {
        let origins = self.origins();
        origins.api_recovery.notify_network_changed();
        if let Some(tele) = &origins.telemetry_recovery {
            tele.notify_network_changed();
        }
        if let Some(relay) = self.relay.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            relay.notify_network_changed();
        }
    }

    #[cfg(test)]
    pub(crate) fn api_recovery(&self) -> Arc<crate::recovery::RecoveryOrigin> {
        self.origins().api_recovery.clone()
    }

    /// The audience access tokens must carry.
    pub fn token_audience(&self) -> &str {
        &self.token_audience
    }

    /// The local-backend test relaxations apply to the active API origin.
    pub fn trusts_local_backend(&self) -> bool {
        self.origins().trust_local
    }

    /// Current active API base URL.
    pub fn base(&self) -> String {
        self.origins().base.clone()
    }

    /// Initial default API base URL before any runtime bootstrap override.
    pub fn default_base(&self) -> &str {
        &self.default_base
    }

    /// True when a runtime bootstrap origin override is active.
    pub fn has_origin_override(&self) -> bool {
        self.origins().is_override
    }

    /// Whether write-only `route-reports` are configured to use a dedicated
    /// telemetry origin separate from the active `base`.
    pub fn has_dedicated_telemetry_origin(&self) -> bool {
        let origins = self.origins();
        origins
            .telemetry_base
            .as_deref()
            .is_some_and(|tele| !same_http_origin(tele, &origins.base))
    }

    /// Effective base URL used for write-only `route-reports` telemetry.
    pub fn telemetry_base(&self) -> String {
        let origins = self.origins();
        origins
            .telemetry_base
            .clone()
            .unwrap_or_else(|| origins.base.clone())
    }

    /// Dedicated telemetry origin when explicitly configured, else `None`.
    pub fn dedicated_telemetry_base(&self) -> Option<String> {
        self.origins().telemetry_base.clone()
    }

    /// After an explicitly requested diagnostic, recover only when it proves
    /// an alternate TLS-valid API address. This lasts for this Api origin;
    /// it changes no system settings and stores no IP addresses.
    pub fn recover_dns_from(&self, report: &crate::reachability::Report) -> bool {
        let origins = self.origins();
        let enabled = origins
            .dns_recovery
            .as_ref()
            .is_some_and(|dns| dns.enable_from(report));
        if enabled {
            origins.api_recovery.promote_manual_doh();
        }
        enabled
    }

    fn endpoint_on_for(origins: &ApiOrigins, base_raw: &str, path: &str) -> Result<Url, ApiError> {
        let mut url =
            Url::parse(base_raw).map_err(|_| ApiError::Config("API base URL is invalid"))?;
        let local_http = url.scheme() == "http"
            && ((origins.trust_local && is_loopback_base(base_raw))
                || (cfg!(debug_assertions) && is_loopback_base(base_raw)));
        if url.scheme() != "https" && !local_http {
            return Err(ApiError::Config("API base URL must use HTTPS"));
        }
        let prefix = url.path().trim_end_matches('/').to_string();
        url.set_path(&format!("{prefix}{path}"));
        url.set_query(None);
        url.set_fragment(None);
        Ok(url)
    }

    /// `base` + `path`, keeping any path prefix of the base. HTTPS only,
    /// except loopback hosts in debug builds or under the test switch.
    pub fn endpoint(&self, path: &str) -> Result<Url, ApiError> {
        let origins = self.origins();
        Self::endpoint_on_for(&origins, &origins.base, path)
    }

    /// Effective telemetry `base` + `path` for write-only `route-reports`.
    pub fn telemetry_endpoint(&self, path: &str) -> Result<Url, ApiError> {
        let origins = self.origins();
        let tele = origins.telemetry_base.as_deref().unwrap_or(&origins.base);
        Self::endpoint_on_for(&origins, tele, path)
    }

    /// Builds a replayable [`crate::recovery::BufferedRequest`] merging the
    /// client's default headers (which `reqwest` applies only at execute time).
    fn buffer_request(
        &self,
        request: &reqwest::Request,
        timeout: Option<Duration>,
        is_sse: bool,
    ) -> Option<crate::recovery::BufferedRequest> {
        let mut buffered =
            crate::recovery::BufferedRequest::from_reqwest(request, timeout, is_sse)?;
        for (name, value) in &self.default_headers {
            if !buffered.headers.contains_key(name) {
                buffered.headers.insert(name.clone(), value.clone());
            }
        }
        Some(buffered)
    }

    /// Sends directly first (`no_proxy`), escalating on eligible transport
    /// failures through automatic physical-path DoH/ECH (Tier 1), any configured
    /// foreign OS system proxy (excluding our own loopback proxy), and the
    /// out-of-band bootstrap relay (Tier 2).
    async fn send_on(
        &self,
        origins: &ApiOrigins,
        request: reqwest::RequestBuilder,
    ) -> Result<HttpResponse, ApiError> {
        self.send_with(
            origins,
            &origins.http,
            &origins.direct,
            &origins.api_recovery,
            request,
            Some(Duration::from_secs(20)),
            false,
            true,
        )
        .await
    }

    async fn send_direct_to_origin(
        &self,
        origins: &ApiOrigins,
        origin: &Arc<crate::recovery::RecoveryOrigin>,
        request: reqwest::RequestBuilder,
    ) -> Result<HttpResponse, ApiError> {
        self.send_with(
            origins,
            &origins.direct,
            &origins.direct,
            origin,
            request,
            Some(Duration::from_secs(20)),
            false,
            false,
        )
        .await
    }

    fn foreign_sysproxy_for(&self, origins: &ApiOrigins, url: &Url) -> Option<Url> {
        crate::sysproxy::for_url_with_override(
            url,
            Some(&self.self_proxy),
            origins.test_sysproxy.as_ref(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_with(
        &self,
        origins: &ApiOrigins,
        sysproxy_http: &reqwest::Client,
        direct: &reqwest::Client,
        origin: &Arc<crate::recovery::RecoveryOrigin>,
        request: reqwest::RequestBuilder,
        timeout: Option<Duration>,
        is_sse: bool,
        allow_sysproxy_fallback: bool,
    ) -> Result<HttpResponse, ApiError> {
        use crate::recovery::{PreRelayOutcome, RecoveryError, RecoveryTier};

        let built = request.build().map_err(ApiError::Transport)?;
        let buffered = self.buffer_request(&built, timeout, is_sse);
        let buf_is_idempotent = buffered
            .as_ref()
            .is_some_and(crate::recovery::BufferedRequest::is_idempotent)
            || is_sse
            || matches!(
                *built.method(),
                reqwest::Method::GET | reqwest::Method::HEAD
            );
        let recovery_on = origin.is_enabled() || origin.has_relay();
        let start_gen = origin.generation();

        if recovery_on {
            if let Some(ref buf) = buffered {
                let active_tier = origin.current_tier();
                if active_tier != RecoveryTier::Direct {
                    let sysproxy_clone =
                        allow_sysproxy_fallback.then(|| built.try_clone()).flatten();
                    return match origin
                        .try_elevated_before_sysproxy(buf, active_tier, start_gen)
                        .await
                    {
                        PreRelayOutcome::Recovered(resp) => Ok(HttpResponse::Recovered(resp)),
                        PreRelayOutcome::Abort(err) => {
                            Err(ApiError::RecoveryTransport(err.into_message()))
                        }
                        PreRelayOutcome::Continue {
                            mut error,
                            try_relay,
                        } => {
                            if let Some(req) = sysproxy_clone {
                                if let Some(proxy) = self.foreign_sysproxy_for(origins, req.url()) {
                                    tracing::info!(
                                        proxy = %proxy.host_str().unwrap_or_default(),
                                        port = proxy.port_or_known_default().unwrap_or_default(),
                                        "API: elevated recovery failed, trying foreign OS proxy fallback"
                                    );
                                    match sysproxy_http.execute(req).await {
                                        Ok(response) => {
                                            origin.note_direct_success(start_gen);
                                            return Ok(HttpResponse::Reqwest(response));
                                        }
                                        Err(proxy_err) => {
                                            if !(proxy_err.is_connect() || buf_is_idempotent) {
                                                return Err(ApiError::Transport(proxy_err));
                                            }
                                            error =
                                                RecoveryError::PreWrite(error_chain(&proxy_err));
                                        }
                                    }
                                }
                            }
                            origin
                                .finish_with_relay_or_fail(buf, start_gen, error, try_relay)
                                .await
                                .map(HttpResponse::Recovered)
                                .map_err(|err| ApiError::RecoveryTransport(err.into_message()))
                        }
                    };
                }
                if origin.in_cooldown() {
                    if allow_sysproxy_fallback
                        && self.foreign_sysproxy_for(origins, built.url()).is_some()
                    {
                        if let Ok(response) = sysproxy_http.execute(built).await {
                            origin.note_direct_success(start_gen);
                            return Ok(HttpResponse::Reqwest(response));
                        }
                    }
                    return Err(ApiError::RecoveryTransport(
                        "control-plane recovery cooling down".into(),
                    ));
                }
            }
        }

        let sysproxy_clone = allow_sysproxy_fallback.then(|| built.try_clone()).flatten();
        match direct.execute(built).await {
            Ok(response) => {
                origin.note_direct_success(start_gen);
                Ok(HttpResponse::Reqwest(response))
            }
            Err(direct_error) => {
                let can_replay = direct_error.is_connect() || buf_is_idempotent;
                if !can_replay {
                    return Err(ApiError::Transport(direct_error));
                }

                if recovery_on {
                    if let Some(ref buf) = buffered {
                        let detail = error_chain(&direct_error);
                        let (mut prior_error, try_relay) = match origin
                            .try_tier1_after_direct_failure(buf, start_gen, detail)
                            .await
                        {
                            PreRelayOutcome::Recovered(resp) => {
                                return Ok(HttpResponse::Recovered(resp));
                            }
                            PreRelayOutcome::Abort(err) => {
                                return Err(ApiError::RecoveryTransport(err.into_message()));
                            }
                            PreRelayOutcome::Continue { error, try_relay } => (error, try_relay),
                        };

                        if let Some(req) = sysproxy_clone {
                            if let Some(proxy) = self.foreign_sysproxy_for(origins, req.url()) {
                                tracing::info!(
                                    proxy = %proxy.host_str().unwrap_or_default(),
                                    port = proxy.port_or_known_default().unwrap_or_default(),
                                    "API: direct and Tier 1 unreachable, trying foreign OS proxy fallback"
                                );
                                match sysproxy_http.execute(req).await {
                                    Ok(response) => {
                                        origin.note_direct_success(start_gen);
                                        return Ok(HttpResponse::Reqwest(response));
                                    }
                                    Err(proxy_err) => {
                                        if !(proxy_err.is_connect() || buf_is_idempotent) {
                                            return Err(ApiError::Transport(proxy_err));
                                        }
                                        prior_error =
                                            RecoveryError::PreWrite(error_chain(&proxy_err));
                                    }
                                }
                            }
                        }

                        return origin
                            .finish_with_relay_or_fail(buf, start_gen, prior_error, try_relay)
                            .await
                            .map(HttpResponse::Recovered)
                            .map_err(|err| ApiError::RecoveryTransport(err.into_message()));
                    }
                }

                if let Some(req) = sysproxy_clone {
                    if let Some(proxy) = self.foreign_sysproxy_for(origins, req.url()) {
                        tracing::info!(
                            proxy = %proxy.host_str().unwrap_or_default(),
                            port = proxy.port_or_known_default().unwrap_or_default(),
                            error = %error_chain(&direct_error),
                            "API: direct path unreachable, trying foreign OS proxy fallback"
                        );
                        return sysproxy_http
                            .execute(req)
                            .await
                            .map(HttpResponse::Reqwest)
                            .map_err(ApiError::Transport);
                    }
                }

                Err(ApiError::Transport(direct_error))
            }
        }
    }

    /// Unauthenticated device-authorization call.
    pub async fn post_public<T: DeserializeOwned>(
        &self,
        path: &str,
        body: &Value,
    ) -> Result<T, ApiError> {
        let origins = self.origins();
        let url = Self::endpoint_on_for(&origins, &origins.base, path)?;
        let mut request = origins.http.post(url);
        if let Some(audience) = &self.header_audience {
            request = request.header("X-Product-Aud", audience);
        }
        decode("POST", self.send_on(&origins, request.json(body)).await).await
    }

    async fn get_bearer<T: DeserializeOwned>(
        &self,
        path: &str,
        token: &str,
    ) -> Result<T, ApiError> {
        let origins = self.origins();
        let url = Self::endpoint_on_for(&origins, &origins.base, path)?;
        let request = origins.http.get(url).bearer_auth(token);
        decode("GET", self.send_on(&origins, request).await).await
    }

    /// `GET /users/me`.
    pub async fn account(&self, token: &str) -> Result<UserInfo, ApiError> {
        let user: UserResponse = self.get_bearer(PATH_USERS_ME, token).await?;
        Ok(user.into_user_info())
    }

    /// `GET /me/teams`.
    pub async fn teams(&self, token: &str) -> Result<Vec<TeamEntry>, ApiError> {
        let list: TeamListResponse = self.get_bearer(PATH_TEAMS, token).await?;
        Ok(list.items)
    }

    /// `POST /me/switch-team`; returns the team and a fresh access token
    /// bound to it.
    pub async fn switch_team(
        &self,
        token: &str,
        team_id: &str,
    ) -> Result<SwitchTeamResponse, ApiError> {
        let origins = self.origins();
        let url = Self::endpoint_on_for(&origins, &origins.base, PATH_SWITCH_TEAM)?;
        let request = origins
            .http
            .post(url)
            .bearer_auth(token)
            .json(&serde_json::json!({ "team_id": team_id }));
        decode("POST", self.send_on(&origins, request).await).await
    }

    async fn get_query<T: DeserializeOwned>(
        &self,
        path: &str,
        token: &str,
        query: &[(&str, String)],
    ) -> Result<T, ApiError> {
        let origins = self.origins();
        let mut url = Self::endpoint_on_for(&origins, &origins.base, path)?;
        url.query_pairs_mut()
            .extend_pairs(query.iter().map(|(key, value)| (*key, value.as_str())));
        let request = origins.http.get(url).bearer_auth(token);
        decode("GET", self.send_on(&origins, request).await).await
    }

    async fn put_query<T: DeserializeOwned>(
        &self,
        path: &str,
        token: &str,
        query: &[(&str, String)],
    ) -> Result<T, ApiError> {
        let origins = self.origins();
        let mut url = Self::endpoint_on_for(&origins, &origins.base, path)?;
        if !query.is_empty() {
            url.query_pairs_mut()
                .extend_pairs(query.iter().map(|(key, value)| (*key, value.as_str())));
        }
        let request = origins.http.put(url).bearer_auth(token);
        decode("PUT", self.send_on(&origins, request).await).await
    }

    /// `GET /messages?page=&page_size=`: newest first.
    pub async fn messages(
        &self,
        token: &str,
        page: u32,
        page_size: u32,
    ) -> Result<MessagePage, ApiError> {
        self.get_query(
            PATH_MESSAGES,
            token,
            &[
                ("page", page.to_string()),
                ("page_size", page_size.to_string()),
            ],
        )
        .await
    }

    /// `GET /messages/unread-count`.
    pub async fn unread_count(&self, token: &str) -> Result<u64, ApiError> {
        let count: UnreadCount = self.get_bearer(PATH_MESSAGES_UNREAD, token).await?;
        Ok(count.count)
    }

    /// `GET /messages/unread-stream`: opens an SSE stream for real-time unread
    /// badge updates using the streaming HTTP client (no global 20 s timeout).
    pub async fn open_unread_stream(
        &self,
        token: &str,
        header_timeout: Duration,
    ) -> Result<crate::sse::UnreadStream, ApiError> {
        let origins = self.origins();
        let url = Self::endpoint_on_for(&origins, &origins.base, PATH_MESSAGES_UNREAD_STREAM)?;
        let request = origins
            .stream_http
            .get(url)
            .bearer_auth(token)
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .header(reqwest::header::CACHE_CONTROL, "no-store");
        let response = tokio::time::timeout(
            header_timeout,
            self.send_with(
                &origins,
                &origins.stream_http,
                &origins.stream_direct,
                &origins.api_recovery,
                request,
                Some(header_timeout),
                true,
                true,
            ),
        )
        .await
        .map_err(|_| ApiError::Decode("unread stream header timeout"))??;
        let response = check_status("GET", response).await?;
        if response.status() != StatusCode::OK {
            return Err(ApiError::Decode("unread stream unexpected status"));
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok());
        if !crate::sse::is_event_stream(content_type) {
            return Err(ApiError::Decode(
                "unread stream did not return text/event-stream",
            ));
        }
        Ok(response.into_unread_stream())
    }

    /// `PUT /messages/{id}/read` (idempotent).
    pub async fn mark_message_read(&self, token: &str, id: u64) -> Result<(), ApiError> {
        let _: Value = self
            .put_query(&format!("{PATH_MESSAGES}/{id}/read"), token, &[])
            .await?;
        Ok(())
    }

    /// `POST /devices/register`: registers (or re-registers) this install for
    /// push. On the desktop channel the push token is only in this answer.
    pub async fn register_device(
        &self,
        token: &str,
        body: &crate::device::DeviceRegistrationRequest,
    ) -> Result<DeviceRegistration, ApiError> {
        let origins = self.origins();
        let url = Self::endpoint_on_for(&origins, &origins.base, PATH_DEVICES_REGISTER)?;
        let request = origins.http.post(url).bearer_auth(token).json(body);
        decode("POST", self.send_on(&origins, request).await).await
    }

    /// `POST /devices/unregister`: disables the device holding an APNs or
    /// FCM `push_token` (official channels; desktop devices use
    /// [`Self::delete_device`]).
    pub async fn unregister_push_token(
        &self,
        token: &str,
        push_token: &str,
    ) -> Result<(), ApiError> {
        let origins = self.origins();
        let url = Self::endpoint_on_for(&origins, &origins.base, PATH_DEVICES_UNREGISTER)?;
        let request = origins
            .http
            .post(url)
            .bearer_auth(token)
            .json(&serde_json::json!({ "token": push_token }));
        let response = self.send_on(&origins, request).await?;
        check_status("POST", response).await.map(|_| ())
    }

    /// `DELETE /devices/{id}`; an unknown device counts as deleted.
    pub async fn delete_device(&self, token: &str, id: u64) -> Result<(), ApiError> {
        let origins = self.origins();
        let url = Self::endpoint_on_for(&origins, &origins.base, &format!("{PATH_DEVICES}/{id}"))?;
        let request = origins.http.delete(url).bearer_auth(token);
        let response = self.send_on(&origins, request).await?;
        match check_status("DELETE", response).await {
            Ok(_) => Ok(()),
            Err(ApiError::Status { status, .. }) if status == StatusCode::NOT_FOUND => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// `GET /devices/apple/config`: topic and environment availability (#539).
    pub async fn apple_push_config(
        &self,
        token: &str,
    ) -> Result<crate::device::ApplePushConfig, ApiError> {
        self.get_bearer(PATH_APPLE_CONFIG, token).await
    }

    /// `POST /devices/apple/installations`: resolve or create an installation proof.
    pub async fn resolve_apple_installation(
        &self,
        token: &str,
        body: &crate::device::AppleInstallationRequest,
    ) -> Result<crate::device::AppleInstallationResponse, ApiError> {
        if !crate::device::valid_non_nil_uuid(&body.installation_id) {
            return Err(ApiError::Config("invalid Apple installation id"));
        }
        let origins = self.origins();
        let url = Self::endpoint_on_for(&origins, &origins.base, PATH_APPLE_INSTALLATIONS)?;
        let request = origins.http.post(url).bearer_auth(token).json(body);
        decode("POST", self.send_on(&origins, request).await).await
    }

    /// `POST /devices/apple/installations/{id}/bindings`: bind the active login session.
    pub async fn bind_apple_installation(
        &self,
        token: &str,
        installation_id: &str,
        body: &crate::device::AppleBindingRequest,
    ) -> Result<crate::device::AppleInstallationResponse, ApiError> {
        if !crate::device::valid_non_nil_uuid(installation_id)
            || !crate::device::valid_non_nil_uuid(&body.request_id)
            || body
                .expected_binding_id
                .as_deref()
                .is_some_and(|id| !crate::device::valid_non_nil_uuid(id))
        {
            return Err(ApiError::Config("invalid Apple binding request"));
        }
        let path = format!("{PATH_APPLE_INSTALLATIONS}/{installation_id}/bindings");
        let origins = self.origins();
        let url = Self::endpoint_on_for(&origins, &origins.base, &path)?;
        let request = origins.http.post(url).bearer_auth(token).json(body);
        decode("POST", self.send_on(&origins, request).await).await
    }

    /// `POST /devices/apple/installations/{id}/registrations`: register or rotate an APNs token.
    pub async fn register_apple_device(
        &self,
        token: &str,
        installation_id: &str,
        body: &crate::device::AppleRegistrationRequest,
    ) -> Result<crate::device::AppleRegistrationResponse, ApiError> {
        if !crate::device::valid_non_nil_uuid(installation_id)
            || !crate::device::valid_non_nil_uuid(&body.binding_id)
            || !crate::device::valid_non_nil_uuid(&body.request_id)
            || body
                .expected_registration_id
                .as_deref()
                .is_some_and(|id| !crate::device::valid_non_nil_uuid(id))
        {
            return Err(ApiError::Config("invalid Apple registration request"));
        }
        let path = format!("{PATH_APPLE_INSTALLATIONS}/{installation_id}/registrations");
        let origins = self.origins();
        let url = Self::endpoint_on_for(&origins, &origins.base, &path)?;
        let request = origins.http.post(url).bearer_auth(token).json(body);
        decode("POST", self.send_on(&origins, request).await).await
    }

    /// `DELETE /devices/apple/installations/{id}/bindings/{binding_id}` on sign-out.
    pub async fn unbind_apple_installation(
        &self,
        token: &str,
        installation_id: &str,
        binding_id: &str,
        installation_secret: &str,
    ) -> Result<(), ApiError> {
        if !crate::device::valid_non_nil_uuid(installation_id)
            || !crate::device::valid_non_nil_uuid(binding_id)
        {
            return Err(ApiError::Config("invalid Apple unbind identifier"));
        }
        let path = format!("{PATH_APPLE_INSTALLATIONS}/{installation_id}/bindings/{binding_id}");
        let origins = self.origins();
        let url = Self::endpoint_on_for(&origins, &origins.base, &path)?;
        let request = origins
            .http
            .delete(url)
            .bearer_auth(token)
            .json(&serde_json::json!({ "installation_secret": installation_secret }));
        let response = self.send_on(&origins, request).await?;
        match check_status("DELETE", response).await {
            Ok(_) => Ok(()),
            Err(ApiError::Status { status, .. }) if status == StatusCode::NOT_FOUND => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// `GET /messages/deliveries/{delivery_id}`: exchange a push `delivery_id`
    /// (`push:<id>`) for the current user's authorized inbox message (#539).
    pub async fn message_by_delivery(
        &self,
        token: &str,
        delivery_id: &str,
    ) -> Result<Option<Message>, ApiError> {
        if !crate::device::valid_apple_delivery_id(delivery_id) {
            return Err(ApiError::Config("invalid push delivery id"));
        }
        let path = format!("{PATH_MESSAGES_DELIVERIES}/{delivery_id}");
        match self.get_bearer::<Message>(&path, token).await {
            Ok(message) => Ok(Some(message)),
            Err(ApiError::Status { status, .. }) if status == StatusCode::NOT_FOUND => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// `PUT /messages/{id}/unread`.
    pub async fn mark_message_unread(&self, token: &str, id: u64) -> Result<(), ApiError> {
        let _: Value = self
            .put_query(&format!("{PATH_MESSAGES}/{id}/unread"), token, &[])
            .await?;
        Ok(())
    }

    /// `PUT /messages/read-all?up_to_id=`.
    pub async fn mark_all_messages_read(&self, token: &str, up_to_id: u64) -> Result<(), ApiError> {
        let _: Value = self
            .put_query(
                PATH_MESSAGES_READ_ALL,
                token,
                &[("up_to_id", up_to_id.to_string())],
            )
            .await?;
        Ok(())
    }

    /// `GET /me/proxy-profile` as raw bytes (with any valid `/`-relative
    /// `routing.rule_sets[].url` resolved against the active `base`); the core
    /// validates the document. Explicitly advertises supported ingress
    /// protocols (#1015).
    pub async fn proxy_profile(&self, token: &str) -> Result<Vec<u8>, ApiError> {
        let origins = self.origins();
        let mut url = Self::endpoint_on_for(&origins, &origins.base, PATH_PROXY_PROFILE)?;
        url.set_query(Some(&format!(
            "protocols={}",
            crate::profile::SUPPORTED_PROTOCOLS_QUERY
        )));
        let request = origins
            .http
            .get(url)
            .bearer_auth(token)
            .header("Cache-Control", "no-cache");
        let response = self.send_on(&origins, request).await?;
        let response = check_status("GET", response).await?;
        let bytes = response.bytes().await?;
        Ok(resolve_profile_rule_set_urls(&bytes, &origins.base))
    }

    /// `GET /api/v1/teams/{team_id}/route-dispatch`: fetches per-instance
    /// primary/backup ingress order and failover policy.
    pub async fn route_dispatch(
        &self,
        token: &str,
        team_id: &str,
        instance_id: Option<&str>,
        network_type: Option<crate::route_dispatch::NetworkType>,
    ) -> Result<crate::route_dispatch::RouteDispatchResponse, ApiError> {
        if !crate::route_dispatch::valid_team_id(team_id) {
            return Err(ApiError::Config("invalid team id"));
        }
        let origins = self.origins();
        let path = format!("{PATH_TEAMS_BASE}/{team_id}/route-dispatch");
        let mut url = Self::endpoint_on_for(&origins, &origins.base, &path)?;
        {
            let mut pairs = url.query_pairs_mut();
            if let Some(instance_id) = instance_id.filter(|id| !id.is_empty()) {
                pairs.append_pair("instance_id", instance_id);
            }
            if let Some(network_type) =
                network_type.filter(|nt| *nt != crate::route_dispatch::NetworkType::Unknown)
            {
                pairs.append_pair("network_type", network_type.as_str());
            }
        }
        let existing = url.query().map(str::to_owned);
        let protocols_param = format!("protocols={}", crate::profile::SUPPORTED_PROTOCOLS_QUERY);
        let combined = match existing {
            Some(q) if !q.is_empty() => format!("{q}&{protocols_param}"),
            _ => protocols_param,
        };
        url.set_query(Some(&combined));
        let request = origins.http.get(url).bearer_auth(token);
        decode("GET", self.send_on(&origins, request).await).await
    }

    /// `POST /api/v1/teams/{team_id}/route-reports`: submits up to 16
    /// anonymized ingress telemetry samples (`202 Accepted`) directly to the
    /// write-only telemetry origin without traversing any proxy (#1083).
    pub async fn route_reports(
        &self,
        token: &str,
        team_id: &str,
        report_token: Option<&str>,
        samples: &[crate::route_dispatch::RouteReportSample],
    ) -> Result<crate::route_dispatch::RouteReportsResponse, ApiError> {
        if !crate::route_dispatch::valid_team_id(team_id) {
            return Err(ApiError::Config("invalid team id"));
        }
        if samples.is_empty() {
            return Ok(crate::route_dispatch::RouteReportsResponse {
                accepted: 0,
                dropped: 0,
                observed_carrier: None,
            });
        }
        let origins = self.origins();
        let path = format!("{PATH_TEAMS_BASE}/{team_id}/route-reports");
        let tele = origins.telemetry_base.as_deref().unwrap_or(&origins.base);
        let url = Self::endpoint_on_for(&origins, tele, &path)?;
        let body =
            crate::route_dispatch::RouteReportsRequest::with_report_token(samples, report_token);
        let request = origins.direct.post(url).bearer_auth(token).json(&body);
        let origin = origins
            .telemetry_recovery
            .as_ref()
            .unwrap_or(&origins.api_recovery);
        decode(
            "POST",
            self.send_direct_to_origin(&origins, origin, request).await,
        )
        .await
    }
}

fn has_encoded_traversal_char(s: &str) -> bool {
    s.as_bytes().windows(3).any(|w| {
        w[0] == b'%'
            && (w[1..].eq_ignore_ascii_case(b"2e")
                || w[1..].eq_ignore_ascii_case(b"2f")
                || w[1..].eq_ignore_ascii_case(b"5c"))
    })
}

fn clean_rule_set_path(path: &str, allow_empty: bool) -> bool {
    if path.is_empty() {
        return allow_empty;
    }
    path.starts_with('/')
        && !path.starts_with("//")
        && !path.contains("//")
        && !path.bytes().any(|b| b <= b' ' || b == b'\\' || b == b'#')
        && !path.split('/').any(|seg| seg == "." || seg == "..")
        && !has_encoded_traversal_char(path)
}

fn https_rule_set_base(api_base: &str) -> Result<(Url, String), &'static str> {
    let trimmed = api_base.trim();
    if trimmed.is_empty()
        || trimmed
            .bytes()
            .any(|b| b <= b' ' || b == b'\\' || b == b'#' || b == b'?')
    {
        return Err("API base URL is invalid");
    }
    let Some((_, after_scheme)) = trimmed.split_once("://") else {
        return Err("API base URL is invalid");
    };
    if let Some(slash) = after_scheme.find('/') {
        let raw_prefix = after_scheme[slash..].trim_end_matches('/');
        if !clean_rule_set_path(raw_prefix, true) {
            return Err("API base URL path is invalid");
        }
    }
    let mut url = Url::parse(trimmed).map_err(|_| "API base URL is invalid")?;
    if url.scheme() != "https" {
        return Err("API base URL must use HTTPS");
    }
    if url.host_str().is_none_or(str::is_empty)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("API base URL is invalid");
    }
    let prefix = url.path().trim_end_matches('/').to_string();
    if !clean_rule_set_path(&prefix, true) {
        return Err("API base URL path is invalid");
    }
    url.set_path("/");
    Ok((url, prefix))
}

/// Resolves a `/`-relative rule-set path or validates a same-origin `https://`
/// rule-set URL against `api_base` (#667).
pub fn resolve_rule_set_url(api_base: &str, raw: &str) -> Result<String, &'static str> {
    if raw.is_empty() || raw.bytes().any(|b| b <= b' ' || b == b'\\' || b == b'#') {
        return Err("rule set URL is invalid");
    }
    let (mut base, prefix) = https_rule_set_base(api_base)?;
    if raw.starts_with('/') {
        let (raw_path, raw_query) = match raw.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (raw, None),
        };
        if !clean_rule_set_path(raw_path, false) {
            return Err("rule set relative path is invalid");
        }
        base.set_path(&format!("{prefix}{raw_path}"));
        base.set_query(raw_query);
        return Ok(base.into());
    }
    let before_query = raw.split_once('?').map_or(raw, |(path, _)| path);
    let Some((_, after_scheme)) = before_query.split_once("://") else {
        return Err("rule set URL must be an absolute https URL");
    };
    if let Some(slash) = after_scheme.find('/') {
        let raw_path = &after_scheme[slash..];
        if raw_path != "/" && !clean_rule_set_path(raw_path, false) {
            return Err("rule set URL path is invalid");
        }
    }
    let url = Url::parse(raw).map_err(|_| "rule set URL is invalid")?;
    if url.scheme() != "https"
        || url.host_str() != base.host_str()
        || url.port_or_known_default() != base.port_or_known_default()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err("rule set URL must match the API base origin");
    }
    Ok(raw.to_string())
}

/// Rewrites valid `/`-relative `routing.rule_sets[].url` entries onto `api_base`
/// (`https://` only). Profiles whose rule-set URLs are already non-relative are
/// returned byte-for-byte unchanged; malformed or unsafe relative paths stay
/// untouched so `ppvpn-core` rejects them with `RULE_SET_URL_INVALID`.
pub fn resolve_profile_rule_set_urls(raw: &[u8], api_base: &str) -> Vec<u8> {
    let Ok(mut doc) = serde_json::from_slice::<Value>(raw) else {
        return raw.to_vec();
    };
    let Some(sets) = doc
        .pointer_mut("/routing/rule_sets")
        .and_then(Value::as_array_mut)
    else {
        return raw.to_vec();
    };
    if !sets.iter().any(|set| {
        set.get("url")
            .and_then(Value::as_str)
            .is_some_and(|url| url.starts_with('/'))
    }) {
        return raw.to_vec();
    }
    let mut changed = false;
    for set in sets {
        let Some(current) = set.get("url").and_then(Value::as_str) else {
            continue;
        };
        if !current.starts_with('/') {
            continue;
        }
        if let Ok(resolved) = resolve_rule_set_url(api_base, current) {
            if let Some(obj) = set.as_object_mut() {
                obj.insert("url".to_string(), Value::String(resolved));
                changed = true;
            }
        }
    }
    if changed {
        serde_json::to_vec(&doc).unwrap_or_else(|_| raw.to_vec())
    } else {
        raw.to_vec()
    }
}

enum HttpResponse {
    Reqwest(reqwest::Response),
    Recovered(crate::recovery::RecoveryResponse),
}

impl HttpResponse {
    fn status(&self) -> StatusCode {
        match self {
            Self::Reqwest(r) => r.status(),
            Self::Recovered(r) => r.status,
        }
    }

    fn url(&self) -> &Url {
        match self {
            Self::Reqwest(r) => r.url(),
            Self::Recovered(r) => &r.url,
        }
    }

    fn headers(&self) -> &reqwest::header::HeaderMap {
        match self {
            Self::Reqwest(r) => r.headers(),
            Self::Recovered(r) => &r.headers,
        }
    }

    async fn bytes(self) -> Result<bytes::Bytes, ApiError> {
        match self {
            Self::Reqwest(r) => r.bytes().await.map_err(ApiError::Transport),
            Self::Recovered(r) => match r.body {
                crate::recovery::RecoveryBody::Buffered(bytes) => Ok(bytes),
                crate::recovery::RecoveryBody::Stream(body) => {
                    use http_body_util::BodyExt as _;
                    body.collect()
                        .await
                        .map(|c| c.to_bytes())
                        .map_err(|e| ApiError::RecoveryTransport(e.to_string()))
                }
            },
        }
    }

    fn into_unread_stream(self) -> crate::sse::UnreadStream {
        match self {
            Self::Reqwest(r) => crate::sse::UnreadStream::new(r),
            Self::Recovered(r) => match r.body {
                crate::recovery::RecoveryBody::Stream(body) => {
                    crate::sse::UnreadStream::from_hyper(body)
                }
                crate::recovery::RecoveryBody::Buffered(_) => {
                    unreachable!("SSE requests always return RecoveryBody::Stream")
                }
            },
        }
    }
}

async fn check_status(method: &str, response: HttpResponse) -> Result<HttpResponse, ApiError> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    // Path only: queries (paging cursors) are left out, and credentials
    // travel in headers or bodies, never in the URL.
    let request = format!("{method} {}", response.url().path());
    let retry_after = parse_retry_after(response.headers());
    let problem = response
        .bytes()
        .await
        .ok()
        .and_then(|bytes| serde_json::from_slice::<ApiProblem>(&bytes).ok());
    let (code, message, expired_at, detail) = match problem {
        Some(problem) => (
            problem.code,
            problem.message,
            problem.expired_at,
            problem.detail,
        ),
        None => (None, None, None, None),
    };
    let expired_at = expired_at.filter(|at| is_timestamp(at));
    let code = code.filter(|code| code.len() <= MAX_PROBLEM_CODE_LEN);
    if let Some(message) = message.filter(|message| !message.is_empty()) {
        tracing::info!(
            %request,
            status = status.as_u16(),
            code = code.as_deref().unwrap_or(""),
            "backend problem: {}",
            message.chars().take(300).collect::<String>()
        );
    }
    Err(ApiError::Status {
        request,
        status,
        code,
        expired_at,
        detail: detail.as_deref().and_then(display_detail),
        retry_after,
    })
}

/// Parses an integer-seconds `Retry-After` response header.
fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let raw = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    let secs: u64 = raw.trim().parse().ok()?;
    Some(Duration::from_secs(secs))
}

/// `detail` as one printable line of at most [`MAX_PROBLEM_DETAIL_LEN`]
/// characters, or `None` when nothing is left.
fn display_detail(detail: &str) -> Option<String> {
    let line = detail
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_PROBLEM_DETAIL_LEN)
        .collect::<String>();
    (!line.is_empty()).then_some(line)
}

/// Marks the subscription end inside a `SubscriptionExpired` error detail.
pub const EXPIRED_AT_TAG: &str = "expired_at=";

/// A plausible RFC 3339 timestamp (only its characters and length are
/// checked; it is shown, never computed with).
fn is_timestamp(value: &str) -> bool {
    (10..=40).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b':' | b'+' | b'.'))
}

/// The subscription end carried in a `SubscriptionExpired` detail.
pub fn expired_at_from_detail(detail: &str) -> Option<String> {
    detail
        .split(' ')
        .find_map(|part| part.strip_prefix(EXPIRED_AT_TAG))
        .filter(|at| is_timestamp(at))
        .map(str::to_string)
}

async fn decode<T: DeserializeOwned>(
    method: &str,
    sent: Result<HttpResponse, ApiError>,
) -> Result<T, ApiError> {
    let response = check_status(method, sent?).await?;
    let bytes = response.bytes().await?;
    serde_json::from_slice(&bytes)
        .map_err(|_| ApiError::Decode("backend returned an invalid response"))
}

// ---------------------------------------------------------------------------
// Response models
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Messages (notifications)
// ---------------------------------------------------------------------------

/// One backend message, parsed leniently (old messages may lack fields).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Message {
    pub id: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub content: String,
    #[serde(default, rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub event_key: String,
    #[serde(default)]
    pub severity: String,
    #[serde(default)]
    pub deep_link: String,
    #[serde(default)]
    pub push: bool,
    #[serde(default)]
    pub is_read: bool,
    #[serde(default)]
    pub created_at: String,
}

/// `POST /devices/register` answer.
#[derive(Deserialize, Debug)]
pub struct DeviceRegistration {
    pub id: u64,
    /// The self-hosted channel's token (desktop platforms only; empty for
    /// APNs and FCM devices).
    #[serde(default)]
    pub push_token: String,
}

#[derive(Deserialize, Debug, Default)]
pub struct MessagePage {
    #[serde(default)]
    pub items: Vec<Message>,
    #[serde(default)]
    pub total: u64,
}

#[derive(Deserialize)]
struct UnreadCount {
    #[serde(default)]
    count: u64,
}

#[derive(Deserialize)]
struct UserResponse {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    avatar: Option<String>,
    /// Not in the backend's `/users/me` today (identifiers live in
    /// credentials); read when it is added.
    #[serde(default)]
    email: Option<String>,
}

/// The signed-in user (`GET /users/me`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct UserInfo {
    pub id: String,
    pub name: String,
    pub avatar_url: Option<String>,
    pub email: Option<String>,
}

impl UserResponse {
    fn into_user_info(self) -> UserInfo {
        UserInfo {
            id: self.id,
            name: self.name,
            avatar_url: self.avatar.filter(|url| !url.is_empty()),
            email: self.email.filter(|email| !email.trim().is_empty()),
        }
    }
}

#[derive(Deserialize)]
struct TeamListResponse {
    #[serde(default)]
    items: Vec<TeamEntry>,
}

/// One `GET /me/teams` item.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct TeamEntry {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub is_personal: bool,
    /// The team the current access token is bound to.
    #[serde(default)]
    pub is_default: bool,
    /// `active`, `disabled` or `deleted`; absent means active.
    #[serde(default)]
    pub status: Option<String>,
}

impl TeamEntry {
    /// `active`, or no status at all.
    pub fn is_active(&self) -> bool {
        matches!(self.status.as_deref(), None | Some("active"))
    }
}

#[derive(Deserialize)]
pub struct SwitchTeamResponse {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub is_personal: bool,
    #[serde(default)]
    pub token: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct Layer(&'static str, Option<Box<Layer>>);

    impl std::fmt::Display for Layer {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.0)
        }
    }

    impl std::error::Error for Layer {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            self.1.as_deref().map(|layer| layer as _)
        }
    }

    #[test]
    fn the_error_chain_names_every_cause_once() {
        let error = Layer(
            "error sending request for url (https://www.example.com/x)",
            Some(Box::new(Layer(
                "client error (SendRequest)",
                Some(Box::new(Layer(
                    "connection closed before message completed",
                    Some(Box::new(Layer(
                        "connection closed before message completed",
                        None,
                    ))),
                ))),
            ))),
        );
        assert_eq!(
            error_chain(&error),
            "error sending request for url (https://www.example.com/x): \
             client error (SendRequest): connection closed before message completed"
        );
        assert_eq!(error_chain(&Layer("timed out", None)), "timed out");
    }

    fn api(base: &str, trust_local_backend: bool) -> Api {
        Api::new(ApiConfig {
            base: base.to_string(),
            telemetry_base: None,
            header_audience: Some("app".to_string()),
            token_audience: "app".to_string(),
            accept_language: None,
            client_version: "0.8.7".to_string(),
            client_platform: default_client_platform(),
            client_kind: "test".to_string(),
            trust_local_backend,
        })
    }

    #[test]
    fn client_presets_differ_only_in_audience_and_kind() {
        let desktop = ApiConfig::desktop("https://api.example.com", Some("zh-CN".into()), true);
        assert_eq!(desktop.header_audience.as_deref(), Some("ppvpn"));
        assert_eq!(desktop.token_audience, "ppvpn");
        assert_eq!(desktop.accept_language.as_deref(), Some("zh-CN"));
        assert_eq!(desktop.client_kind, "flutter");
        assert!(desktop.trust_local_backend);
        let cli = ApiConfig::cli("https://api.example.com", None, false);
        assert_eq!(cli.header_audience, None);
        assert_eq!(cli.token_audience, "cli");
        assert_eq!(cli.client_kind, "cli");
        assert_eq!(cli.base, "https://api.example.com");
        assert!(!cli.trust_local_backend);
    }

    #[test]
    fn requests_carry_the_configured_language_and_client_identity_headers() {
        let cfg = ApiConfig::desktop("https://api.example.com", Some("zh-CN".into()), false)
            .with_client_identity("0.8.7-flutter", "macos/aarch64", "flutter");
        let headers = default_client_headers(&cfg);
        assert_eq!(headers[reqwest::header::ACCEPT_LANGUAGE], "zh-CN");
        assert_eq!(
            headers[reqwest::header::USER_AGENT],
            "ppvpn-client/0.8.7 (macos/aarch64; flutter)"
        );
        assert_eq!(headers["x-client-version"], "0.8.7");
        assert_eq!(headers["x-client-platform"], "macos/aarch64");

        // Invalid language header value omits Accept-Language without breaking identity headers.
        let bad_lang = ApiConfig::cli("https://api.example.com", Some("zh\nCN".into()), false)
            .with_client_identity("0.8.7", "linux/x86_64", "cli");
        let headers2 = default_client_headers(&bad_lang);
        assert!(headers2.get(reqwest::header::ACCEPT_LANGUAGE).is_none());
        assert_eq!(
            headers2[reqwest::header::USER_AGENT],
            "ppvpn-client/0.8.7 (linux/x86_64; cli)"
        );
        assert_eq!(headers2["x-client-version"], "0.8.7");
        assert_eq!(headers2["x-client-platform"], "linux/x86_64");
    }

    #[test]
    fn telemetry_base_activates_only_on_matching_production_api_origin() {
        assert_eq!(
            resolve_default_telemetry_base(
                "https://www.peakpass.dev",
                Some("https://www.peakpass.dev")
            )
            .as_deref(),
            Some(PRODUCTION_TELEMETRY_BASE)
        );
        assert_eq!(
            resolve_default_telemetry_base(
                "https://WWW.PEAKPASS.DEV:443/",
                Some("https://www.peakpass.dev")
            )
            .as_deref(),
            Some(PRODUCTION_TELEMETRY_BASE)
        );
        // Custom override, dev backend, missing compiled default, or loopback mock keep None.
        assert_eq!(
            resolve_default_telemetry_base(
                "https://custom.example.test",
                Some("https://www.peakpass.dev")
            ),
            None
        );
        assert_eq!(
            resolve_default_telemetry_base("https://www.peakpass.dev", None),
            None
        );
        assert_eq!(
            resolve_default_telemetry_base(
                "http://127.0.0.1:18080",
                Some("http://127.0.0.1:18080")
            ),
            None
        );
        assert_eq!(
            resolve_default_telemetry_base(
                "https://dev.example.test",
                Some("https://dev.example.test")
            ),
            None
        );
    }

    #[test]
    fn team_status_marks_disabled_teams_inactive() {
        let entries: Vec<TeamEntry> = serde_json::from_str(
            r#"[{"id":"a","name":"A","status":"active"},{"id":"b","name":"B","status":"disabled"},{"id":"c","name":"C"},{"id":"d","name":"D","status":"deleted"}]"#,
        )
        .unwrap();
        let active: Vec<bool> = entries.iter().map(TeamEntry::is_active).collect();
        assert_eq!(active, [true, false, true, false]);
    }

    #[test]
    fn user_email_is_optional() {
        let user: UserResponse =
            serde_json::from_str(r#"{"id":"u1","name":"N","avatar":"","email":"a@example.com"}"#)
                .unwrap();
        let info = user.into_user_info();
        assert_eq!(info.email.as_deref(), Some("a@example.com"));
        assert_eq!(info.avatar_url, None);
        let user: UserResponse = serde_json::from_str(r#"{"id":"u1","name":"N"}"#).unwrap();
        assert_eq!(user.into_user_info().email, None);
    }

    #[test]
    fn expired_at_survives_the_detail_round_trip() {
        let detail =
            format!("GET /x -> HTTP 400 SUBSCRIPTION_EXPIRED {EXPIRED_AT_TAG}2026-09-01T00:00:00Z");
        assert_eq!(
            expired_at_from_detail(&detail).as_deref(),
            Some("2026-09-01T00:00:00Z")
        );
        assert_eq!(
            expired_at_from_detail("HTTP 400 SUBSCRIPTION_EXPIRED"),
            None
        );
        let problem: ApiProblem = serde_json::from_str(
            r#"{"code":"SUBSCRIPTION_EXPIRED","expires_at":"2026-09-01T00:00:00Z"}"#,
        )
        .unwrap();
        assert_eq!(problem.expired_at.as_deref(), Some("2026-09-01T00:00:00Z"));
        assert!(!is_timestamp("x y"));
    }

    #[test]
    fn problem_fields_are_read_at_the_root() {
        // The backend's problem+json: root-level fields, no `data` wrapper.
        let problem: ApiProblem = serde_json::from_str(
            r#"{"type":"about:blank","title":"Not Found","status":404,"detail":"no subscription","code":"SUBSCRIPTION_REQUIRED"}"#,
        )
        .unwrap();
        assert_eq!(problem.code.as_deref(), Some(PROBLEM_SUBSCRIPTION_REQUIRED));
        assert_eq!(problem.expired_at, None);
        assert_eq!(problem.detail.as_deref(), Some("no subscription"));
    }

    #[test]
    fn a_problem_detail_is_kept_as_one_short_line() {
        assert_eq!(
            display_detail("  no active\n subscription\t ").as_deref(),
            Some("no active subscription")
        );
        assert_eq!(display_detail("\u{1b}[31m").as_deref(), Some("[31m"));
        assert_eq!(display_detail(" \r\n "), None);
        let long = "x".repeat(MAX_PROBLEM_DETAIL_LEN + 50);
        assert_eq!(
            display_detail(&long).map(|d| d.chars().count()),
            Some(MAX_PROBLEM_DETAIL_LEN)
        );
    }

    #[test]
    fn credential_errors_are_classified() {
        let status = |status: u16, problem: Option<&str>| ApiError::Status {
            expired_at: None,
            detail: None,
            retry_after: None,
            request: "GET /api/v1/users/me".to_string(),
            status: StatusCode::from_u16(status).unwrap(),
            code: problem.map(str::to_string),
        };
        assert!(status(401, None).is_terminal_credential());
        assert!(status(403, None).is_terminal_credential());
        assert!(!status(403, Some(PROBLEM_TEAM_DISABLED)).is_terminal_credential());
        assert!(status(403, Some(PROBLEM_TEAM_DISABLED)).is_team_disabled());
        assert!(!status(500, None).is_terminal_credential());
        assert!(status(503, None).is_transient());
        assert!(status(429, None).is_rate_limited());
    }

    #[test]
    fn subscription_problems_are_classified() {
        let problem = |status: u16, code: Option<&str>| {
            subscription_problem(StatusCode::from_u16(status).unwrap(), code)
        };
        use SubscriptionProblem::*;
        assert_eq!(
            problem(403, Some(PROBLEM_TEAM_DISABLED)),
            Some(TeamDisabled)
        );
        assert_eq!(
            problem(404, Some(PROBLEM_TEAM_DISSOLVED)),
            Some(TeamDisabled)
        );
        // The team codes count only with their own status.
        assert_eq!(problem(400, Some(PROBLEM_TEAM_DISABLED)), None);
        assert_eq!(problem(403, Some(PROBLEM_TEAM_DISSOLVED)), None);
        assert_eq!(problem(400, Some("SUBSCRIPTION_EXPIRED")), Some(Expired));
        for code in [
            "SUBSCRIPTION_NOT_FOUND",
            "SUBSCRIPTION_NOT_ACTIVE",
            "POINTS_NO_ACTIVE_SUBSCRIPTION",
        ] {
            assert_eq!(problem(409, Some(code)), Some(NoSubscription), "{code}");
        }
        assert_eq!(problem(402, None), Some(NoSubscription));
        // The proxy-profile 404 codes; older backends send `NOT_FOUND` or
        // no code for both, which stays unclassified.
        assert_eq!(
            problem(404, Some(PROBLEM_SUBSCRIPTION_REQUIRED)),
            Some(NoSubscription)
        );
        assert_eq!(
            problem(404, Some(PROBLEM_PROXY_NODES_NOT_READY)),
            Some(NodesNotReady)
        );
        assert_eq!(problem(404, Some("NOT_FOUND")), None);
        assert_eq!(problem(404, None), None);
        assert_eq!(problem(404, Some("SOMETHING_NEW")), None);
        assert_eq!(problem(401, None), None);
        assert_eq!(ApiError::Decode("x").subscription_problem(), None);
    }

    #[test]
    fn only_loopback_hosts_are_local() {
        for base in [
            "http://127.0.0.1:8080",
            "http://localhost",
            "http://[::1]:9",
        ] {
            assert!(is_loopback_base(base), "{base}");
        }
        for base in [
            "http://192.0.2.10",
            "https://api.example.com",
            "http://127.0.0.1.nip.io",
            "http://localhost.example.com",
            "not a url",
        ] {
            assert!(!is_loopback_base(base), "{base}");
        }
        // The switch never relaxes a remote backend.
        assert!(!api("http://api.example.com", true).trusts_local_backend());
        assert!(api("http://127.0.0.1:9", true).trusts_local_backend());
    }

    #[test]
    fn endpoint_keeps_base_prefix_and_requires_https() {
        let prefixed = api("https://api.example.com/prefix/", false);
        assert_eq!(
            prefixed.endpoint(PATH_USERS_ME).unwrap().as_str(),
            "https://api.example.com/prefix/api/v1/users/me"
        );
        assert!(api("http://api.example.com", false)
            .endpoint(PATH_USERS_ME)
            .is_err());
        assert!(api("http://api.example.com", true)
            .endpoint(PATH_USERS_ME)
            .is_err());
        // Under the switch plain http works for a loopback base in release
        // builds too; debug builds allow it anyway.
        assert!(api("http://127.0.0.1:8080", true)
            .endpoint(PATH_USERS_ME)
            .is_ok());
    }

    #[test]
    fn rule_set_relative_urls_resolve_onto_https_api_base() {
        let sha = "b2dd6474ef2e88c1e1d7c143fdae5eab913149e34acd47c53061b5fa64e45da6";
        let rel = format!("/api/v1/proxy-profile/rule-sets/ads/{sha}.srs");
        assert_eq!(
            resolve_rule_set_url("https://mirror.example.com", &rel).unwrap(),
            format!("https://mirror.example.com{rel}")
        );
        assert_eq!(
            resolve_rule_set_url("https://203.0.113.9:8443/base/", &rel).unwrap(),
            format!("https://203.0.113.9:8443/base{rel}")
        );
        assert_eq!(
            resolve_rule_set_url(
                "https://WWW.EXAMPLE.COM:443",
                "https://www.example.com/api/v1/proxy-profile/rule-sets/ads/x.srs"
            )
            .unwrap(),
            "https://www.example.com/api/v1/proxy-profile/rule-sets/ads/x.srs"
        );

        for bad in [
            "//evil.example/ads.srs",
            r"/\evil.example/ads.srs",
            "/api/v1/../admin",
            "/./api/v1/ads.srs",
            "/api/v1/%2e%2e/admin",
            "/api/v1/%2F../admin",
            "/api/v1/%5c../admin",
            "/api/v1/ads.srs#frag",
            "http://mirror.example.com/ads.srs",
            "https://evil.example.com/ads.srs",
            "https://mirror.example.com/api/../ads.srs",
        ] {
            assert!(
                resolve_rule_set_url("https://mirror.example.com", bad).is_err(),
                "{bad}"
            );
        }
        assert!(resolve_rule_set_url("http://127.0.0.1:8080", &rel).is_err());
        assert!(resolve_rule_set_url("https://u:p@mirror.example.com", &rel).is_err());
    }

    #[test]
    fn profile_rule_set_rewriting_preserves_existing_bytes_and_leaves_bad_paths_for_core() {
        let absolute = include_bytes!("../tests/fixtures/proxy-profile.json");
        assert_eq!(
            resolve_profile_rule_set_urls(absolute, "https://example.com"),
            absolute,
            "profiles without relative rule-set URLs stay byte-for-byte identical"
        );

        let raw = br#"{"schema_version":1,"revision":"r1","routing":{"rule_sets":[
            {"id":"ads","url":"/api/v1/proxy-profile/rule-sets/ads/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef.srs","sha256":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"},
            {"id":"bad","url":"//evil.example/x.srs","sha256":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"}
        ]}}"#;
        let rewritten =
            resolve_profile_rule_set_urls(raw, "https://mirror.example.net:8443/prefix");
        let doc: Value = serde_json::from_slice(&rewritten).unwrap();
        assert_eq!(
            doc["routing"]["rule_sets"][0]["url"],
            "https://mirror.example.net:8443/prefix/api/v1/proxy-profile/rule-sets/ads/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef.srs"
        );
        assert_eq!(
            doc["routing"]["rule_sets"][1]["url"],
            "//evil.example/x.srs"
        );
    }

    #[tokio::test]
    async fn apple_push_and_delivery_reject_malformed_identifiers_before_network() {
        let client = api("https://api.example.com", false);
        assert!(matches!(
            client
                .message_by_delivery("tok", "push:1/../../users/me")
                .await,
            Err(ApiError::Config(_))
        ));
        assert!(matches!(
            client.message_by_delivery("tok", "push:0").await,
            Err(ApiError::Config(_))
        ));
        assert!(matches!(
            client
                .unbind_apple_installation("tok", "../bad", "not-uuid", "secret")
                .await,
            Err(ApiError::Config(_))
        ));
    }

    async fn serve_once(
        status_line: &'static str,
        extra_headers: &'static str,
        body: &'static str,
    ) -> (String, tokio::task::JoinHandle<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut content_length = 0usize;
            let mut header_end = None;
            loop {
                let n = stream.read(&mut chunk).await.unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                if header_end.is_none() {
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&buf[..pos]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.eq_ignore_ascii_case("content-length") {
                                    content_length = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                    }
                }
                if let Some(end) = header_end {
                    if buf.len() >= end + content_length {
                        break;
                    }
                }
            }
            let response = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{extra_headers}\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            let _ = stream.shutdown().await;
            String::from_utf8_lossy(&buf).into_owned()
        });
        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn route_dispatch_fetches_plan_and_sends_optional_query_params() {
        let body = r#"{
            "schema_version": 1,
            "generated_at": "2026-12-17T12:00:00Z",
            "carrier": "cu",
            "period": "day",
            "ttl_seconds": 300,
            "policy": {
                "min_dwell_seconds": 60,
                "recovery_hysteresis_seconds": 120,
                "handshake_timeout_ms": 2000,
                "stall_window_seconds": 10,
                "stall_min_bps": 32768
            },
            "instances": [{
                "instance_id": "inst-1",
                "node_id": "node-1",
                "entry_key": "sg-1",
                "ttl_seconds": 180,
                "primary": {
                    "endpoint_key": "ep-1",
                    "tier_rank": 1,
                    "entry_latency_threshold_ms": 100,
                    "health_state": "healthy"
                },
                "backups": [{
                    "endpoint_key": "ep-2",
                    "tier_rank": 2,
                    "entry_latency_threshold_ms": 150,
                    "health_state": "degraded"
                }]
            }]
        }"#;
        let (base, server) = serve_once("200 OK", "", body).await;
        let client = api(&base, true);
        let resp = client
            .route_dispatch(
                "tok-1",
                "team-42",
                Some("inst-1"),
                Some(crate::route_dispatch::NetworkType::Wifi),
            )
            .await
            .unwrap();
        let req = server.await.unwrap();
        assert!(req.starts_with(
            "GET /api/v1/teams/team-42/route-dispatch?instance_id=inst-1&network_type=wifi&protocols=anytls,vless,shadowsocks,sail HTTP/1.1"
        ));
        assert!(
            req.contains("authorization: Bearer tok-1")
                || req.contains("Authorization: Bearer tok-1")
        );
        assert_eq!(resp.schema_version, 1);
        assert_eq!(resp.instances[0].primary.endpoint_key, "ep-1");
        assert_eq!(
            resp.instances[0].backups[0].health_state,
            crate::route_dispatch::RouteHealthState::Degraded
        );

        // Minimized calls (`None` or `Unknown`) omit `network_type` from the wire URL (#1087).
        let (base_min, server_min) = serve_once("200 OK", "", body).await;
        let client_min = api(&base_min, true);
        let _ = client_min
            .route_dispatch(
                "tok-1",
                "team-42",
                None,
                Some(crate::route_dispatch::NetworkType::Unknown),
            )
            .await
            .unwrap();
        let req_min = server_min.await.unwrap();
        assert!(
            req_min.starts_with(
                "GET /api/v1/teams/team-42/route-dispatch?protocols=anytls,vless,shadowsocks,sail HTTP/1.1"
            ),
            "expected omitted network_type query param, got: {req_min}"
        );
    }

    #[tokio::test]
    async fn route_reports_accepts_202_truncates_to_16_and_handles_empty() {
        let client = api("http://127.0.0.1:1", true);
        let empty = client
            .route_reports("tok", "team-1", None, &[])
            .await
            .unwrap();
        assert_eq!(empty.accepted, 0);
        assert_eq!(empty.dropped, 0);

        let (base, server) = serve_once("202 Accepted", "", r#"{"accepted":16,"dropped":0}"#).await;
        let client = api(&base, true);
        let samples: Vec<crate::route_dispatch::RouteReportSample> = (0..20)
            .map(|i| crate::route_dispatch::RouteReportSample {
                endpoint_key: format!("ep-{i}"),
                sampled_at: "2026-12-17T12:00:00Z".into(),
                window_seconds: 60,
                network_type: crate::route_dispatch::NetworkType::Cellular,
                attempts: 5,
                successes: 5,
                handshake_timeouts: 0,
                rtt_p50_ms: 50,
                rtt_p90_ms: 90,
                loss_ppm: 0,
                download_bps_p50: 5_000_000,
                stall_events: 0,
            })
            .collect();
        let resp = client
            .route_reports("tok-2", "team-42", Some("rtok-abc"), &samples)
            .await
            .unwrap();
        let req = server.await.unwrap();
        assert!(req.starts_with("POST /api/v1/teams/team-42/route-reports HTTP/1.1"));
        let (_, json_body) = req.split_once("\r\n\r\n").unwrap();
        let sent: crate::route_dispatch::RouteReportsRequest =
            serde_json::from_str(json_body).unwrap();
        assert_eq!(sent.report_token.as_deref(), Some("rtok-abc"));
        assert_eq!(
            sent.samples.len(),
            crate::route_dispatch::MAX_ROUTE_REPORT_SAMPLES
        );
        assert_eq!(resp.accepted, 16);
        assert_eq!(resp.dropped, 0);
    }

    #[tokio::test]
    async fn route_dispatch_maps_429_retry_after_and_subscription_errors() {
        let (base, server) = serve_once(
            "429 Too Many Requests",
            "Retry-After: 45\r\n",
            r#"{"code":"RATE_LIMITED","detail":"slow down"}"#,
        )
        .await;
        let err = api(&base, true)
            .route_dispatch("tok", "team-1", None, None)
            .await
            .unwrap_err();
        let _ = server.await.unwrap();
        assert!(err.is_rate_limited());
        assert!(err.is_transient());
        assert_eq!(err.retry_after(), Some(Duration::from_secs(45)));

        for (status_line, body, expected) in [
            (
                "404 Not Found",
                r#"{"code":"SUBSCRIPTION_REQUIRED"}"#,
                SubscriptionProblem::NoSubscription,
            ),
            (
                "400 Bad Request",
                r#"{"code":"SUBSCRIPTION_EXPIRED","expired_at":"2026-12-01T00:00:00Z"}"#,
                SubscriptionProblem::Expired,
            ),
            (
                "404 Not Found",
                r#"{"code":"PROXY_NODES_NOT_READY"}"#,
                SubscriptionProblem::NodesNotReady,
            ),
        ] {
            let (base, server) = serve_once(status_line, "", body).await;
            let err = api(&base, true)
                .route_dispatch("tok", "team-1", None, None)
                .await
                .unwrap_err();
            let _ = server.await.unwrap();
            assert_eq!(err.subscription_problem(), Some(expected), "{body}");
        }
    }

    #[tokio::test]
    async fn route_dispatch_and_reports_reject_malformed_team_id_before_network() {
        let client = api("https://api.example.com", false);
        assert!(matches!(
            client.route_dispatch("tok", "../other", None, None).await,
            Err(ApiError::Config(_))
        ));
        assert!(matches!(
            client.route_reports("tok", "team/1", None, &[]).await,
            Err(ApiError::Config(_))
        ));
    }

    #[tokio::test]
    async fn route_reports_routes_to_dedicated_telemetry_origin_while_control_plane_keeps_api_base()
    {
        let (control_base, control_server) = serve_once(
            "200 OK",
            "",
            r#"{"schema_version":1,"generated_at":"2026-12-27T00:00:00Z","carrier":"AS0","period":"2026-12","ttl_seconds":300,"policy":{"min_dwell_seconds":90,"recovery_hysteresis_seconds":180,"handshake_timeout_ms":2500,"stall_window_seconds":15,"stall_min_bps":65536},"instances":[]}"#,
        )
        .await;
        let (telemetry_base, telemetry_server) =
            serve_once("202 Accepted", "", r#"{"accepted":1,"dropped":0}"#).await;

        let client = Api::new(
            ApiConfig::desktop(&control_base, Some("en-US".into()), true)
                .with_telemetry_base(Some(telemetry_base.clone()))
                .with_client_identity("0.8.7-flutter", "macos/aarch64", "flutter"),
        );

        let _ = client
            .route_dispatch("tok-ctrl", "team-7", None, None)
            .await
            .unwrap();
        let ctrl_req = control_server.await.unwrap();
        let ctrl_lower = ctrl_req.to_ascii_lowercase();
        assert!(ctrl_req.starts_with("GET /api/v1/teams/team-7/route-dispatch?"));
        assert!(ctrl_lower.contains("user-agent: ppvpn-client/0.8.7 (macos/aarch64; flutter)\r\n"));
        assert!(ctrl_lower.contains("x-client-version: 0.8.7\r\n"));
        assert!(ctrl_lower.contains("x-client-platform: macos/aarch64\r\n"));

        let sample = crate::route_dispatch::RouteReportSample {
            endpoint_key: "ep-a".into(),
            sampled_at: "2026-12-27T00:00:00Z".into(),
            window_seconds: 300,
            network_type: crate::route_dispatch::NetworkType::Wifi,
            attempts: 2,
            successes: 2,
            handshake_timeouts: 0,
            rtt_p50_ms: 40,
            rtt_p90_ms: 60,
            loss_ppm: 0,
            download_bps_p50: 0,
            stall_events: 0,
        };
        let rep = client
            .route_reports("tok-tele", "team-7", Some("rtok-xyz"), &[sample])
            .await
            .unwrap();
        assert_eq!(rep.accepted, 1);
        let tele_req = telemetry_server.await.unwrap();
        let tele_lower = tele_req.to_ascii_lowercase();
        assert!(tele_req.starts_with("POST /api/v1/teams/team-7/route-reports HTTP/1.1"));
        assert!(tele_lower.contains("user-agent: ppvpn-client/0.8.7 (macos/aarch64; flutter)\r\n"));
        assert!(tele_lower.contains("x-client-version: 0.8.7\r\n"));
        assert!(tele_lower.contains("x-client-platform: macos/aarch64\r\n"));
        let (_, tele_body) = tele_req.split_once("\r\n\r\n").unwrap();
        let parsed_body: crate::route_dispatch::RouteReportsRequest =
            serde_json::from_str(tele_body).unwrap();
        assert_eq!(parsed_body.report_token.as_deref(), Some("rtok-xyz"));
    }
}
