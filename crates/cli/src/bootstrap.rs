//! CLI commands and startup loader for offline Ed25519-signed connection
//! bootstrap codes (`ppvpn://bootstrap`, #1098).

use std::path::Path;
use std::time::{Duration, SystemTime};

use ppvpn_account::bootstrap_code::{
    apply_and_persist_override, clear_persisted_override, decode_ed25519_key_32,
    encode_base64url_32, encode_hex_32, format_rfc3339_utc, generate_signing_keypair,
    load_persisted_override, parse_rfc3339_unix, public_key_from_seed, sign_bootstrap_payload,
    system_time_unix, BootstrapError, BootstrapPayload, BootstrapStatus, BootstrapTrustConfig,
    VerifiedBootstrapCode, Zeroizing, BOOTSTRAP_PROTOCOL_VERSION,
};
use serde_json::json;

use crate::buildinfo::{self, BuildConfig};
use crate::cli::{self, BootstrapCommand};
use crate::client;
use crate::commands::output_error;
use crate::env::Env;
use crate::error::{CliError, Exit, Result};
use crate::output::Printer;
use crate::paths::{self, Paths};
use crate::Hooks;

/// Default + effective API configuration after checking `state_dir/bootstrap-override.json`.
pub struct EffectiveBuildConfig {
    pub default_config: BuildConfig,
    pub effective_config: BuildConfig,
    pub active_override: Option<VerifiedBootstrapCode>,
    pub trust: BootstrapTrustConfig,
}

pub fn trust_config(hooks: &Hooks) -> BootstrapTrustConfig {
    hooks
        .bootstrap_trust
        .clone()
        .unwrap_or_else(BootstrapTrustConfig::compiled)
}

pub fn base_build_config(env: &Env, hooks: &Hooks) -> Result<BuildConfig> {
    match &hooks.build {
        Some(config) => Ok(config.clone()),
        None => buildinfo::resolve(env),
    }
}

/// Resolves the build configuration and automatically loads & offline-verifies
/// `<state_dir>/bootstrap-override.json` when present. Invalid, expired, or
/// superseded (`revision < min_revision`) override files are removed by
/// [`load_persisted_override`] so the CLI falls back cleanly to `default_config`.
pub fn resolve_effective_config(env: &Env, hooks: &Hooks) -> Result<EffectiveBuildConfig> {
    let default_config = base_build_config(env, hooks)?;
    let trust = trust_config(hooks);
    let active_override = Paths::resolve(env)
        .ok()
        .and_then(|paths| load_persisted_override(&paths.state_dir, &trust, SystemTime::now()));
    let mut effective_config = default_config.clone();
    if let Some(verified) = &active_override {
        effective_config.api_base = verified.payload.api_base.clone();
    }
    Ok(EffectiveBuildConfig {
        default_config,
        effective_config,
        active_override,
        trust,
    })
}

/// Parses a bootstrap TTL duration such as `168h`, `7d`, `30m`, or `90s`.
pub fn parse_ttl(raw: &str) -> Option<Duration> {
    let trimmed = raw.trim();
    if let Some(days_raw) = trimmed.strip_suffix('d') {
        if !days_raw.is_empty() && days_raw.bytes().all(|b| b.is_ascii_digit()) {
            let days: u64 = days_raw.parse().ok()?;
            return days.checked_mul(86_400).map(Duration::from_secs);
        }
    }
    cli::parse_duration(trimmed)
}

