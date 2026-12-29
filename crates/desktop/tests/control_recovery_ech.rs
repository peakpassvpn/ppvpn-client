//! End-to-end ECH interoperability test pairing `ppvpn-account`'s `ring` HPKE
//! client implementation with a real BoringSSL (`btls`) ECH server (#1084).

use std::sync::Arc;

use btls::asn1::Asn1Time;
use btls::bn::BigNum;
use btls::ec::{EcGroup, EcKey};
use btls::hash::MessageDigest;
use btls::nid::Nid;
use btls::pkey::{Id, PKey};
use btls::ssl::{NameType, SslAcceptor, SslMethod, SslStream};
use btls::x509::extension::SubjectAlternativeName;
use btls::x509::{X509NameBuilder, X509};
use rustls::pki_types::{CertificateDer, ServerName};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsConnector;

fn build_x25519_ech_config(config_id: u8, public_name: &str) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let key = PKey::generate(Id::X25519).unwrap();
    let mut priv_buf = [0u8; 32];
    let mut pub_buf = [0u8; 32];
    let priv_bytes = key.raw_private_key(&mut priv_buf).unwrap();
    let pub_bytes = key.raw_public_key(&mut pub_buf).unwrap();

    let mut contents = Vec::new();
    contents.push(config_id);
    contents.extend_from_slice(&0x0020u16.to_be_bytes()); // DHKEM(X25519, HKDF-SHA256)
    contents.extend_from_slice(&(pub_bytes.len() as u16).to_be_bytes());
    contents.extend_from_slice(pub_bytes);
    // Two suites: HKDF-SHA256 + AES-128-GCM and HKDF-SHA256 + ChaCha20-Poly1305.
    contents.extend_from_slice(&8u16.to_be_bytes());
    contents.extend_from_slice(&0x0001u16.to_be_bytes());
    contents.extend_from_slice(&0x0001u16.to_be_bytes());
    contents.extend_from_slice(&0x0001u16.to_be_bytes());
    contents.extend_from_slice(&0x0003u16.to_be_bytes());
    contents.push(32); // maximum_name_length
    contents.push(public_name.len() as u8);
    contents.extend_from_slice(public_name.as_bytes());
    contents.extend_from_slice(&0u16.to_be_bytes()); // extensions len

    let mut config = Vec::new();
    config.extend_from_slice(&0xfe0du16.to_be_bytes()); // RFC 9849 ECHConfig version
    config.extend_from_slice(&(contents.len() as u16).to_be_bytes());
    config.extend_from_slice(&contents);

    let mut list = Vec::new();
    list.extend_from_slice(&(config.len() as u16).to_be_bytes());
    list.extend_from_slice(&config);

    (config, list, priv_bytes.to_vec())
}

fn self_signed_for(hosts: &[&str]) -> (PKey<btls::pkey::Private>, X509, rustls::RootCertStore) {
    let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap();
    let pkey = PKey::from_ec_key(EcKey::generate(&group).unwrap()).unwrap();
    let mut name = X509NameBuilder::new().unwrap();
    name.append_entry_by_text("CN", hosts[0]).unwrap();
    let name = name.build();
    let mut builder = X509::builder().unwrap();
    builder.set_version(2).unwrap();
    let serial = BigNum::from_u32(1).unwrap().to_asn1_integer().unwrap();
    builder.set_serial_number(&serial).unwrap();
    builder.set_subject_name(&name).unwrap();
    builder.set_issuer_name(&name).unwrap();
    builder.set_pubkey(&pkey).unwrap();
    builder
        .set_not_before(&Asn1Time::days_from_now(0).unwrap())
        .unwrap();
    builder
        .set_not_after(&Asn1Time::days_from_now(1).unwrap())
        .unwrap();
    let mut san = SubjectAlternativeName::new();
    for host in hosts {
        san.dns(host);
    }
    let ext = san.build(&builder.x509v3_context(None, None)).unwrap();
    builder.append_extension(&ext).unwrap();
    builder.sign(&pkey, MessageDigest::sha256()).unwrap();
    let cert = builder.build();
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from(cert.to_der().unwrap()))
        .unwrap();
    (pkey, cert, roots)
}

