//! IP-addressed RFC 8484 DoH resolver extracting `A`, `AAAA`, and `HTTPS`
//! (Type 65) `ECHConfigList` parameters over physically bound sockets (#1084).
//!
//! Nothing resolved here is persisted to disk so backend DNS routing stays
//! dynamic across network changes and recovery attempts.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use hickory_proto::op::{Message, MessageType, OpCode, Query, ResponseCode};
use hickory_proto::rr::rdata::svcb::{SvcParamKey, SvcParamValue};
use hickory_proto::rr::{Name, RData, RecordType};
use http_body_util::{BodyExt as _, Empty};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use tokio_rustls::TlsConnector;

use crate::hpke_ring;
use crate::physical_net::{connect_tcp_physical, PhysicalBindPolicy};
use crate::reachability::{DohResolver, DOH_RESOLVERS};

/// Result of querying `A`, `AAAA`, and `HTTPS` (Type 65) records via DoH.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DohAnswer {
    pub(crate) addresses: Vec<IpAddr>,
    pub(crate) ech_config_list: Option<Vec<u8>>,
}

/// Resolves `host` concurrently against [`DOH_RESOLVERS`] (or a test-supplied
/// override) using physically bound TCP/TLS sockets so DoH itself never loops
/// into the client's virtual TUN.
pub(crate) async fn resolve_doh_with_ech(
    host: &str,
    resolvers: &[DohResolver],
    roots: &rustls::RootCertStore,
    policy: &PhysicalBindPolicy,
    timeout: Duration,
) -> DohAnswer {
    let Ok(tls_cfg) = hpke_ring::tls_config_standard(roots.clone()).map(Arc::new) else {
        return DohAnswer::default();
    };
    let mut set = tokio::task::JoinSet::new();
    for resolver in resolvers {
        let host = host.to_string();
        let url = resolver.url;
        let tls_cfg = tls_cfg.clone();
        let policy = policy.clone();
        set.spawn(async move { query_resolver(url, &host, tls_cfg, &policy, timeout).await });
    }
    let mut out = DohAnswer::default();
    while let Some(joined) = set.join_next().await {
        let Ok(answer) = joined else {
            continue;
        };
        for ip in answer.addresses {
            if !out.addresses.contains(&ip) {
                out.addresses.push(ip);
            }
        }
        if out.ech_config_list.is_none() && answer.ech_config_list.is_some() {
            out.ech_config_list = answer.ech_config_list;
        }
    }
    out
}

async fn query_resolver(
    resolver_url: &str,
    host: &str,
    tls_cfg: Arc<rustls::ClientConfig>,
    policy: &PhysicalBindPolicy,
    timeout: Duration,
) -> DohAnswer {
    let (a, aaaa, https) = tokio::join!(
        doh_query_physical(resolver_url, host, RecordType::A, &tls_cfg, policy, timeout),
        doh_query_physical(
            resolver_url,
            host,
            RecordType::AAAA,
            &tls_cfg,
            policy,
            timeout
        ),
        doh_query_physical(
            resolver_url,
            host,
            RecordType::HTTPS,
            &tls_cfg,
            policy,
            timeout
        ),
    );
    let mut out = DohAnswer::default();
    for msg in [a, aaaa].into_iter().flatten() {
        for ip in extract_addresses(&msg) {
            if !out.addresses.contains(&ip) {
                out.addresses.push(ip);
            }
        }
    }
    if let Ok(msg) = https {
        let (ech, hints) = extract_https_params(&msg);
        out.ech_config_list = ech;
        if out.addresses.is_empty() {
            for ip in hints {
                if !out.addresses.contains(&ip) {
                    out.addresses.push(ip);
                }
            }
        }
    }
    out
}

pub(crate) fn extract_addresses(answer: &Message) -> Vec<IpAddr> {
    answer
        .answers
        .iter()
        .filter_map(|record| match &record.data {
            RData::A(a) => Some(IpAddr::V4(a.0)),
            RData::AAAA(aaaa) => Some(IpAddr::V6(aaaa.0)),
            _ => None,
        })
        .collect()
}