pub fn map_bootstrap_error(err: BootstrapError) -> CliError {
    let message = err.to_string();
    match err {
        BootstrapError::KeyNotConfigured => {
            CliError::new(Exit::Incompatible, "BOOTSTRAP_KEY_NOT_CONFIGURED", message)
        }
        BootstrapError::MalformedUri(_) => {
            CliError::new(Exit::Argument, "BOOTSTRAP_MALFORMED_URI", message)
        }
        BootstrapError::UnsupportedVersion(_) => {
            CliError::new(Exit::Incompatible, "BOOTSTRAP_UNSUPPORTED_VERSION", message)
        }
        BootstrapError::InvalidSignature => {
            CliError::new(Exit::Argument, "BOOTSTRAP_INVALID_SIGNATURE", message)
        }
        BootstrapError::InvalidPayload(_) => {
            CliError::new(Exit::Argument, "BOOTSTRAP_INVALID_PAYLOAD", message)
        }
        BootstrapError::InvalidTimestamps(_) => {
            CliError::new(Exit::Argument, "BOOTSTRAP_INVALID_TIMESTAMPS", message)
        }
        BootstrapError::Expired => CliError::new(Exit::Argument, "BOOTSTRAP_EXPIRED", message),
        BootstrapError::RevisionReplayOrRollback { .. } => {
            CliError::new(Exit::Argument, "BOOTSTRAP_REVISION_ROLLBACK", message)
        }
        BootstrapError::RevisionBelowMinimum { .. } => {
            CliError::new(Exit::Argument, "BOOTSTRAP_REVISION_BELOW_MINIMUM", message)
        }
        BootstrapError::InvalidOrigin(_) => {
            CliError::new(Exit::Argument, "BOOTSTRAP_INVALID_ORIGIN", message)
        }
        BootstrapError::Storage(_) => CliError::environment("BOOTSTRAP_STORAGE_FAILED", message),
    }
}

fn build_status(
    default_api_base: &str,
    trust: &BootstrapTrustConfig,
    verified: Option<&VerifiedBootstrapCode>,
) -> BootstrapStatus {
    match verified {
        Some(v) => BootstrapStatus {
            key_configured: trust.is_configured(),
            min_revision: trust.min_revision,
            active: true,
            revision: Some(v.payload.revision),
            api_base: v.payload.api_base.clone(),
            default_api_base: default_api_base.to_string(),
            telemetry_base: v.payload.telemetry_base.clone(),
            issued_at: Some(v.payload.issued_at.clone()),
            expires_at: Some(v.payload.expires_at.clone()),
        },
        None => BootstrapStatus {
            key_configured: trust.is_configured(),
            min_revision: trust.min_revision,
            active: false,
            revision: None,
            api_base: default_api_base.to_string(),
            default_api_base: default_api_base.to_string(),
            telemetry_base: None,
            issued_at: None,
            expires_at: None,
        },
    }
}

fn format_status_human(status: &BootstrapStatus) -> String {
    if status.active {
        let mut text = format!(
            "Bootstrap override: active (revision {}, expires {})\nAPI origin: {} (default: {})",
            status.revision.unwrap_or_default(),
            status.expires_at.as_deref().unwrap_or("-"),
            status.api_base,
            status.default_api_base,
        );
        if let Some(tele) = &status.telemetry_base {
            text.push_str(&format!("\nTelemetry origin: {tele}"));
        }
        text
    } else {
        format!(
            "Bootstrap override: none\nAPI origin: {}\nVerification key configured: {}",
            status.default_api_base,
            if status.key_configured { "yes" } else { "no" },
        )
    }
}

pub fn run_command(
    command: &BootstrapCommand,
    env: &Env,
    hooks: &Hooks,
    out: &mut Printer,
) -> Result<()> {
    match command {
        BootstrapCommand::Status => status_command(env, hooks, out),
        BootstrapCommand::Apply { code } => apply_command(code, env, hooks, out),
        BootstrapCommand::Clear => clear_command(env, hooks, out),
        BootstrapCommand::Keygen { out: key_path } => keygen_command(key_path, out),
        BootstrapCommand::Sign {
            key,
            api_base,
            revision,
            telemetry_base,
            ech_config_list,
            ttl,
            issued_at,
            expires_at,
        } => sign_command(
            SignArgs {
                key,
                api_base,
                revision: *revision,
                telemetry_base: telemetry_base.as_deref(),
                ech_config_list: ech_config_list.as_deref(),
                ttl,
                issued_at: issued_at.as_deref(),
                expires_at: expires_at.as_deref(),
            },
            out,
        ),
    }
}

