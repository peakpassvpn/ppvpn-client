//! Kill Switch traffic policy: allowlisted LAN/private/link-local/multicast
//! prefixes (carving out the TUN's own subnets) and candidate ingress
//! endpoints extracted from a proxy profile.
//!
//! Kept consistent with `crates/core/src/translate/tun.rs`:
//! - `TUN_PREFIXES` (`10.60.159.88/30`, `fde2:ec40:9312:c7fd::/126`) are
//!   explicitly excluded from physical LAN allow rules and blocked toward
//!   physical interfaces.
//! - `TUN_ROUTE_EXCLUDED` and `TUN_ROUTE_EXCLUDED_PRIVATE` remain allowed
//!   (except unmanaged DNS ports 53/853, which are blocked for non-service
//!   processes on non-TUN interfaces).

use serde_json::Value;
use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// The tunnel's own IPv4 subnet (`crates/core/src/translate/tun.rs`).
pub const TUN_V4_PREFIX: &str = "10.60.159.88/30";
/// The tunnel's own IPv6 subnet (`crates/core/src/translate/tun.rs`).
pub const TUN_V6_PREFIX: &str = "fde2:ec40:9312:c7fd::/126";

pub const TUN_PREFIXES: &[&str] = &[TUN_V4_PREFIX, TUN_V6_PREFIX];

/// Multicast, broadcast, and link-local prefixes excluded from the desktop TUN
/// (`TUN_ROUTE_EXCLUDED` in `crates/core/src/translate/tun.rs`).
const LAN_BASE_PREFIXES: &[&str] = &[
    "224.0.0.0/4",
    "255.255.255.255/32",
    "169.254.0.0/16",
    "fe80::/10",
    "ff00::/8",
];

/// Private / LAN prefixes excluded from the desktop TUN
/// (`TUN_ROUTE_EXCLUDED_PRIVATE` in `crates/core/src/translate/tun.rs`).
const LAN_PRIVATE_PREFIXES: &[&str] = &[
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "100.64.0.0/10",
    "fc00::/7",
];

/// One candidate proxy ingress endpoint (IP literal + port) that remains
/// reachable while Kill Switch is armed so the client's entrance probes and
/// handshakes cannot deadlock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IngressEndpoint {
    pub ip: IpAddr,
    pub port: u16,
}

/// Complete desired firewall policy while Kill Switch is armed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KillSwitchPolicy {
    /// Active TUN interface name while `ppvpn-core` is running (e.g. `utun5`
    /// on macOS, `PPVPN` on Windows); `None` during startup, reconnect gaps,
    /// or blocked failure states.
    pub tun_interface: Option<String>,
    /// Sorted, deduplicated candidate ingress endpoints from the profile.
    pub ingresses: Vec<IngressEndpoint>,
}

impl KillSwitchPolicy {
    pub fn from_profile(profile: &Value, tun_interface: Option<String>) -> Self {
        Self {
            tun_interface,
            ingresses: extract_ingresses(profile),
        }
    }
}

/// An IPv4 CIDR prefix `(network_addr, prefix_len)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Ipv4Cidr {
    pub addr: Ipv4Addr,
    pub prefix_len: u8,
}

impl Ipv4Cidr {
    #[cfg_attr(not(any(windows, test)), allow(dead_code))]
    pub fn mask_u32(self) -> u32 {
        if self.prefix_len == 0 {
            0
        } else {
            u32::MAX << (32 - u32::from(self.prefix_len))
        }
    }

    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    pub fn format_cidr(self) -> String {
        format!("{}/{}", self.addr, self.prefix_len)
    }
}

/// An IPv6 CIDR prefix `(network_addr, prefix_len)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Ipv6Cidr {
    pub addr: Ipv6Addr,
    pub prefix_len: u8,
}

impl Ipv6Cidr {
    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    pub fn format_cidr(self) -> String {
        format!("{}/{}", self.addr, self.prefix_len)
    }
}

/// Validates a TUN interface name before interpolation into platform firewall
/// rules or OS queries.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
pub fn is_valid_tun_interface(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// Extracts all valid candidate ingress `(ip, port)` endpoints from a profile
/// JSON value, sorted and deduplicated. Ignores unspecified, loopback, and
/// tunnel-subnet addresses as well as port 0.
pub fn extract_ingresses(profile: &Value) -> Vec<IngressEndpoint> {
    let mut set = BTreeSet::new();
    let Some(nodes) = profile.get("nodes").and_then(Value::as_array) else {
        return Vec::new();
    };
    for node in nodes {
        let Some(ingresses) = node.get("ingresses").and_then(Value::as_array) else {
            continue;
        };
        for ingress in ingresses {
            let Some(endpoint) = ingress.get("endpoint") else {
                continue;
            };
            let Some(raw_ip) = endpoint.get("ip").and_then(Value::as_str) else {
                continue;
            };
            let Some(port) = endpoint
                .get("port")
                .and_then(Value::as_u64)
                .and_then(|p| u16::try_from(p).ok())
                .filter(|&p| p > 0)
            else {
                continue;
            };
            let Ok(parsed) = raw_ip.trim().parse::<IpAddr>() else {
                continue;
            };
            let ip = match parsed {
                IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                    Some(v4) => IpAddr::V4(v4),
                    None => IpAddr::V6(v6),
                },
                IpAddr::V4(v4) => IpAddr::V4(v4),
            };
            if ip.is_unspecified() || ip.is_loopback() || is_in_tunnel(ip) {
                continue;
            }
            set.insert(IngressEndpoint { ip, port });
        }
    }
    set.into_iter().collect()
}