fn install_ech_keys(
    acceptor: &mut btls::ssl::SslContextBuilder,
    ech_config: &[u8],
    priv_key: &[u8],
) {
    // `btls` keeps `SslEchKeys` private in 0.5.6, so call the BoringSSL C API directly in tests.
    unsafe {
        let hpke = btls_sys::EVP_HPKE_KEY_new();
        assert!(!hpke.is_null());
        assert_eq!(
            btls_sys::EVP_HPKE_KEY_init(
                hpke,
                btls_sys::EVP_hpke_x25519_hkdf_sha256(),
                priv_key.as_ptr(),
                priv_key.len(),
            ),
            1
        );
        let keys = btls_sys::SSL_ECH_KEYS_new();
        assert!(!keys.is_null());
        assert_eq!(
            btls_sys::SSL_ECH_KEYS_add(keys, 1, ech_config.as_ptr(), ech_config.len(), hpke),
            1
        );
        assert_eq!(btls_sys::SSL_CTX_set1_ech_keys(acceptor.as_ptr(), keys), 1);
        btls_sys::SSL_ECH_KEYS_free(keys);
        btls_sys::EVP_HPKE_KEY_free(hpke);
    }
}

#[tokio::test]
async fn ring_hpke_ech_completes_handshake_and_retries_once_on_boringssl_retry_configs() {
    let inner_host = "api.example.test";
    let public_name = "public.example.test";
    let (_stale_cfg, stale_list, _stale_priv) = build_x25519_ech_config(1, public_name);
    let (active_cfg, active_list, active_priv) = build_x25519_ech_config(2, public_name);

    let (pkey, cert, roots) = self_signed_for(&[inner_host, public_name]);
    let mut acceptor = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls()).unwrap();
    acceptor.set_private_key(&pkey).unwrap();
    acceptor.set_certificate(&cert).unwrap();
    acceptor.set_alpn_select_callback(|_, _| Ok(b"http/1.1"));
    install_ech_keys(&mut acceptor, &active_cfg, &active_priv);
    let acceptor = Arc::new(acceptor.build());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let mut results = Vec::new();
        for _ in 0..2 {
            let (tcp, _) = listener.accept().await.unwrap();
            let acceptor = acceptor.clone();
            let std_tcp = tcp.into_std().unwrap();
            std_tcp.set_nonblocking(false).unwrap();
            let res = tokio::task::spawn_blocking(move || {
                let ssl = btls::ssl::Ssl::new(acceptor.context()).unwrap();
                let mut stream = SslStream::new(ssl, std_tcp).unwrap();
                match stream.accept() {
                    Ok(()) => {
                        let accepted = stream.ssl().ech_accepted();
                        let sni = stream
                            .ssl()
                            .servername(NameType::HOST_NAME)
                            .map(str::to_owned);
                        let mut req = [0u8; 4];
                        if std::io::Read::read_exact(&mut stream, &mut req).is_ok() {
                            let _ = std::io::Write::write_all(&mut stream, b"PONG");
                            Some((accepted, sni, Some(req)))
                        } else {
                            Some((accepted, sni, None))
                        }
                    }
                    Err(_) => None,
                }
            })
            .await
            .unwrap();
            results.push(res);
        }
        results
    });

    // 1. Stale config triggers RFC 9849 retry_configs from BoringSSL.
    let stale_tls =
        ppvpn_account::internal::build_ech_client_config(&stale_list, roots.clone()).unwrap();
    let tcp1 = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let err = TlsConnector::from(Arc::new(stale_tls))
        .connect(ServerName::try_from(inner_host.to_string()).unwrap(), tcp1)
        .await
        .unwrap_err();
    let retry_list = ppvpn_account::internal::extract_ech_retry_configs(&err)
        .expect("BoringSSL must return ECH retry_configs");
    assert_eq!(retry_list, active_list);

    // 2. Retry once with returned retry_configs: ECH accepted with inner SNI.
    let active_tls = ppvpn_account::internal::build_ech_client_config(&retry_list, roots).unwrap();
    let tcp2 = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut tls2 = TlsConnector::from(Arc::new(active_tls))
        .connect(ServerName::try_from(inner_host.to_string()).unwrap(), tcp2)
        .await
        .expect("ECH handshake with retry_configs must succeed");
    tls2.write_all(b"PING").await.unwrap();
    let mut buf = [0u8; 4];
    tls2.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"PONG");

    let observed = server.await.unwrap();
    assert_eq!(
        observed[0],
        Some((false, Some(public_name.to_string()), None))
    );
    assert_eq!(
        observed[1],
        Some((true, Some(inner_host.to_string()), Some(*b"PING")))
    );
}
