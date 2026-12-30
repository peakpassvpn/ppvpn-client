use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use super::*;

fn sample_time(unix_secs: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(unix_secs)
}

fn valid_payload(revision: u64) -> BootstrapPayload {
    BootstrapPayload {
        v: 1,
        revision,
        issued_at: "2026-12-30T00:00:00Z".into(),
        expires_at: "2027-01-06T00:00:00Z".into(),
        api_base: "https://recovery-01.example.com".into(),
        telemetry_base: Some("https://telemetry-01.example.com".into()),
        ech_config_list: None,
    }
}

#[test]
fn fail_closed_when_no_public_key_is_configured() {
    let (seed, _pub) = generate_signing_keypair().unwrap();
    let uri = sign_bootstrap_payload(&seed, &valid_payload(1)).unwrap();
    let empty_trust = BootstrapTrustConfig::from_optional_env(None, Some("   "), 0);
    assert!(!empty_trust.is_configured());
    let err =
        verify_bootstrap_code(&uri, &empty_trust, None, sample_time(1_798_588_800)).unwrap_err();
    assert_eq!(err, BootstrapError::KeyNotConfigured);
}

#[test]
fn signs_extracts_and_verifies_with_primary_or_next_key_in_hex_and_base64url() {
    let (seed_primary, pub_primary) = generate_signing_keypair().unwrap();
    let (seed_next, pub_next) = generate_signing_keypair().unwrap();

    let hex_primary = encode_hex_32(&pub_primary);
    let b64_next = encode_base64url_32(&pub_next);
    assert_eq!(decode_ed25519_key_32(&hex_primary).unwrap(), pub_primary);
    assert_eq!(decode_ed25519_key_32(&b64_next).unwrap(), pub_next);

    let trust = BootstrapTrustConfig::from_optional_env(Some(&hex_primary), Some(&b64_next), 5);
    assert_eq!(trust.trusted_keys.len(), 2);

    let now = sample_time(parse_rfc3339_unix("2026-12-31T12:00:00Z").unwrap() as u64);
    let uri_primary = sign_bootstrap_payload(&seed_primary, &valid_payload(5)).unwrap();
    let wrapped =
        format!("请复制以下连接引导码以更新服务连接配置：\n<{uri_primary}>\n有效期 7 天。");
    let verified1 = verify_bootstrap_code(&wrapped, &trust, None, now).unwrap();
    assert_eq!(verified1.payload.revision, 5);
    assert_eq!(
        verified1.payload.api_base,
        "https://recovery-01.example.com"
    );
    assert_eq!(
        verified1.payload.telemetry_base.as_deref(),
        Some("https://telemetry-01.example.com")
    );

    // Key rotation: signed by NEXT key also verifies offline, including line-wrapped standalone URI.
    let uri_next = sign_bootstrap_payload(&seed_next, &valid_payload(6)).unwrap();
    let split_at = uri_next.len() / 2;
    let soft_wrapped = format!("{}\r\n{}", &uri_next[..split_at], &uri_next[split_at..]);
    let verified2 = verify_bootstrap_code(&soft_wrapped, &trust, Some(5), now).unwrap();
    assert_eq!(verified2.payload.revision, 6);
    assert_eq!(verified2.canonical_uri, uri_next);
}

#[test]
fn tampering_any_byte_or_forging_signature_is_rejected_before_trusting_payload() {
    let (seed_legit, pub_legit) = generate_signing_keypair().unwrap();
    let (seed_attacker, _pub_attacker) = generate_signing_keypair().unwrap();
    let trust = BootstrapTrustConfig::with_keys(vec![pub_legit], 0);
    let now = sample_time(parse_rfc3339_unix("2026-12-31T12:00:00Z").unwrap() as u64);

    // 1. Forged signature from another private key -> InvalidSignature.
    let forged = sign_bootstrap_payload(&seed_attacker, &valid_payload(10)).unwrap();
    assert_eq!(
        verify_bootstrap_code(&forged, &trust, None, now),
        Err(BootstrapError::InvalidSignature)
    );

    // 2. Unverified garbage bytes in `p` must fail signature verification, never JSON parse errors.
    let garbage_p = URL_SAFE_NO_PAD.encode(b"{{not-even-json");
    let fake_s = URL_SAFE_NO_PAD.encode([0x42u8; 64]);
    let garbage_uri = format!("ppvpn://bootstrap?v=1&p={garbage_p}&s={fake_s}");
    assert_eq!(
        verify_bootstrap_code(&garbage_uri, &trust, None, now),
        Err(BootstrapError::InvalidSignature)
    );

    // 3. Flipping any byte of `p` or `s` on a valid URI is rejected.
    let valid_uri = sign_bootstrap_payload(&seed_legit, &valid_payload(10)).unwrap();
    let envelope = parse_envelope(&valid_uri).unwrap();
    let mut tampered_payload = envelope.payload_bytes.clone();
    tampered_payload[0] ^= 0x01;
    let tampered_p_uri = format!(
        "ppvpn://bootstrap?v=1&p={}&s={}",
        URL_SAFE_NO_PAD.encode(&tampered_payload),
        envelope.raw_s
    );
    assert_eq!(
        verify_bootstrap_code(&tampered_p_uri, &trust, None, now),
        Err(BootstrapError::InvalidSignature)
    );

    let mut tampered_sig = envelope.signature_bytes;
    tampered_sig[63] ^= 0x01;
    let tampered_s_uri = format!(
        "ppvpn://bootstrap?v=1&p={}&s={}",
        envelope.raw_p,
        URL_SAFE_NO_PAD.encode(tampered_sig)
    );
    assert_eq!(
        verify_bootstrap_code(&tampered_s_uri, &trust, None, now),
        Err(BootstrapError::InvalidSignature)
    );
}

