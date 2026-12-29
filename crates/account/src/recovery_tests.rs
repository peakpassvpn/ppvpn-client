use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rcgen::generate_simple_self_signed;
use rustls::pki_types::PrivatePkcs8KeyDer;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;

use crate::api::{Api, ApiConfig};
use crate::doh_https::DohAnswer;
use crate::physical_net::PhysicalNetSnapshot;
use crate::recovery::RecoveryTier;
use crate::relay::{ControlPlaneRelay, RelayFuture, RelayStream};
use crate::sse::UnreadStreamItem;

fn make_tls_server(host: &str) -> (rustls::RootCertStore, Arc<rustls::ServerConfig>) {
    let key = generate_simple_self_signed(vec![host.to_string()]).unwrap();
    let cert = key.cert.der().clone();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let server = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.clone()],
            PrivatePkcs8KeyDer::from(key.signing_key.serialize_der()).into(),
        )
        .unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert).unwrap();
    (roots, Arc::new(server))
}

async fn read_http_request(stream: &mut (impl AsyncReadExt + Unpin)) -> io::Result<String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut header_end = None;
    let mut content_length = 0usize;
    loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof"));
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
                return Ok(String::from_utf8_lossy(&buf).into_owned());
            }
        }
    }
}

async fn spawn_https_mock(
    server_cfg: Arc<rustls::ServerConfig>,
    hits: Arc<AtomicUsize>,
    handler: impl Fn(String) -> Vec<u8> + Send + Sync + 'static,
) -> (u16, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let acceptor = TlsAcceptor::from(server_cfg);
    let handler = Arc::new(handler);
    let handle = tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            let hits = hits.clone();
            let handler = handler.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let Ok(req) = read_http_request(&mut tls).await else {
                    return;
                };
                hits.fetch_add(1, Ordering::SeqCst);
                let resp = handler(req);
                if !resp.is_empty() {
                    let _ = tls.write_all(&resp).await;
                    let _ = tls.shutdown().await;
                }
            });
        }
    });
    (port, handle)
}

