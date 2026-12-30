//! Offline Ed25519-signed emergency connection bootstrap code (`ppvpn://bootstrap`, #1098).
//!
//! Cold-start devices without a `saved-profile.json` can import an official
//! out-of-band `ppvpn://bootstrap?v=1&p=<payload_b64url>&s=<sig_b64url>` code
//! to switch to a verified HTTPS control-plane (and optional write-only
//! telemetry) origin without allowing unsigned custom API URLs or weakening
//! WebPKI TLS certificate verification.
//!
//! Security invariants:
//! - Fail-closed when no official Ed25519 public key is configured: zero test
//!   or placeholder public keys exist in production defaults.
//! - Ed25519 signature verification runs over the exact raw decoded bytes of `p`
//!   *before* `serde_json::from_slice` ever parses the JSON payload.
//! - Monotonic `revision`: importing a new code requires `revision > current`
//!   and `revision >= min_revision`; reloading `bootstrap-override.json` on
//!   startup re-verifies the signature, expiry, and `revision >= min_revision`,
//!   automatically discarding superseded or expired overrides.
//! - Origins must be strict `https://<public_host>[:port]` without credentials,
//!   path, query, fragment, loopback, private, link-local, or reserved IPs.

use std::fmt;
use std::path::Path;
use std::time::SystemTime;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use ring::rand::{SecureRandom as _, SystemRandom};
use ring::signature::{Ed25519KeyPair, KeyPair as _, UnparsedPublicKey, ED25519};
use serde::{Deserialize, Serialize};
pub use zeroize::Zeroizing;

#[path = "bootstrap_code_validate.rs"]
mod validate;

pub use validate::{
    decode_ed25519_key_32, encode_base64url_32, encode_hex_32, format_rfc3339_utc,
    parse_rfc3339_unix, system_time_unix, validate_bootstrap_origin,
};

/// Persistent override file written under `data_dir` / `state_dir` (`0600` on Unix).
pub const BOOTSTRAP_OVERRIDE_FILE: &str = "bootstrap-override.json";
/// Fixed URI prefix for v1 connection bootstrap codes.
pub const BOOTSTRAP_URI_PREFIX: &str = "ppvpn://bootstrap";
/// Protocol version supported by this client.
pub const BOOTSTRAP_PROTOCOL_VERSION: u32 = 1;
/// Client clock fast-skew tolerance (`5 minutes`) when checking `expires_at`.
pub const CLOCK_SKEW_TOLERANCE_SECS: i64 = 5 * 60;
/// Maximum allowed future skew (`24 hours`) on `issued_at`.
pub const MAX_FUTURE_ISSUED_SKEW_SECS: i64 = 24 * 60 * 60;

const PERSISTED_FILE_VERSION: u32 = 1;
const MAX_RAW_INPUT_BYTES: usize = 16 * 1024;
const MAX_PAYLOAD_BYTES: usize = 4 * 1024;
pub(super) const MAX_ORIGIN_LEN: usize = 255;
const MAX_ECH_CONFIG_LIST_BYTES: usize = 1024;
pub(super) const ED25519_KEY_LEN: usize = 32;
const ED25519_SIG_LEN: usize = 64;

const RAW_PUBKEY_PRIMARY: Option<&str> = option_env!("PPVPN_BOOTSTRAP_PUBKEY_PRIMARY");
const RAW_PUBKEY_NEXT: Option<&str> = option_env!("PPVPN_BOOTSTRAP_PUBKEY_NEXT");
const RAW_MIN_REVISION: Option<&str> = option_env!("PPVPN_BOOTSTRAP_MIN_REVISION");

