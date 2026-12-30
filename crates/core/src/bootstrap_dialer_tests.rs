use super::*;

const MULTI_PROFILE: &[u8] = include_bytes!("../../../testdata/profiles/multi-ingress.json");

#[test]
fn select_ingresses_prioritizes_healthy_and_diversifies_nodes_up_to_three() {
    let profile = profile::parse(MULTI_PROFILE).unwrap();
    let n0 = &profile.nodes[0];
    let n1 = &profile.nodes[1];
    let healthy = vec![(
        n1.id.clone(),
        n1.ingresses.last().unwrap().endpoint_key.clone(),
    )];
    let other = vec![(
        n0.id.clone(),
        n0.ingresses.last().unwrap().endpoint_key.clone(),
    )];
    let chosen = select_ingresses(&profile, &healthy, &other, 5);
    assert!(chosen.len() <= MAX_BOOTSTRAP_CANDIDATES);
    assert_eq!(chosen[0].0.id, n1.id);
    assert_eq!(
        chosen[0].1.endpoint_key,
        n1.ingresses.last().unwrap().endpoint_key
    );
    // Second pick comes from another node before reusing n1.
    assert_eq!(chosen[1].0.id, n0.id);
}

#[test]
fn build_plan_uses_minimal_translate_bootstrap_and_binds_physical_interface() {
    let mut cfg = BootstrapConfig::new(MULTI_PROFILE.to_vec());
    cfg.physical_interface = Some("eth0".into());
    cfg.default_route_is_virtual = true;
    let plan = build_plan(&cfg).unwrap();
    assert!(!plan.all_loopback);
    assert!(plan.candidates.len() <= MAX_BOOTSTRAP_CANDIDATES);
    translate::check(&plan.sail_json).unwrap();
    let doc: serde_json::Value = serde_json::from_str(&plan.sail_json).unwrap();
    assert!(doc.get("inbounds").is_none());
    assert!(doc["route"].get("rules").is_none());
    assert!(doc["route"].get("rule_set").is_none());
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    assert_eq!(doc["route"]["default_interface"], "eth0");
}