fn json_ok(status: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn unresolvable_api(host: &str, port: u16) -> Api {
    Api::new(ApiConfig::desktop(
        &format!("https://{host}:{port}"),
        Some("en-US".into()),
        false,
    ))
}

#[tokio::test]
async fn tier1_doh_grease_recovers_after_direct_failure_and_rejects_forged_cert() {
    let host = "recovery.invalid";
    let (roots, server_cfg) = make_tls_server(host);
    let hits = Arc::new(AtomicUsize::new(0));
    let (port, server) = spawn_https_mock(server_cfg, hits.clone(), |req| {
        assert!(req.to_ascii_lowercase().contains("x-client-version:"));
        if req.starts_with("GET /api/v1/users/me ") {
            json_ok("200 OK", r#"{"id":"u1","name":"Alice"}"#)
        } else if req.starts_with("POST /api/v1/auth/device/token ") {
            json_ok(
                "200 OK",
                r#"{"access_token":"tok","expires_in":3600,"refresh_token":"ref"}"#,
            )
        } else {
            json_ok("404 Not Found", "{}")
        }
    })
    .await;

    // 1. Valid CA in trust store: direct system DNS fails (.invalid), DoH/ECH GREASE recovers.
    let api = unresolvable_api(host, port);
    api.api_recovery().set_custom_roots(Some(roots));
    api.api_recovery().set_doh_override(Some(Arc::new(|_| {
        Box::pin(async {
            DohAnswer {
                addresses: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
                ech_config_list: None,
            }
        })
    })));
    api.api_recovery()
        .set_test_step_timeout(Some(Duration::from_secs(2)));

    let user = api.account("tok").await.unwrap();
    assert_eq!(user.id, "u1");
    assert_eq!(api.recovery_tier(), RecoveryTier::DohEch);

    // Pre-write failure allows POST recovery too.
    api.notify_network_changed();
    assert_eq!(api.recovery_tier(), RecoveryTier::Direct);
    let post: serde_json::Value = api
        .post_public(
            "/api/v1/auth/device/token",
            &serde_json::json!({"code":"1"}),
        )
        .await
        .unwrap();
    assert_eq!(post["access_token"], "tok");
    assert_eq!(api.recovery_tier(), RecoveryTier::DohEch);
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    // 2. Forged/untrusted certificate MUST be rejected strictly.
    let untrusted = unresolvable_api(host, port);
    untrusted
        .api_recovery()
        .set_doh_override(Some(Arc::new(|_| {
            Box::pin(async {
                DohAnswer {
                    addresses: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
                    ech_config_list: None,
                }
            })
        })));
    untrusted
        .api_recovery()
        .set_test_step_timeout(Some(Duration::from_secs(2)));
    let err = untrusted.account("tok").await.unwrap_err();
    assert!(err.is_transport(), "{err:?}");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        2,
        "forged cert must send no HTTP"
    );

    server.abort();
}

#[tokio::test]
async fn post_write_drop_does_not_replay_post_but_replays_get_and_sse() {
    let host = "postdrop.invalid";
    let (roots, server_cfg) = make_tls_server(host);
    let post_hits = Arc::new(AtomicUsize::new(0));
    let get_hits = Arc::new(AtomicUsize::new(0));
    let (port, server) = spawn_https_mock(server_cfg, Arc::new(AtomicUsize::new(0)), {
        let post_hits = post_hits.clone();
        let get_hits = get_hits.clone();
        move |req| {
            if req.starts_with("POST ") {
                post_hits.fetch_add(1, Ordering::SeqCst);
                // Drop connection after reading full POST body without sending response.
                Vec::new()
            } else if req.starts_with("GET /api/v1/users/me ") {
                let n = get_hits.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    Vec::new()
                } else {
                    json_ok("200 OK", r#"{"id":"u2","name":"Bob"}"#)
                }
            } else if req.starts_with("GET /api/v1/messages/unread-stream ") {
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\nevent: unread\ndata: {\"total\":3,\"ticket\":1}\n\n".to_vec()
            } else {
                json_ok("404 Not Found", "{}")
            }
        }
    })
    .await;

    let api = unresolvable_api(host, port);
    api.api_recovery().set_custom_roots(Some(roots));
    api.api_recovery().set_doh_override(Some(Arc::new(|_| {
        Box::pin(async {
            DohAnswer {
                addresses: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
                ech_config_list: None,
            }
        })
    })));
    api.api_recovery()
        .set_test_step_timeout(Some(Duration::from_secs(2)));
    // Promote directly to Tier 1 so POST completes TLS and writes its body.
    api.api_recovery().promote_manual_doh();

    let relay_dials = Arc::new(AtomicUsize::new(0));
    api.set_control_plane_relay(Some(Arc::new(CountingRelay {
        target_port: port,
        dials: relay_dials.clone(),
    })));

    let post_err = api
        .post_public::<serde_json::Value>(
            "/api/v1/auth/device/token",
            &serde_json::json!({"device_code":"abc"}),
        )
        .await
        .unwrap_err();
    assert!(post_err.is_transport(), "{post_err:?}");
    assert_eq!(
        post_hits.load(Ordering::SeqCst),
        1,
        "POST must not replay after body written"
    );
    assert_eq!(
        relay_dials.load(Ordering::SeqCst),
        0,
        "POST must not escalate to relay after body written"
    );

    // GET after response drop replays cleanly through Tier 2 relay and succeeds.
    let user = api.account("tok").await.unwrap();
    assert_eq!(user.id, "u2");
    assert_eq!(get_hits.load(Ordering::SeqCst), 2);
    assert_eq!(relay_dials.load(Ordering::SeqCst), 1);

    // SSE unread-stream works identically over the recovered hyper transport.
    let mut sse = api
        .open_unread_stream("tok", Duration::from_secs(3))
        .await
        .unwrap();
    assert_eq!(
        sse.next_item(Duration::from_secs(2)).await.unwrap(),
        Some(UnreadStreamItem::Unread(crate::sse::UnreadEvent {
            total: 3,
            ticket: 1
        }))
    );

    server.abort();
}

struct CountingRelay {
    target_port: u16,
    dials: Arc<AtomicUsize>,
}

impl ControlPlaneRelay for CountingRelay {
    fn dial_tcp<'a>(&'a self, _host: &'a str, _port: u16, timeout: Duration) -> RelayFuture<'a> {
        let port = self.target_port;
        let dials = self.dials.clone();
        Box::pin(async move {
            dials.fetch_add(1, Ordering::SeqCst);
            let stream = tokio::time::timeout(timeout, TcpStream::connect(("127.0.0.1", port)))
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "relay dial timeout"))??;
            let boxed: Box<dyn RelayStream> = Box::new(stream);
            Ok(boxed)
        })
    }
}