const fn trim_ascii(mut bytes: &[u8]) -> &[u8] {
    while let [first, rest @ ..] = bytes {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    while let [rest @ .., last] = bytes {
        if last.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

const fn parse_compiled_min_revision(raw: Option<&str>) -> u64 {
    let Some(raw) = raw else {
        return 0;
    };
    let bytes = trim_ascii(raw.as_bytes());
    if bytes.is_empty() {
        return 0;
    }
    let mut acc: u64 = 0;
    let mut idx = 0;
    while idx < bytes.len() {
        let b = bytes[idx];
        if !b.is_ascii_digit() {
            panic!("PPVPN_BOOTSTRAP_MIN_REVISION must be an unsigned decimal integer");
        }
        let digit = (b - b'0') as u64;
        let Some(next) = acc.checked_mul(10) else {
            panic!("PPVPN_BOOTSTRAP_MIN_REVISION overflows u64");
        };
        let Some(next) = next.checked_add(digit) else {
            panic!("PPVPN_BOOTSTRAP_MIN_REVISION overflows u64");
        };
        acc = next;
        idx += 1;
    }
    acc
}

const fn assert_compiled_pubkey_shape(raw: Option<&str>) {
    let Some(raw) = raw else {
        return;
    };
    let bytes = trim_ascii(raw.as_bytes());
    if bytes.is_empty() {
        return;
    }
    if bytes.len() == 64 {
        let mut i = 0;
        while i < 64 {
            if !bytes[i].is_ascii_hexdigit() {
                panic!("compiled bootstrap public key (64 chars) must be valid hex");
            }
            i += 1;
        }
        return;
    }
    if bytes.len() == 43 {
        let mut i = 0;
        while i < 43 {
            let b = bytes[i];
            let ok = b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
            if !ok {
                panic!(
                    "compiled bootstrap public key (43 chars) must be base64url without padding"
                );
            }
            i += 1;
        }
        return;
    }
    panic!(
        "compiled bootstrap public key must be empty, 64 hex chars, or 43 base64url-nopad chars"
    );
}

const _: () = {
    assert_compiled_pubkey_shape(RAW_PUBKEY_PRIMARY);
    assert_compiled_pubkey_shape(RAW_PUBKEY_NEXT);
};

/// Minimum bootstrap revision compiled into this binary (`0` when unset).
pub const COMPILED_MIN_BOOTSTRAP_REVISION: u64 = parse_compiled_min_revision(RAW_MIN_REVISION);

/// Structured failure of bootstrap code parsing, verification, or persistence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BootstrapError {
    /// No Ed25519 verification public key is configured (fail-closed).
    KeyNotConfigured,
    /// Input does not contain a well-formed `ppvpn://bootstrap?...` URI.
    MalformedUri(&'static str),
    /// Unsupported protocol version (`v != 1`).
    UnsupportedVersion(u32),
    /// Ed25519 signature check failed against all configured public keys.
    InvalidSignature,
    /// Verified payload bytes could not be decoded as a valid schema-1 JSON object.
    InvalidPayload(&'static str),
    /// `issued_at` or `expires_at` is malformed, inverted, or far in the future.
    InvalidTimestamps(&'static str),
    /// `expires_at` has passed beyond [`CLOCK_SKEW_TOLERANCE_SECS`].
    Expired,
    /// `revision` is not strictly greater than the currently persisted revision.
    RevisionReplayOrRollback {
        revision: u64,
        current_revision: u64,
    },
    /// `revision` is older than the binary's `min_revision` baseline (or zero).
    RevisionBelowMinimum { revision: u64, min_revision: u64 },
    /// `api_base` or `telemetry_base` failed strict public HTTPS origin checks.
    InvalidOrigin(&'static str),
    /// Reading or writing `bootstrap-override.json` or a signing key failed.
    Storage(String),
}

impl fmt::Display for BootstrapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::KeyNotConfigured => {
                f.write_str("bootstrap verification public key is not configured in this build")
            }
            Self::MalformedUri(why) => write!(f, "malformed bootstrap code URI: {why}"),
            Self::UnsupportedVersion(v) => {
                write!(f, "unsupported bootstrap code protocol version: {v}")
            }
            Self::InvalidSignature => f.write_str("bootstrap code Ed25519 signature is invalid"),
            Self::InvalidPayload(why) => write!(f, "invalid bootstrap payload: {why}"),
            Self::InvalidTimestamps(why) => write!(f, "invalid bootstrap timestamps: {why}"),
            Self::Expired => f.write_str("bootstrap code has expired"),
            Self::RevisionReplayOrRollback {
                revision,
                current_revision,
            } => write!(
                f,
                "bootstrap revision {revision} must be greater than active revision {current_revision}"
            ),
            Self::RevisionBelowMinimum {
                revision,
                min_revision,
            } => write!(
                f,
                "bootstrap revision {revision} is below minimum required revision {min_revision}"
            ),
            Self::InvalidOrigin(why) => write!(f, "invalid bootstrap origin: {why}"),
            Self::Storage(detail) => write!(f, "bootstrap storage failed: {detail}"),
        }
    }
}

impl std::error::Error for BootstrapError {}

/// Trust anchor configuration (dual Ed25519 public key slots + minimum revision).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootstrapTrustConfig {
    pub trusted_keys: Vec<[u8; ED25519_KEY_LEN]>,
    pub min_revision: u64,
}

impl BootstrapTrustConfig {
    /// Loads the compiled-in `PRIMARY` and `NEXT` public keys and `MIN_REVISION`.
    /// Contains zero placeholder keys: when neither key was injected at compile
    /// time, `trusted_keys` is empty and verification fails closed.
    pub fn compiled() -> Self {
        Self::from_optional_env(
            RAW_PUBKEY_PRIMARY,
            RAW_PUBKEY_NEXT,
            COMPILED_MIN_BOOTSTRAP_REVISION,
        )
    }

    pub fn from_optional_env(primary: Option<&str>, next: Option<&str>, min_revision: u64) -> Self {
        let mut trusted_keys = Vec::new();
        for slot in [primary, next].into_iter().flatten() {
            let trimmed = slot.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(key) = decode_ed25519_key_32(trimmed) {
                if !trusted_keys.contains(&key) {
                    trusted_keys.push(key);
                }
            }
        }
        Self {
            trusted_keys,
            min_revision,
        }
    }

    pub fn with_keys(keys: Vec<[u8; ED25519_KEY_LEN]>, min_revision: u64) -> Self {
        Self {
            trusted_keys: keys,
            min_revision,
        }
    }

    pub fn is_configured(&self) -> bool {
        !self.trusted_keys.is_empty()
    }
}

/// Signed JSON payload carried inside `p` of `ppvpn://bootstrap`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootstrapPayload {
    pub v: u32,
    pub revision: u64,
    pub issued_at: String,
    pub expires_at: String,
    pub api_base: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry_base: Option<String>,
    /// Optional base64url-nopad `ECHConfigList` hint used when DoH `HTTPS` RR
    /// lacks an `ech` SvcParam; standard WebPKI certificate checks still apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ech_config_list: Option<String>,
}

/// Result of offline Ed25519 signature + payload + origin verification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedBootstrapCode {
    /// Canonical `ppvpn://bootstrap?v=1&p=<raw_p>&s=<raw_s>` preserving exact signed bytes.
    pub canonical_uri: String,
    /// Normalized payload (`api_base` and `telemetry_base` canonicalized to origins).
    pub payload: BootstrapPayload,
    /// Decoded optional `ECHConfigList` bytes, if `payload.ech_config_list` was present.
    pub ech_config_list_bytes: Option<Vec<u8>>,
    pub issued_at_unix: i64,
    pub expires_at_unix: i64,
}