/// Returns the sorted union of two ingress endpoint slices.
pub fn merge_ingresses(a: &[IngressEndpoint], b: &[IngressEndpoint]) -> Vec<IngressEndpoint> {
    a.iter()
        .chain(b.iter())
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Whether `ip` falls inside `TUN_PREFIXES`.
pub fn is_in_tunnel(ip: IpAddr) -> bool {
    TUN_PREFIXES
        .iter()
        .any(|prefix| prefix_contains(prefix, ip))
}

/// IPv4 LAN/private/link-local/multicast/broadcast prefixes with
/// [`TUN_V4_PREFIX`] carved out.
pub fn lan_v4_prefixes() -> Vec<Ipv4Cidr> {
    let mut out = Vec::new();
    for raw in LAN_BASE_PREFIXES.iter().chain(LAN_PRIVATE_PREFIXES.iter()) {
        if raw.contains(':') {
            continue;
        }
        for ((net, v6), bits) in carve_prefix(raw, TUN_PREFIXES) {
            if !v6 {
                out.push(Ipv4Cidr {
                    addr: Ipv4Addr::from(net as u32),
                    prefix_len: bits as u8,
                });
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// IPv6 LAN/private/link-local/multicast prefixes with [`TUN_V6_PREFIX`]
/// carved out.
pub fn lan_v6_prefixes() -> Vec<Ipv6Cidr> {
    let mut out = Vec::new();
    for raw in LAN_BASE_PREFIXES.iter().chain(LAN_PRIVATE_PREFIXES.iter()) {
        if !raw.contains(':') {
            continue;
        }
        for ((net, v6), bits) in carve_prefix(raw, TUN_PREFIXES) {
            if v6 {
                out.push(Ipv6Cidr {
                    addr: Ipv6Addr::from(net),
                    prefix_len: bits as u8,
                });
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub fn tun_v4_cidr() -> Ipv4Cidr {
    let ((net, _), bits) = parse_prefix(TUN_V4_PREFIX);
    Ipv4Cidr {
        addr: Ipv4Addr::from(net as u32),
        prefix_len: bits as u8,
    }
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub fn tun_v6_cidr() -> Ipv6Cidr {
    let ((net, _), bits) = parse_prefix(TUN_V6_PREFIX);
    Ipv6Cidr {
        addr: Ipv6Addr::from(net),
        prefix_len: bits as u8,
    }
}

type Prefix = ((u128, bool), u32);

fn parse_prefix(prefix: &str) -> Prefix {
    let (net, bits) = prefix.split_once('/').expect("valid CIDR prefix");
    let bits: u32 = bits.parse().expect("valid CIDR bits");
    match net.parse::<IpAddr>().expect("valid CIDR ip") {
        IpAddr::V4(net) => ((u128::from(u32::from(net)), false), bits),
        IpAddr::V6(net) => ((u128::from(net), true), bits),
    }
}

fn carve_prefix(prefix: &str, holes: &[&str]) -> Vec<Prefix> {
    let mut parts = vec![parse_prefix(prefix)];
    for hole in holes {
        let hole = parse_prefix(hole);
        parts = parts
            .into_iter()
            .flat_map(|part| split_around(part, hole))
            .collect();
    }
    parts
}

fn split_around(part: Prefix, hole: Prefix) -> Vec<Prefix> {
    let ((net, v6), bits) = part;
    let ((hole_net, hole_v6), hole_bits) = hole;
    let width = if v6 { 128 } else { 32 };
    let mask = |b: u32| -> u128 {
        if b == 0 {
            0
        } else {
            (u128::MAX << (128 - b)) >> (128 - width)
        }
    };
    if v6 != hole_v6 || hole_bits < bits || hole_net & mask(bits) != net {
        return vec![part];
    }
    let mut out = Vec::new();
    let mut current = net;
    for b in bits..hole_bits {
        let bit = 1u128 << (width - b - 1);
        let toward = hole_net & bit;
        out.push(((current | (bit ^ toward), v6), b + 1));
        current |= toward;
    }
    out
}

fn prefix_contains(prefix: &str, ip: IpAddr) -> bool {
    let (net, bits) = prefix.split_once('/').expect("valid CIDR prefix");
    let bits: u32 = bits.parse().expect("valid CIDR bits");
    match (net.parse::<IpAddr>().expect("valid CIDR ip"), ip) {
        (IpAddr::V4(net), IpAddr::V4(ip)) => {
            let mask = u32::MAX.checked_shl(32 - bits).unwrap_or(0);
            u32::from(net) & mask == u32::from(ip) & mask
        }
        (IpAddr::V6(net), IpAddr::V6(ip)) => {
            let mask = u128::MAX.checked_shl(128 - bits).unwrap_or(0);
            u128::from(net) & mask == u128::from(ip) & mask
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn any_v4_contains(cidrs: &[Ipv4Cidr], ip: Ipv4Addr) -> bool {
        cidrs
            .iter()
            .any(|cidr| prefix_contains(&cidr.format_cidr(), IpAddr::V4(ip)))
    }

    fn any_v6_contains(cidrs: &[Ipv6Cidr], ip: Ipv6Addr) -> bool {
        cidrs
            .iter()
            .any(|cidr| prefix_contains(&cidr.format_cidr(), IpAddr::V6(ip)))
    }

    #[test]
    fn lan_prefixes_allow_private_and_link_local_while_excluding_tun_subnets() {
        let v4 = lan_v4_prefixes();
        let v6 = lan_v6_prefixes();

        // Standard LAN / private / link-local / multicast / broadcast allowed.
        for allowed in [
            "10.0.0.1",
            "10.60.159.87",
            "10.60.159.92",
            "172.16.0.1",
            "192.168.1.1",
            "100.64.0.1",
            "169.254.1.1",
            "224.0.0.251",
            "255.255.255.255",
        ] {
            let ip: Ipv4Addr = allowed.parse().unwrap();
            assert!(any_v4_contains(&v4, ip), "{allowed} should be allowed");
        }
        for allowed in ["fc00::1", "fd12:3456::1", "fe80::1", "ff02::fb"] {
            let ip: Ipv6Addr = allowed.parse().unwrap();
            assert!(any_v6_contains(&v6, ip), "{allowed} should be allowed");
        }

        // TUN's own subnets must NEVER be covered by the carved LAN allowlist.
        for tun_ip in [
            "10.60.159.88",
            "10.60.159.89",
            "10.60.159.90",
            "10.60.159.91",
        ] {
            let ip: Ipv4Addr = tun_ip.parse().unwrap();
            assert!(!any_v4_contains(&v4, ip), "{tun_ip} must be carved out");
        }
        for tun_ip in [
            "fde2:ec40:9312:c7fd::",
            "fde2:ec40:9312:c7fd::1",
            "fde2:ec40:9312:c7fd::2",
            "fde2:ec40:9312:c7fd::3",
        ] {
            let ip: Ipv6Addr = tun_ip.parse().unwrap();
            assert!(!any_v6_contains(&v6, ip), "{tun_ip} must be carved out");
        }

        // Public addresses must never be in the LAN allowlist.
        for public in ["1.1.1.1", "8.8.8.8", "93.184.216.34"] {
            let ip: Ipv4Addr = public.parse().unwrap();
            assert!(!any_v4_contains(&v4, ip), "{public} must not be allowed");
        }
        for public in ["2606:4700:4700::1111", "2001:4860:4860::8888"] {
            let ip: Ipv6Addr = public.parse().unwrap();
            assert!(!any_v6_contains(&v6, ip), "{public} must not be allowed");
        }
    }

    #[test]
    fn extract_ingresses_filters_invalid_and_deduplicates() {
        let profile = json!({
            "nodes": [
                {
                    "id": "hk1",
                    "ingresses": [
                        { "endpoint": { "ip": "203.0.113.10", "port": 443 } },
                        { "endpoint": { "ip": "203.0.113.10", "port": 443 } },
                        { "endpoint": { "ip": "2001:db8::20", "port": 8443 } },
                        { "endpoint": { "ip": "::ffff:198.51.100.5", "port": 443 } },
                        { "endpoint": { "ip": "127.0.0.1", "port": 443 } },
                        { "endpoint": { "ip": "0.0.0.0", "port": 443 } },
                        { "endpoint": { "ip": "10.60.159.89", "port": 443 } },
                        { "endpoint": { "ip": "203.0.113.11", "port": 0 } },
                        { "endpoint": { "ip": "not-an-ip", "port": 443 } }
                    ]
                }
            ]
        });
        let got = extract_ingresses(&profile);
        assert_eq!(
            got,
            vec![
                IngressEndpoint {
                    ip: "198.51.100.5".parse().unwrap(),
                    port: 443
                },
                IngressEndpoint {
                    ip: "203.0.113.10".parse().unwrap(),
                    port: 443
                },
                IngressEndpoint {
                    ip: "2001:db8::20".parse().unwrap(),
                    port: 8443
                },
            ]
        );
    }

    #[test]
    fn validate_tun_interface_rejects_injection_characters() {
        assert!(is_valid_tun_interface("utun5"));
        assert!(is_valid_tun_interface("PPVPN"));
        assert!(is_valid_tun_interface("ppvpn0"));
        assert!(!is_valid_tun_interface(""));
        assert!(!is_valid_tun_interface("utun5; block all"));
        assert!(!is_valid_tun_interface("utun5\npass all"));
        assert!(!is_valid_tun_interface("utun5/bad"));
    }
}