#[tokio::test]
async fn tier2_relay_recovers_all_control_plane_calls_with_e2e_tls_when_doh_is_dead() {
    let host = "relay-only.invalid";
    let (roots, server_cfg) = make_tls_server(host);
    let hits = Arc::new(AtomicUsize::new(0));
    let (port, server) = spawn_https_mock(server_cfg, hits.clone(), |req| {
        if req.starts_with("GET /api/v1/me/proxy-profile") {
            json_ok("200 OK", r#"{"schema_version":1,"revision":"r1","nodes":[]}"#)
        } else if req.starts_with("GET /api/v1/teams/team-1/route-dispatch") {
            json_ok(
                "200 OK",
                r#"{"schema_version":1,"generated_at":"2026-12-30T00:00:00Z","carrier":"ct","period":"day","ttl_seconds":300,"policy":{"min_dwell_seconds":60,"recovery_hysteresis_seconds":120,"handshake_timeout_ms":2000,"stall_window_seconds":10,"stall_min_bps":1000},"instances":[]}"#,
            )
        } else if req.starts_with("POST /api/v1/auth/device/refresh") {
            json_ok(
                "200 OK",
                r#"{"access_token":"new-tok","expires_in":3600,"refresh_token":"new-ref"}"#,
            )
        } else if req.starts_with("GET /api/v1/messages/unread-stream") {
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n: ping\n\n".to_vec()
        } else {
            json_ok("404 Not Found", "{}")
        }
    })
    .await;

    let api = unresolvable_api(host, port);
    api.api_recovery().set_custom_roots(Some(roots));
    api.api_recovery().set_disable_doh(true);
    api.api_recovery()
        .set_test_step_timeout(Some(Duration::from_secs(2)));
    let dials = Arc::new(AtomicUsize::new(0));
    api.set_control_plane_relay(Some(Arc::new(CountingRelay {
        target_port: port,
        dials: dials.clone(),
    })));

    let profile = api.proxy_profile("tok").await.unwrap();
    assert!(String::from_utf8_lossy(&profile).contains("\"revision\":\"r1\""));
    assert_eq!(api.recovery_tier(), RecoveryTier::BootstrapRelay);

    let dispatch = api
        .route_dispatch("tok", "team-1", None, None)
        .await
        .unwrap();
    assert_eq!(dispatch.schema_version, 1);

    let refreshed: serde_json::Value = api
        .post_public(
            "/api/v1/auth/device/refresh",
            &serde_json::json!({"refresh_token":"old"}),
        )
        .await
        .unwrap();
    assert_eq!(refreshed["access_token"], "new-tok");

    let mut stream = api
        .open_unread_stream("tok", Duration::from_secs(3))
        .await
        .unwrap();
    assert_eq!(
        stream.next_item(Duration::from_secs(2)).await.unwrap(),
        Some(UnreadStreamItem::Heartbeat)
    );
    assert_eq!(hits.load(Ordering::SeqCst), 4);
    assert_eq!(dials.load(Ordering::SeqCst), 4);

    // Relay with untrusted roots must still fail strict WebPKI verification.
    let untrusted = unresolvable_api(host, port);
    untrusted.api_recovery().set_disable_doh(true);
    untrusted.set_control_plane_relay(Some(Arc::new(CountingRelay {
        target_port: port,
        dials: Arc::new(AtomicUsize::new(0)),
    })));
    assert!(untrusted
        .proxy_profile("tok")
        .await
        .unwrap_err()
        .is_transport());

    server.abort();
}

#[tokio::test]
async fn virtual_blackhole_snapshot_blocks_non_loopback_doh_without_entering_tun() {
    let api = unresolvable_api("blackhole.invalid", 443);
    api.physical_policy()
        .set_test_snapshot(Some(PhysicalNetSnapshot {
            physical_default: None,
            default_route_is_virtual: true,
        }));
    api.api_recovery().set_doh_override(Some(Arc::new(|_| {
        Box::pin(async {
            DohAnswer {
                addresses: vec!["203.0.113.10".parse().unwrap()],
                ech_config_list: None,
            }
        })
    })));
    let err = api.account("tok").await.unwrap_err();
    assert!(err.is_transport(), "{err:?}");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("virtual TUN owns default route"),
        "unexpected error: {msg}"
    );
}