/// Disk representation of `<dir>/bootstrap-override.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedBootstrapOverride {
    pub version: u32,
    pub code: String,
    pub revision: u64,
}

/// Summary of the current bootstrap override state for hosts, CLI, and UI.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootstrapStatus {
    pub key_configured: bool,
    pub min_revision: u64,
    pub active: bool,
    pub revision: Option<u64>,
    pub api_base: String,
    pub default_api_base: String,
    pub telemetry_base: Option<String>,
    pub issued_at: Option<String>,
    pub expires_at: Option<String>,
}

/// Generates a fresh 32-byte Ed25519 signing seed (zeroized on drop) and its
/// 32-byte public key. Used only by explicit CLI operator/test tooling.
pub fn generate_signing_keypair(
) -> Result<(Zeroizing<[u8; ED25519_KEY_LEN]>, [u8; ED25519_KEY_LEN]), BootstrapError> {
    let rng = SystemRandom::new();
    let mut seed = Zeroizing::new([0u8; ED25519_KEY_LEN]);
    rng.fill(&mut *seed)
        .map_err(|_| BootstrapError::Storage("system CSPRNG unavailable".into()))?;
    let pubkey = public_key_from_seed(&seed)?;
    Ok((seed, pubkey))
}

/// Derives the 32-byte Ed25519 public key from a 32-byte private seed.
pub fn public_key_from_seed(
    seed: &[u8; ED25519_KEY_LEN],
) -> Result<[u8; ED25519_KEY_LEN], BootstrapError> {
    let pair = Ed25519KeyPair::from_seed_unchecked(seed)
        .map_err(|_| BootstrapError::InvalidPayload("invalid Ed25519 seed"))?;
    pair.public_key()
        .as_ref()
        .try_into()
        .map_err(|_| BootstrapError::InvalidPayload("unexpected Ed25519 public key length"))
}