#[test]
fn build_plan_accepts_expired_cached_profile_and_rejects_inverted_timestamps() {
    let mut doc: serde_json::Value = serde_json::from_slice(MULTI_PROFILE).unwrap();
    doc["generated_at"] = "2020-01-01T00:00:00Z".into();
    doc["expires_at"] = "2020-01-01T01:00:00Z".into();
    let expired_cfg = BootstrapConfig::new(serde_json::to_vec(&doc).unwrap());
    assert!(build_plan(&expired_cfg).is_ok());

    doc["generated_at"] = "2020-01-01T02:00:00Z".into();
    doc["expires_at"] = "2020-01-01T01:00:00Z".into();
    let inverted_cfg = BootstrapConfig::new(serde_json::to_vec(&doc).unwrap());
    assert_eq!(
        build_plan(&inverted_cfg).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn build_plan_fails_closed_for_blackhole_tun_without_physical_interface() {
    let mut cfg = BootstrapConfig::new(MULTI_PROFILE.to_vec());
    cfg.physical_interface = None;
    cfg.default_route_is_virtual = true;
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    assert_eq!(
        build_plan(&cfg).unwrap_err().kind(),
        io::ErrorKind::NotConnected
    );
    #[cfg(any(target_os = "android", target_os = "ios"))]
    let _ = cfg;
}

fn self_signed_pem() -> (Vec<String>, Vec<String>) {
    use btls::asn1::Asn1Time;
    use btls::bn::BigNum;
    use btls::ec::{EcGroup, EcKey};
    use btls::hash::MessageDigest;
    use btls::nid::Nid;
    use btls::pkey::PKey;
    use btls::x509::extension::SubjectAlternativeName;
    use btls::x509::{X509NameBuilder, X509};
    let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap();
    let key = PKey::from_ec_key(EcKey::generate(&group).unwrap()).unwrap();
    let mut name = X509NameBuilder::new().unwrap();
    name.append_entry_by_text("CN", "localhost").unwrap();
    let name = name.build();
    let mut builder = X509::builder().unwrap();
    builder.set_version(2).unwrap();
    let serial = BigNum::from_u32(1).unwrap().to_asn1_integer().unwrap();
    builder.set_serial_number(&serial).unwrap();
    builder.set_subject_name(&name).unwrap();
    builder.set_issuer_name(&name).unwrap();
    builder.set_pubkey(&key).unwrap();
    builder
        .set_not_before(&Asn1Time::days_from_now(0).unwrap())
        .unwrap();
    builder
        .set_not_after(&Asn1Time::days_from_now(1).unwrap())
        .unwrap();
    let san = SubjectAlternativeName::new()
        .dns("localhost")
        .build(&builder.x509v3_context(None, None))
        .unwrap();
    builder.append_extension(&san).unwrap();
    builder.sign(&key, MessageDigest::sha256()).unwrap();
    let cert_pem = String::from_utf8(builder.build().to_pem().unwrap()).unwrap();
    let key_pem = String::from_utf8(key.private_key_to_pem_pkcs8().unwrap()).unwrap();
    (
        cert_pem.lines().map(str::to_owned).collect(),
        key_pem.lines().map(str::to_owned).collect(),
    )
}

#[tokio::test]
async fn real_sail_anytls_bootstrap_dialer_relays_tcp_and_tears_down_when_idle() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let echo = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let echo_port = echo.local_addr().unwrap().port();
    let echo_task = tokio::spawn(async move {
        while let Ok((mut s, _)) = echo.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 64];
                if let Ok(n) = s.read(&mut buf).await {
                    let _ = s.write_all(&buf[..n]).await;
                }
            });
        }
    });

    let secret = "bootstrap-test-secret-012345";
    let (cert, key) = self_signed_pem();
    let node = Instance::new(
        Options::new()
            .run_dir(RunDir::Off)
            .threads(Threads::One)
            .log_lines(0),
    )
    .unwrap();
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let node_port = probe.local_addr().unwrap().port();
    drop(probe);
    let server_cfg = serde_json::json!({
        "log": { "level": "warn" },
        "inbounds": [{
            "type": "anytls",
            "tag": "anytls-in",
            "listen": "127.0.0.1",
            "listen_port": node_port,
            "users": [{ "name": "u", "password": secret }],
            "tls": { "enabled": true, "server_name": "localhost", "certificate": cert, "key": key }
        }],
        "outbounds": [{ "type": "direct", "tag": "direct" }],
        "route": { "final": "direct" }
    })
    .to_string();
    node.start(Config::Json(server_cfg)).await.unwrap();

    let profile = serde_json::json!({
        "schema_version": 1,
        "revision": "boot-r1",
        "selection": { "mode": "manual", "default_node_id": "n1" },
        "nodes": [{
            "id": "n1",
            "name": "Local AnyTLS",
            "entry_key": "local",
            "exit": { "region": "local", "country_code": "US" },
            "capabilities": { "tcp": true, "udp": false },
            "ingresses": [{
                "role": "primary",
                "endpoint_key": "ep1",
                "replica_ordinal": 0,
                "protocol": "anytls",
                "endpoint": { "domain": "localhost", "ip": "127.0.0.1", "port": node_port },
                "credentials": { "anytls": { "password": secret } },
                "tls": { "server_name": "localhost", "insecure": true },
                "capabilities": { "tcp": true, "udp": false }
            }]
        }],
        "routing": { "rules": [], "final": { "type": "direct" } }
    });

    let dialer = BootstrapDialer::new();
    dialer.set_allow_loopback_profile(true);
    let mut cfg = BootstrapConfig::new(serde_json::to_vec(&profile).unwrap());
    cfg.dial_timeout = Duration::from_secs(5);
    cfg.idle_timeout = Duration::from_millis(250);
    dialer.update_config(Some(cfg));

    let mut stream = dialer
        .dial_tcp("127.0.0.1", echo_port, Duration::from_secs(5))
        .await
        .unwrap();
    assert!(dialer.is_running());
    stream.write_all(b"ping-via-anytls").await.unwrap();
    let mut reply = [0u8; 15];
    stream.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"ping-via-anytls");
    drop(stream);

    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(
        !dialer.is_running(),
        "idle reaper must stop ephemeral sail instance"
    );

    let _ = node.stop().await;
    echo_task.abort();
}