fn status_command(env: &Env, hooks: &Hooks, out: &mut Printer) -> Result<()> {
    let paths = Paths::resolve(env)?;
    let default_config = base_build_config(env, hooks)?;
    let trust = trust_config(hooks);
    let verified = load_persisted_override(&paths.state_dir, &trust, SystemTime::now());
    let status = build_status(&default_config.api_base, &trust, verified.as_ref());
    let mut value = serde_json::to_value(&status).unwrap_or_else(|_| json!({}));
    value["ok"] = json!(true);
    out.success(&value, &format_status_human(&status))
        .map_err(output_error)
}

fn apply_command(code: &str, env: &Env, hooks: &Hooks, out: &mut Printer) -> Result<()> {
    let paths = Paths::resolve(env)?;
    let default_config = base_build_config(env, hooks)?;
    let trust = trust_config(hooks);
    paths::ensure_private_dir(&paths.state_dir, true).map_err(|err| {
        CliError::environment(
            "STATE_DIRECTORY_UNAVAILABLE",
            format!("cannot prepare {}: {err}", paths.state_dir.display()),
        )
    })?;
    let verified = apply_and_persist_override(&paths.state_dir, code, &trust, SystemTime::now())
        .map_err(map_bootstrap_error)?;
    let status = build_status(&default_config.api_base, &trust, Some(&verified));
    let running = client::running_daemon(&paths).is_some();
    let mut value = serde_json::to_value(&status).unwrap_or_else(|_| json!({}));
    value["ok"] = json!(true);
    value["restart_required"] = json!(running);
    let mut human = format!(
        "Applied connection bootstrap code (revision {}, expires {}).\nAPI origin: {}",
        verified.payload.revision, verified.payload.expires_at, verified.payload.api_base,
    );
    if running {
        human.push_str("\nRun ppvpn restart to refresh the running proxy profile.");
    }
    out.success(&value, &human).map_err(output_error)
}

fn clear_command(env: &Env, hooks: &Hooks, out: &mut Printer) -> Result<()> {
    let paths = Paths::resolve(env)?;
    let default_config = base_build_config(env, hooks)?;
    let trust = trust_config(hooks);
    let cleared = clear_persisted_override(&paths.state_dir).map_err(map_bootstrap_error)?;
    let running = cleared && client::running_daemon(&paths).is_some();
    let status = build_status(&default_config.api_base, &trust, None);
    let mut value = serde_json::to_value(&status).unwrap_or_else(|_| json!({}));
    value["ok"] = json!(true);
    value["cleared"] = json!(cleared);
    value["restart_required"] = json!(running);
    let mut human = if cleared {
        format!(
            "Cleared connection bootstrap override. Reverted to default API origin: {}",
            default_config.api_base
        )
    } else {
        format!(
            "No connection bootstrap override was active. API origin: {}",
            default_config.api_base
        )
    };
    if running {
        human.push_str("\nRun ppvpn restart to refresh the running proxy profile.");
    }
    out.success(&value, &human).map_err(output_error)
}

fn keygen_command(key_path: &Path, out: &mut Printer) -> Result<()> {
    if key_path.exists() {
        return Err(CliError::environment(
            "KEY_FILE_EXISTS",
            format!(
                "refusing to overwrite existing signing key file {}",
                key_path.display()
            ),
        ));
    }
    if let Some(parent) = key_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|err| {
            CliError::environment(
                "KEY_FILE_WRITE_FAILED",
                format!("cannot create {}: {err}", parent.display()),
            )
        })?;
    }
    let (seed, pubkey) = generate_signing_keypair().map_err(map_bootstrap_error)?;
    let mut encoded_seed = Zeroizing::new(encode_base64url_32(&seed));
    encoded_seed.push('\n');
    paths::write_private_file(key_path, encoded_seed.as_bytes()).map_err(|err| {
        CliError::environment(
            "KEY_FILE_WRITE_FAILED",
            format!("cannot write {}: {err}", key_path.display()),
        )
    })?;
    let pub_hex = encode_hex_32(&pubkey);
    let pub_b64 = encode_base64url_32(&pubkey);
    let value = json!({
        "ok": true,
        "key_file": key_path,
        "public_key_hex": pub_hex,
        "public_key_base64url": pub_b64,
    });
    let human = format!(
        "Wrote private signing seed (0600): {}\nPublic key (hex): {pub_hex}\nPublic key (base64url): {pub_b64}",
        key_path.display(),
    );
    out.success(&value, &human).map_err(output_error)
}