/// Validates `payload`, signs its serialized JSON bytes with `seed`, and
/// encodes a `ppvpn://bootstrap?v=1&p=<b64url>&s=<b64url>` URI.
pub fn sign_bootstrap_payload(
    seed: &[u8; ED25519_KEY_LEN],
    payload: &BootstrapPayload,
) -> Result<String, BootstrapError> {
    let validated = validate_payload_fields(payload)?;
    if validated.expires_unix <= validated.issued_unix {
        return Err(BootstrapError::InvalidTimestamps(
            "expires_at must be strictly after issued_at",
        ));
    }
    let payload_bytes = serde_json::to_vec(&validated.payload)
        .map_err(|_| BootstrapError::InvalidPayload("failed to serialize payload"))?;
    if payload_bytes.len() > MAX_PAYLOAD_BYTES {
        return Err(BootstrapError::InvalidPayload("payload exceeds size limit"));
    }
    let pair = Ed25519KeyPair::from_seed_unchecked(seed)
        .map_err(|_| BootstrapError::InvalidPayload("invalid Ed25519 seed"))?;
    let sig = pair.sign(&payload_bytes);
    Ok(format!(
        "{BOOTSTRAP_URI_PREFIX}?v={BOOTSTRAP_PROTOCOL_VERSION}&p={}&s={}",
        URL_SAFE_NO_PAD.encode(&payload_bytes),
        URL_SAFE_NO_PAD.encode(sig.as_ref()),
    ))
}

/// Extracts a single `ppvpn://bootstrap?...` URI from raw text that may include
/// surrounding whitespace, line wraps, or support instructions.
pub fn extract_bootstrap_uri(raw: &str) -> Result<String, BootstrapError> {
    if raw.len() > MAX_RAW_INPUT_BYTES {
        return Err(BootstrapError::MalformedUri("input exceeds maximum length"));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(BootstrapError::MalformedUri("empty input"));
    }
    // Soft-wrapped standalone URI (e.g. wrapped across lines in an email with no spaces).
    if trimmed.starts_with(BOOTSTRAP_URI_PREFIX) && !trimmed.chars().any(|c| c == ' ' || c == '\t')
    {
        let joined: String = trimmed
            .chars()
            .filter(|c| *c != '\r' && *c != '\n')
            .collect();
        if joined.starts_with("ppvpn://bootstrap?") {
            return Ok(joined);
        }
    }
    let Some(start) = trimmed.find(BOOTSTRAP_URI_PREFIX) else {
        return Err(BootstrapError::MalformedUri(
            "missing ppvpn://bootstrap scheme",
        ));
    };
    let tail = &trimmed[start..];
    let end = tail
        .char_indices()
        .find_map(|(idx, ch)| {
            let stop = !ch.is_ascii_graphic()
                || matches!(
                    ch,
                    '"' | '\'' | '<' | '>' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';'
                );
            stop.then_some(idx)
        })
        .unwrap_or(tail.len());
    let candidate = tail[..end].trim_end_matches('.');
    if !candidate.starts_with("ppvpn://bootstrap?") {
        return Err(BootstrapError::MalformedUri(
            "bootstrap URI must start with ppvpn://bootstrap?",
        ));
    }
    Ok(candidate.to_string())
}

struct ParsedBootstrapEnvelope<'a> {
    raw_p: &'a str,
    raw_s: &'a str,
    payload_bytes: Vec<u8>,
    signature_bytes: [u8; ED25519_SIG_LEN],
}