pub(crate) fn extract_https_params(answer: &Message) -> (Option<Vec<u8>>, Vec<IpAddr>) {
    let mut ech_config_list = None;
    let mut hints = Vec::new();
    let mut records: Vec<_> = answer
        .answers
        .iter()
        .filter_map(|record| match &record.data {
            RData::HTTPS(https) if https.svc_priority > 0 => Some(https),
            _ => None,
        })
        .collect();
    records.sort_by_key(|https| https.svc_priority);
    for https in records {
        for (key, value) in &https.svc_params {
            match (key, value) {
                (SvcParamKey::EchConfigList, SvcParamValue::EchConfigList(list))
                    if ech_config_list.is_none() && !list.0.is_empty() =>
                {
                    ech_config_list = Some(list.0.clone());
                }
                (SvcParamKey::Ipv4Hint, SvcParamValue::Ipv4Hint(list)) => {
                    for ip in &list.0 {
                        let addr = IpAddr::V4(ip.0);
                        if !hints.contains(&addr) {
                            hints.push(addr);
                        }
                    }
                }
                (SvcParamKey::Ipv6Hint, SvcParamValue::Ipv6Hint(list)) => {
                    for ip in &list.0 {
                        let addr = IpAddr::V6(ip.0);
                        if !hints.contains(&addr) {
                            hints.push(addr);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    (ech_config_list, hints)
}

async fn doh_query_physical(
    resolver_url: &str,
    host: &str,
    record_type: RecordType,
    tls_cfg: &Arc<rustls::ClientConfig>,
    policy: &PhysicalBindPolicy,
    timeout: Duration,
) -> Result<Message, String> {
    let parsed = reqwest::Url::parse(resolver_url).map_err(|e| format!("bad DoH URL: {e}"))?;
    let resolver_host = parsed
        .host_str()
        .ok_or_else(|| "DoH URL missing host".to_string())?
        .trim_matches(['[', ']']);
    let resolver_ip: IpAddr = resolver_host
        .parse()
        .map_err(|_| "DoH resolver must be addressed by IP".to_string())?;
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| "DoH URL missing port".to_string())?;
    let wire = build_dns_query(host, record_type)?;
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(wire);
    let path_and_query = format!("{}?dns={encoded}", parsed.path());

    let deadline = tokio::time::Instant::now() + timeout;
    let tcp = connect_tcp_physical(SocketAddr::new(resolver_ip, port), timeout, policy)
        .await
        .map_err(|e| format!("DoH connect: {e}"))?;
    let server_name = rustls::pki_types::ServerName::try_from(resolver_host.to_string())
        .map_err(|_| "bad DoH server name".to_string())?;
    let connector = TlsConnector::from(tls_cfg.clone());
    let tls = tokio::time::timeout_at(deadline, connector.connect(server_name, tcp))
        .await
        .map_err(|_| "DoH TLS timed out".to_string())?
        .map_err(|e| format!("DoH TLS: {e}"))?;

    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
        .await
        .map_err(|e| format!("DoH HTTP handshake: {e}"))?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let host_header = if parsed.port().is_some() {
        format!("{resolver_host}:{port}")
    } else {
        resolver_host.to_string()
    };
    let req = hyper::Request::builder()
        .method(http::Method::GET)
        .uri(&path_and_query)
        .header(http::header::HOST, host_header)
        .header(http::header::ACCEPT, "application/dns-message")
        .header(http::header::CONNECTION, "close")
        .body(Empty::<Bytes>::new())
        .map_err(|e| format!("DoH request build: {e}"))?;
    let resp = tokio::time::timeout_at(deadline, sender.send_request(req))
        .await
        .map_err(|_| "DoH request timed out".to_string())?
        .map_err(|e| format!("DoH request failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("DoH HTTP {}", resp.status().as_u16()));
    }
    let body = tokio::time::timeout_at(deadline, resp.into_body().collect())
        .await
        .map_err(|_| "DoH body timed out".to_string())?
        .map_err(|e| format!("DoH body failed: {e}"))?
        .to_bytes();
    parse_dns_answer(&body)
}

pub(crate) fn build_dns_query(host: &str, record_type: RecordType) -> Result<Vec<u8>, String> {
    let name = Name::from_ascii(format!("{}.", host.trim_end_matches('.')))
        .map_err(|e| format!("bad name: {e:?}"))?;
    // ID 0 as required by RFC 8484 GET queries.
    let mut query = Message::new(0, MessageType::Query, OpCode::Query);
    query.metadata.recursion_desired = true;
    query.add_query(Query::query(name, record_type));
    query.to_vec().map_err(|e| format!("{e:?}"))
}

pub(crate) fn parse_dns_answer(body: &[u8]) -> Result<Message, String> {
    let answer = Message::from_vec(body).map_err(|e| format!("bad answer: {e:?}"))?;
    if answer.metadata.response_code != ResponseCode::NoError {
        return Err(format!("{:?}", answer.metadata.response_code));
    }
    Ok(answer)
}

pub(crate) fn default_resolvers() -> &'static [DohResolver] {
    DOH_RESOLVERS
}

#[cfg(test)]
mod tests {
    use super::*;
    use hickory_proto::rr::rdata::svcb::{EchConfigList, IpHint, SVCB};
    use hickory_proto::rr::rdata::HTTPS;
    use hickory_proto::rr::{DNSClass, Record};
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn extracts_ech_config_list_and_hints_from_https_rr_in_priority_order() {
        let name = Name::from_ascii("api.example.com.").unwrap();
        let mut msg = Message::new(0, MessageType::Response, OpCode::Query);
        let low_pri = HTTPS(SVCB::new(
            2,
            Name::root(),
            vec![(
                SvcParamKey::EchConfigList,
                SvcParamValue::EchConfigList(EchConfigList(vec![9, 9])),
            )],
        ));
        let high_pri = HTTPS(SVCB::new(
            1,
            Name::root(),
            vec![
                (
                    SvcParamKey::Ipv4Hint,
                    SvcParamValue::Ipv4Hint(IpHint(vec![Ipv4Addr::new(198, 51, 100, 10).into()])),
                ),
                (
                    SvcParamKey::EchConfigList,
                    SvcParamValue::EchConfigList(EchConfigList(vec![1, 2, 3, 4])),
                ),
                (
                    SvcParamKey::Ipv6Hint,
                    SvcParamValue::Ipv6Hint(IpHint(vec![Ipv6Addr::LOCALHOST.into()])),
                ),
            ],
        ));
        msg.add_answer(Record::from_rdata(name.clone(), 60, RData::HTTPS(low_pri)));
        msg.add_answer(Record::from_rdata(name, 60, RData::HTTPS(high_pri)));
        msg.answers
            .iter_mut()
            .for_each(|r| r.dns_class = DNSClass::IN);

        let wire = msg.to_vec().unwrap();
        let decoded = parse_dns_answer(&wire).unwrap();
        let (ech, hints) = extract_https_params(&decoded);
        assert_eq!(ech.as_deref(), Some(&[1, 2, 3, 4][..]));
        assert_eq!(
            hints,
            vec![
                IpAddr::V4(Ipv4Addr::new(198, 51, 100, 10)),
                IpAddr::V6(Ipv6Addr::LOCALHOST),
            ]
        );
    }

    #[test]
    fn https_rr_without_ech_returns_none() {
        let name = Name::from_ascii("api.example.com.").unwrap();
        let mut msg = Message::new(0, MessageType::Response, OpCode::Query);
        let svcb = HTTPS(SVCB::new(1, Name::root(), Vec::new()));
        msg.add_answer(Record::from_rdata(name, 60, RData::HTTPS(svcb)));
        let (ech, hints) = extract_https_params(&msg);
        assert_eq!(ech, None);
        assert!(hints.is_empty());
    }
}