struct SignArgs<'a> {
    key: &'a Path,
    api_base: &'a str,
    revision: u64,
    telemetry_base: Option<&'a str>,
    ech_config_list: Option<&'a str>,
    ttl: &'a str,
    issued_at: Option<&'a str>,
    expires_at: Option<&'a str>,
}

fn sign_command(args: SignArgs<'_>, out: &mut Printer) -> Result<()> {
    let raw_seed = Zeroizing::new(std::fs::read_to_string(args.key).map_err(|err| {
        CliError::environment(
            "KEY_FILE_UNREADABLE",
            format!("cannot read signing key {}: {err}", args.key.display()),
        )
    })?);
    let seed = Zeroizing::new(decode_ed25519_key_32(raw_seed.trim()).map_err(map_bootstrap_error)?);
    let pubkey = public_key_from_seed(&seed).map_err(map_bootstrap_error)?;

    let issued_str = match args.issued_at {
        Some(ts) => ts.trim().to_string(),
        None => format_rfc3339_utc(system_time_unix(SystemTime::now())),
    };
    let issued_unix = parse_rfc3339_unix(&issued_str).ok_or_else(|| {
        CliError::new(
            Exit::Argument,
            "BOOTSTRAP_INVALID_TIMESTAMPS",
            "invalid --issued-at RFC 3339 timestamp",
        )
    })?;
    let expires_str = match args.expires_at {
        Some(ts) => ts.trim().to_string(),
        None => {
            let dur = parse_ttl(args.ttl)
                .filter(|d| *d >= Duration::from_secs(1))
                .ok_or_else(|| {
                    CliError::argument(
                        "bootstrap sign --ttl must be at least 1s (such as 168h or 7d)",
                    )
                })?;
            let ttl_secs = i64::try_from(dur.as_secs())
                .map_err(|_| CliError::argument("bootstrap sign --ttl is too large"))?;
            let exp_unix = issued_unix.checked_add(ttl_secs).ok_or_else(|| {
                CliError::argument("bootstrap sign expiration overflows timestamp")
            })?;
            format_rfc3339_utc(exp_unix)
        }
    };

    let payload = BootstrapPayload {
        v: BOOTSTRAP_PROTOCOL_VERSION,
        revision: args.revision,
        issued_at: issued_str,
        expires_at: expires_str,
        api_base: args.api_base.trim().to_string(),
        telemetry_base: args
            .telemetry_base
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        ech_config_list: args
            .ech_config_list
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
    };
    let code = sign_bootstrap_payload(&seed, &payload).map_err(map_bootstrap_error)?;
    let value = json!({
        "ok": true,
        "code": code,
        "revision": payload.revision,
        "api_base": payload.api_base,
        "telemetry_base": payload.telemetry_base,
        "issued_at": payload.issued_at,
        "expires_at": payload.expires_at,
        "public_key_hex": encode_hex_32(&pubkey),
    });
    out.success(&value, &code).map_err(output_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ttl_supports_days_and_standard_units() {
        assert_eq!(parse_ttl("7d"), Some(Duration::from_secs(7 * 86_400)));
        assert_eq!(parse_ttl("168h"), Some(Duration::from_secs(168 * 3_600)));
        assert_eq!(parse_ttl("30m"), Some(Duration::from_secs(1_800)));
        assert_eq!(parse_ttl(""), None);
        assert_eq!(parse_ttl("abc"), None);
    }
}