fn parse_envelope(uri: &str) -> Result<ParsedBootstrapEnvelope<'_>, BootstrapError> {
    if uri.contains('#') {
        return Err(BootstrapError::MalformedUri("URI fragment is not allowed"));
    }
    let Some(query) = uri.strip_prefix("ppvpn://bootstrap?") else {
        return Err(BootstrapError::MalformedUri(
            "expected ppvpn://bootstrap? query",
        ));
    };
    let mut v_val: Option<&str> = None;
    let mut p_val: Option<&str> = None;
    let mut s_val: Option<&str> = None;

    for pair in query.split('&') {
        if pair.is_empty() {
            return Err(BootstrapError::MalformedUri("empty query parameter"));
        }
        let Some((k, v)) = pair.split_once('=') else {
            return Err(BootstrapError::MalformedUri("malformed query parameter"));
        };
        match k {
            "v" => {
                if v_val.replace(v).is_some() {
                    return Err(BootstrapError::MalformedUri("duplicate v parameter"));
                }
            }
            "p" => {
                if p_val.replace(v).is_some() {
                    return Err(BootstrapError::MalformedUri("duplicate p parameter"));
                }
            }
            "s" => {
                if s_val.replace(v).is_some() {
                    return Err(BootstrapError::MalformedUri("duplicate s parameter"));
                }
            }
            _ => {
                return Err(BootstrapError::MalformedUri("unknown query parameter"));
            }
        }
    }

    let v_raw = v_val.ok_or(BootstrapError::MalformedUri("missing v parameter"))?;
    let version: u32 = v_raw
        .parse()
        .map_err(|_| BootstrapError::MalformedUri("invalid v parameter"))?;
    if version != BOOTSTRAP_PROTOCOL_VERSION {
        return Err(BootstrapError::UnsupportedVersion(version));
    }

    let raw_p = p_val.ok_or(BootstrapError::MalformedUri("missing p parameter"))?;
    let raw_s = s_val.ok_or(BootstrapError::MalformedUri("missing s parameter"))?;
    if raw_p.is_empty() || raw_s.is_empty() {
        return Err(BootstrapError::MalformedUri("empty p or s parameter"));
    }

    let payload_bytes = URL_SAFE_NO_PAD
        .decode(raw_p)
        .map_err(|_| BootstrapError::MalformedUri("p is not valid base64url-nopad"))?;
    if payload_bytes.is_empty() || payload_bytes.len() > MAX_PAYLOAD_BYTES {
        return Err(BootstrapError::MalformedUri("payload size out of bounds"));
    }

    let sig_vec = URL_SAFE_NO_PAD
        .decode(raw_s)
        .map_err(|_| BootstrapError::MalformedUri("s is not valid base64url-nopad"))?;
    let signature_bytes: [u8; ED25519_SIG_LEN] = sig_vec
        .try_into()
        .map_err(|_| BootstrapError::MalformedUri("Ed25519 signature must be 64 bytes"))?;

    Ok(ParsedBootstrapEnvelope {
        raw_p,
        raw_s,
        payload_bytes,
        signature_bytes,
    })
}

fn verify_ed25519_signature(
    payload_bytes: &[u8],
    signature_bytes: &[u8; ED25519_SIG_LEN],
    trusted_keys: &[[u8; ED25519_KEY_LEN]],
) -> Result<(), BootstrapError> {
    if trusted_keys.is_empty() {
        return Err(BootstrapError::KeyNotConfigured);
    }
    let ok = trusted_keys.iter().any(|pubkey| {
        UnparsedPublicKey::new(&ED25519, pubkey)
            .verify(payload_bytes, signature_bytes)
            .is_ok()
    });
    if ok {
        Ok(())
    } else {
        Err(BootstrapError::InvalidSignature)
    }
}

struct ValidatedPayload {
    payload: BootstrapPayload,
    ech_bytes: Option<Vec<u8>>,
    issued_unix: i64,
    expires_unix: i64,
}

fn validate_payload_fields(raw: &BootstrapPayload) -> Result<ValidatedPayload, BootstrapError> {
    if raw.v != BOOTSTRAP_PROTOCOL_VERSION {
        return Err(BootstrapError::UnsupportedVersion(raw.v));
    }
    if raw.revision == 0 {
        return Err(BootstrapError::RevisionBelowMinimum {
            revision: 0,
            min_revision: 1,
        });
    }
    let issued_unix = parse_rfc3339_unix(raw.issued_at.trim()).ok_or(
        BootstrapError::InvalidTimestamps("invalid issued_at RFC 3339 timestamp"),
    )?;
    let expires_unix = parse_rfc3339_unix(raw.expires_at.trim()).ok_or(
        BootstrapError::InvalidTimestamps("invalid expires_at RFC 3339 timestamp"),
    )?;
    if expires_unix <= issued_unix {
        return Err(BootstrapError::InvalidTimestamps(
            "expires_at must be strictly after issued_at",
        ));
    }

    let api_base = validate_bootstrap_origin(&raw.api_base)?;
    let telemetry_base = match raw.telemetry_base.as_deref().map(str::trim) {
        Some(tele) if !tele.is_empty() => Some(validate_bootstrap_origin(tele)?),
        _ => None,
    };
    let (ech_str, ech_bytes) = match raw.ech_config_list.as_deref().map(str::trim) {
        Some(ech) if !ech.is_empty() => {
            let bytes = URL_SAFE_NO_PAD.decode(ech).map_err(|_| {
                BootstrapError::InvalidPayload("ech_config_list must be base64url-nopad")
            })?;
            if bytes.is_empty() || bytes.len() > MAX_ECH_CONFIG_LIST_BYTES {
                return Err(BootstrapError::InvalidPayload(
                    "ech_config_list size out of bounds",
                ));
            }
            (Some(ech.to_string()), Some(bytes))
        }
        _ => (None, None),
    };

    Ok(ValidatedPayload {
        payload: BootstrapPayload {
            v: BOOTSTRAP_PROTOCOL_VERSION,
            revision: raw.revision,
            issued_at: raw.issued_at.trim().to_string(),
            expires_at: raw.expires_at.trim().to_string(),
            api_base,
            telemetry_base,
            ech_config_list: ech_str,
        },
        ech_bytes,
        issued_unix,
        expires_unix,
    })
}