#[test]
fn enforces_expiry_clock_skew_future_issued_at_and_revision_monotonicity() {
    let (seed, pubkey) = generate_signing_keypair().unwrap();
    let trust = BootstrapTrustConfig::with_keys(vec![pubkey], 10);
    let uri_r10 = sign_bootstrap_payload(&seed, &valid_payload(10)).unwrap();
    let uri_r9 = sign_bootstrap_payload(&seed, &valid_payload(9)).unwrap();

    let expires_unix = parse_rfc3339_unix("2027-01-06T00:00:00Z").unwrap() as u64;
    let issued_unix = parse_rfc3339_unix("2026-12-30T00:00:00Z").unwrap() as u64;

    // Revision below compiled minimum -> RevisionBelowMinimum.
    assert_eq!(
        verify_bootstrap_code(&uri_r9, &trust, None, sample_time(issued_unix + 60)),
        Err(BootstrapError::RevisionBelowMinimum {
            revision: 9,
            min_revision: 10,
        })
    );

    // Revision replay (== current) or rollback (< current) -> RevisionReplayOrRollback.
    assert_eq!(
        verify_bootstrap_code(&uri_r10, &trust, Some(10), sample_time(issued_unix + 60)),
        Err(BootstrapError::RevisionReplayOrRollback {
            revision: 10,
            current_revision: 10,
        })
    );
    assert_eq!(
        verify_bootstrap_code(&uri_r10, &trust, Some(12), sample_time(issued_unix + 60)),
        Err(BootstrapError::RevisionReplayOrRollback {
            revision: 10,
            current_revision: 12,
        })
    );

    // Exact 5-minute clock-skew boundary on `expires_at`.
    assert!(verify_bootstrap_code(
        &uri_r10,
        &trust,
        None,
        sample_time(expires_unix + CLOCK_SKEW_TOLERANCE_SECS as u64),
    )
    .is_ok());
    assert_eq!(
        verify_bootstrap_code(
            &uri_r10,
            &trust,
            None,
            sample_time(expires_unix + CLOCK_SKEW_TOLERANCE_SECS as u64 + 1),
        ),
        Err(BootstrapError::Expired)
    );

    // `issued_at` more than 24h in the future -> InvalidTimestamps.
    let before_24h = issued_unix - (MAX_FUTURE_ISSUED_SKEW_SECS as u64) - 1;
    assert!(matches!(
        verify_bootstrap_code(&uri_r10, &trust, None, sample_time(before_24h)),
        Err(BootstrapError::InvalidTimestamps(_))
    ));
}

#[test]
fn rejects_non_https_paths_queries_credentials_and_non_public_ips() {
    for valid in [
        ("https://api.example.com", "https://api.example.com"),
        ("https://API.EXAMPLE.COM:443/", "https://api.example.com"),
        (
            "https://edge.example.net:8443",
            "https://edge.example.net:8443",
        ),
        ("https://1.1.1.1", "https://1.1.1.1"),
        (
            "https://[2606:4700:4700::1111]:8443/",
            "https://[2606:4700:4700::1111]:8443",
        ),
    ] {
        assert_eq!(
            validate_bootstrap_origin(valid.0).unwrap(),
            valid.1,
            "{}",
            valid.0
        );
    }

    for invalid in [
        "",
        "http://api.example.com",
        "http://127.0.0.1:8080",
        "https://localhost",
        "https://sub.localhost",
        "https://box.local",
        "https://intranet",
        "https://user:pass@api.example.com",
        "https://user@api.example.com",
        "https://api.example.com/v1",
        "https://api.example.com/a/..",
        "https://api.example.com?x=1",
        "https://api.example.com#frag",
        "https://127.0.0.1",
        "https://10.0.0.1",
        "https://172.16.0.1",
        "https://172.31.255.254",
        "https://192.168.1.1",
        "https://169.254.1.1",
        "https://100.64.0.1",
        "https://198.18.0.1",
        "https://192.0.2.1",
        "https://0.0.0.0",
        "https://2130706433", // decimal 127.0.0.1
        "https://[::1]",
        "https://[::]",
        "https://[fe80::1]",
        "https://[fc00::1]",
        "https://[fd12:3456::1]",
        "https://[2001:db8::1]",
        "https://[::ffff:127.0.0.1]",
        "https://[::ffff:10.0.0.1]",
        "https://[64:ff9b::10.0.0.1]",
    ] {
        assert!(
            matches!(
                validate_bootstrap_origin(invalid),
                Err(BootstrapError::InvalidOrigin(_))
            ),
            "expected InvalidOrigin for {invalid:?}"
        );
    }
}