fn verify_internal(
    raw: &str,
    trusted_keys: &[[u8; ED25519_KEY_LEN]],
    min_revision: u64,
    current_revision: Option<u64>,
    check_time: Option<SystemTime>,
) -> Result<VerifiedBootstrapCode, BootstrapError> {
    let extracted = extract_bootstrap_uri(raw)?;
    let envelope = parse_envelope(&extracted)?;
    // CRITICAL: verify Ed25519 signature over raw `p` bytes BEFORE deserializing JSON.
    verify_ed25519_signature(
        &envelope.payload_bytes,
        &envelope.signature_bytes,
        trusted_keys,
    )?;

    let decoded: BootstrapPayload = serde_json::from_slice(&envelope.payload_bytes)
        .map_err(|_| BootstrapError::InvalidPayload("invalid JSON structure"))?;
    let ValidatedPayload {
        payload,
        ech_bytes: ech_config_list_bytes,
        issued_unix: issued_at_unix,
        expires_unix: expires_at_unix,
    } = validate_payload_fields(&decoded)?;

    if payload.revision < min_revision {
        return Err(BootstrapError::RevisionBelowMinimum {
            revision: payload.revision,
            min_revision,
        });
    }
    if let Some(current) = current_revision {
        if payload.revision <= current {
            return Err(BootstrapError::RevisionReplayOrRollback {
                revision: payload.revision,
                current_revision: current,
            });
        }
    }
    if let Some(now) = check_time {
        let now_unix = system_time_unix(now);
        if issued_at_unix > now_unix.saturating_add(MAX_FUTURE_ISSUED_SKEW_SECS) {
            return Err(BootstrapError::InvalidTimestamps(
                "issued_at is too far in the future",
            ));
        }
        if now_unix > expires_at_unix.saturating_add(CLOCK_SKEW_TOLERANCE_SECS) {
            return Err(BootstrapError::Expired);
        }
    }

    let canonical_uri = format!(
        "{BOOTSTRAP_URI_PREFIX}?v={BOOTSTRAP_PROTOCOL_VERSION}&p={}&s={}",
        envelope.raw_p, envelope.raw_s
    );
    Ok(VerifiedBootstrapCode {
        canonical_uri,
        payload,
        ech_config_list_bytes,
        issued_at_unix,
        expires_at_unix,
    })
}

/// Verifies an incoming user-supplied bootstrap code against explicit public keys,
/// `min_revision`, `current_revision` (strict monotonic `>`), and `now`.
pub fn verify_bootstrap_code_with_keys(
    raw: &str,
    trusted_keys: &[[u8; ED25519_KEY_LEN]],
    min_revision: u64,
    current_revision: Option<u64>,
    now: SystemTime,
) -> Result<VerifiedBootstrapCode, BootstrapError> {
    verify_internal(raw, trusted_keys, min_revision, current_revision, Some(now))
}

/// Verifies an incoming user-supplied bootstrap code against `trust`.
pub fn verify_bootstrap_code(
    raw: &str,
    trust: &BootstrapTrustConfig,
    current_revision: Option<u64>,
    now: SystemTime,
) -> Result<VerifiedBootstrapCode, BootstrapError> {
    verify_bootstrap_code_with_keys(
        raw,
        &trust.trusted_keys,
        trust.min_revision,
        current_revision,
        now,
    )
}

/// Re-verifies a persisted `bootstrap-override.json` code on startup
/// (`revision >= trust.min_revision`, without comparing against itself).
pub fn verify_persisted_bootstrap_code(
    raw: &str,
    trust: &BootstrapTrustConfig,
    now: SystemTime,
) -> Result<VerifiedBootstrapCode, BootstrapError> {
    verify_internal(
        raw,
        &trust.trusted_keys,
        trust.min_revision,
        None,
        Some(now),
    )
}

/// Reads the highest cryptographically valid `revision` currently stored in
/// `<dir>/bootstrap-override.json` (even if expired), so an expired override
/// cannot be rolled back to an older revision. Unsigned/corrupt files return `None`.
pub fn persisted_signed_revision(dir: &Path, trust: &BootstrapTrustConfig) -> Option<u64> {
    let path = dir.join(BOOTSTRAP_OVERRIDE_FILE);
    let raw = std::fs::read(path).ok()?;
    let file = serde_json::from_slice::<PersistedBootstrapOverride>(&raw).ok()?;
    if file.version != PERSISTED_FILE_VERSION {
        return None;
    }
    let verified = verify_internal(&file.code, &trust.trusted_keys, 0, None, None).ok()?;
    (verified.payload.revision == file.revision).then_some(verified.payload.revision)
}

/// Loads and offline-verifies `<dir>/bootstrap-override.json` on startup.
/// Automatically removes unreadable, expired, untrusted, or superseded
/// (`revision < trust.min_revision`) files so the client falls back cleanly.
pub fn load_persisted_override(
    dir: &Path,
    trust: &BootstrapTrustConfig,
    now: SystemTime,
) -> Option<VerifiedBootstrapCode> {
    let path = dir.join(BOOTSTRAP_OVERRIDE_FILE);
    let raw = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(err) => {
            tracing::warn!("bootstrap override: read failed ({err}), ignoring");
            return None;
        }
    };
    let file = match serde_json::from_slice::<PersistedBootstrapOverride>(&raw) {
        Ok(file) if file.version == PERSISTED_FILE_VERSION => file,
        _ => {
            tracing::warn!("bootstrap override: unreadable file, removing");
            let _ = std::fs::remove_file(&path);
            return None;
        }
    };
    match verify_persisted_bootstrap_code(&file.code, trust, now) {
        Ok(verified) if verified.payload.revision == file.revision => Some(verified),
        Ok(_) => {
            tracing::warn!("bootstrap override: revision mismatch in file, removing");
            let _ = std::fs::remove_file(&path);
            None
        }
        Err(reason) => {
            tracing::info!(%reason, "bootstrap override: retiring inactive override and reverting to default origin");
            let _ = std::fs::remove_file(&path);
            None
        }
    }
}

/// Verifies a new external bootstrap code (enforcing strict `revision > current`
/// and `revision >= trust.min_revision`) and persists `<dir>/bootstrap-override.json`
/// atomically with `0600` permissions on Unix.
pub fn apply_and_persist_override(
    dir: &Path,
    raw: &str,
    trust: &BootstrapTrustConfig,
    now: SystemTime,
) -> Result<VerifiedBootstrapCode, BootstrapError> {
    let current_revision = persisted_signed_revision(dir, trust);
    let verified = verify_bootstrap_code(raw, trust, current_revision, now)?;
    let record = PersistedBootstrapOverride {
        version: PERSISTED_FILE_VERSION,
        code: verified.canonical_uri.clone(),
        revision: verified.payload.revision,
    };
    let bytes = serde_json::to_vec(&record)
        .map_err(|err| BootstrapError::Storage(format!("serialize override: {err}")))?;
    crate::device::write_private(&dir.join(BOOTSTRAP_OVERRIDE_FILE), &bytes)
        .map_err(BootstrapError::Storage)?;
    Ok(verified)
}

/// Removes `<dir>/bootstrap-override.json` if present. Returns `Ok(true)` when
/// an override file existed and was deleted.
pub fn clear_persisted_override(dir: &Path) -> Result<bool, BootstrapError> {
    let path = dir.join(BOOTSTRAP_OVERRIDE_FILE);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(BootstrapError::Storage(format!(
            "remove {}: {err}",
            path.display()
        ))),
    }
}

#[cfg(test)]
#[path = "bootstrap_code_tests.rs"]
mod tests;