#[test]
fn persistence_enforces_0600_monotonic_updates_and_auto_retires_on_min_revision_upgrade() {
    let dir = std::env::temp_dir().join(format!(
        "ppvpn-bootstrap-test-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();

    let (seed, pubkey) = generate_signing_keypair().unwrap();
    let trust_v1 = BootstrapTrustConfig::with_keys(vec![pubkey], 1);
    let now = sample_time(parse_rfc3339_unix("2026-12-31T12:00:00Z").unwrap() as u64);

    let code_r2 = sign_bootstrap_payload(&seed, &valid_payload(2)).unwrap();
    let code_r3 = sign_bootstrap_payload(
        &seed,
        &BootstrapPayload {
            api_base: "https://recovery-02.example.com".into(),
            ..valid_payload(3)
        },
    )
    .unwrap();

    // 1. Apply revision 2 -> persisted with 0600 on Unix.
    let applied = apply_and_persist_override(&dir, &code_r2, &trust_v1, now).unwrap();
    assert_eq!(applied.payload.revision, 2);
    let file_path = dir.join(BOOTSTRAP_OVERRIDE_FILE);
    assert!(file_path.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&file_path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    // 2. Startup reload accepts the same persisted revision 2 (>= min_revision 1).
    let loaded = load_persisted_override(&dir, &trust_v1, now).unwrap();
    assert_eq!(loaded.payload.revision, 2);
    assert_eq!(loaded.payload.api_base, "https://recovery-01.example.com");

    // 3. Re-applying revision 2 externally is rejected as replay/rollback.
    assert_eq!(
        apply_and_persist_override(&dir, &code_r2, &trust_v1, now),
        Err(BootstrapError::RevisionReplayOrRollback {
            revision: 2,
            current_revision: 2,
        })
    );

    // 4. Even if current time advances past revision 2's expiry (before startup cleanup),
    //    importing an older revision 1 (with a longer expiry) is STILL blocked by signed revision 2!
    let code_r1_long = sign_bootstrap_payload(
        &seed,
        &BootstrapPayload {
            expires_at: "2027-06-01T00:00:00Z".into(),
            ..valid_payload(1)
        },
    )
    .unwrap();
    let after_r2_expiry = sample_time(parse_rfc3339_unix("2027-02-01T00:00:00Z").unwrap() as u64);
    assert_eq!(
        apply_and_persist_override(&dir, &code_r1_long, &trust_v1, after_r2_expiry),
        Err(BootstrapError::RevisionReplayOrRollback {
            revision: 1,
            current_revision: 2,
        })
    );

    // 5. Higher revision 3 upgrades cleanly.
    let upgraded = apply_and_persist_override(&dir, &code_r3, &trust_v1, now).unwrap();
    assert_eq!(upgraded.payload.revision, 3);
    assert_eq!(upgraded.payload.api_base, "https://recovery-02.example.com");

    // 6. Client binary upgrades to `COMPILED_MIN_BOOTSTRAP_REVISION = 4`:
    //    startup reload automatically retires and deletes the old revision 3 override!
    let trust_v4 = BootstrapTrustConfig::with_keys(vec![pubkey], 4);
    assert!(load_persisted_override(&dir, &trust_v4, now).is_none());
    assert!(
        !Path::new(&file_path).exists(),
        "superseded override file must be deleted automatically"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rfc3339_parser_and_formatter_round_trip_leap_years_and_offsets() {
    assert_eq!(parse_rfc3339_unix("1970-01-01T00:00:00Z"), Some(0));
    assert_eq!(format_rfc3339_utc(0), "1970-01-01T00:00:00Z");

    // Leap day 2024-02-29 valid; non-leap 2026-02-29 invalid.
    let leap = parse_rfc3339_unix("2024-02-29T23:59:59Z").unwrap();
    assert_eq!(format_rfc3339_utc(leap), "2024-02-29T23:59:59Z");
    assert_eq!(parse_rfc3339_unix("2026-02-29T00:00:00Z"), None);
    assert_eq!(parse_rfc3339_unix("2100-02-29T00:00:00Z"), None);

    // Timezone offset handling.
    assert_eq!(
        parse_rfc3339_unix("2026-12-30T08:00:00+08:00"),
        parse_rfc3339_unix("2026-12-30T00:00:00Z")
    );
    assert_eq!(
        parse_rfc3339_unix("2026-12-29T19:30:00.123456-04:30"),
        parse_rfc3339_unix("2026-12-30T00:00:00Z")
    );
    for bad in [
        "2026-12-30 00:00:00Z",
        "2026-13-01T00:00:00Z",
        "2026-04-31T00:00:00Z",
        "2026-12-30T24:00:00Z",
        "2026-12-30T00:60:00Z",
        "2026-12-30T00:00:00.",
        "2026-12-30T00:00:00+25:00",
    ] {
        assert_eq!(parse_rfc3339_unix(bad), None, "{bad}");
    }
}
