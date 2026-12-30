//! Strict public HTTPS origin validation and pure-`std` RFC 3339 timestamp
//! helpers for offline connection bootstrap codes (`ppvpn://bootstrap`, #1098).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use reqwest::Url;

use super::{BootstrapError, ED25519_KEY_LEN, MAX_ORIGIN_LEN};

/// Decodes a 32-byte Ed25519 public key or private seed from 64-char hex or
/// 43-char base64url-nopad.
pub fn decode_ed25519_key_32(raw: &str) -> Result<[u8; ED25519_KEY_LEN], BootstrapError> {
    let trimmed = raw.trim();
    if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut out = [0u8; ED25519_KEY_LEN];
        for (i, slot) in out.iter_mut().enumerate() {
            let hi = hex_nibble(trimmed.as_bytes()[i * 2])
                .ok_or(BootstrapError::InvalidPayload("invalid hex key"))?;
            let lo = hex_nibble(trimmed.as_bytes()[i * 2 + 1])
                .ok_or(BootstrapError::InvalidPayload("invalid hex key"))?;
            *slot = (hi << 4) | lo;
        }
        return Ok(out);
    }
    if trimmed.len() == 43 {
        let decoded = URL_SAFE_NO_PAD
            .decode(trimmed)
            .map_err(|_| BootstrapError::InvalidPayload("invalid base64url key"))?;
        let arr: [u8; ED25519_KEY_LEN] = decoded
            .try_into()
            .map_err(|_| BootstrapError::InvalidPayload("key must decode to 32 bytes"))?;
        return Ok(arr);
    }
    Err(BootstrapError::InvalidPayload(
        "Ed25519 key must be 64 hex chars or 43 base64url-nopad chars",
    ))
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn encode_hex_32(bytes: &[u8; ED25519_KEY_LEN]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn encode_base64url_32(bytes: &[u8; ED25519_KEY_LEN]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Validates a strict public HTTPS origin (`https://<host>[:port]`) with zero
/// path, query, fragment, userinfo, loopback, private, link-local, or reserved IPs.
pub fn validate_bootstrap_origin(raw: &str) -> Result<String, BootstrapError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_ORIGIN_LEN {
        return Err(BootstrapError::InvalidOrigin("origin length is invalid"));
    }
    if trimmed
        .bytes()
        .any(|b| b <= b' ' || b == b'\\' || b == b'?' || b == b'#' || b == b'@')
    {
        return Err(BootstrapError::InvalidOrigin(
            "origin must not contain credentials, query, fragment, or whitespace",
        ));
    }
    let Some((scheme, after_scheme)) = trimmed.split_once("://") else {
        return Err(BootstrapError::InvalidOrigin(
            "origin must include https:// scheme",
        ));
    };
    if !scheme.eq_ignore_ascii_case("https") {
        return Err(BootstrapError::InvalidOrigin("origin must use https://"));
    }
    // Check raw path before Url::parse collapses `/a/..` dot segments.
    let authority = after_scheme.strip_suffix('/').unwrap_or(after_scheme);
    if authority.is_empty() || authority.contains('/') || authority.ends_with(':') {
        return Err(BootstrapError::InvalidOrigin(
            "origin must not include a URL path",
        ));
    }

    let url = Url::parse(trimmed).map_err(|_| BootstrapError::InvalidOrigin("invalid URL"))?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err(BootstrapError::InvalidOrigin(
            "origin must be a bare https:// host",
        ));
    }
    if let Some(port) = url.port() {
        if port == 0 {
            return Err(BootstrapError::InvalidOrigin("port 0 is invalid"));
        }
    }

    let host_raw = url
        .host_str()
        .ok_or(BootstrapError::InvalidOrigin("missing host"))?;
    let canonical_host =
        if let Some(v6_inner) = host_raw.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            let ipv6: Ipv6Addr = v6_inner
                .parse()
                .map_err(|_| BootstrapError::InvalidOrigin("invalid IPv6 host"))?;
            if !is_public_ipv6(ipv6) {
                return Err(BootstrapError::InvalidOrigin(
                    "loopback, private, or reserved IPv6 literal is not allowed",
                ));
            }
            format!("[{ipv6}]")
        } else if let Ok(ipv4) = host_raw.parse::<Ipv4Addr>() {
            if !is_public_ipv4(ipv4) {
                return Err(BootstrapError::InvalidOrigin(
                    "loopback, private, or reserved IPv4 literal is not allowed",
                ));
            }
            ipv4.to_string()
        } else {
            validate_public_domain(host_raw)?;
            host_raw.to_ascii_lowercase()
        };

    Ok(match url.port() {
        None | Some(443) => format!("https://{canonical_host}"),
        Some(port) => format!("https://{canonical_host}:{port}"),
    })
}

fn validate_public_domain(domain: &str) -> Result<(), BootstrapError> {
    let clean = domain.trim_end_matches('.');
    if clean.is_empty() {
        return Err(BootstrapError::InvalidOrigin("empty domain"));
    }
    if clean.parse::<IpAddr>().is_ok() {
        return Err(BootstrapError::InvalidOrigin("malformed IP host"));
    }
    let lower = clean.to_ascii_lowercase();
    if lower == "localhost"
        || lower.ends_with(".localhost")
        || lower == "local"
        || lower.ends_with(".local")
        || !lower.contains('.')
    {
        return Err(BootstrapError::InvalidOrigin(
            "localhost or single-label local hostname is not allowed",
        ));
    }
    for label in lower.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(BootstrapError::InvalidOrigin("invalid DNS hostname label"));
        }
    }
    Ok(())
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    if ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_unspecified()
        || ip.is_documentation()
    {
        return false;
    }
    // 0.0.0.0/8 ("this network"), 100.64.0.0/10 (CGNAT), 192.0.0.0/24 (IETF),
    // 198.18.0.0/15 (benchmarking / TUN subnet), 240.0.0.0/4 (reserved).
    if octets[0] == 0
        || (octets[0] == 100 && (octets[1] & 0xc0) == 64)
        || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
        || (octets[0] == 198 && (octets[1] & 0xfe) == 18)
        || octets[0] >= 240
    {
        return false;
    }
    true
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_ipv4(v4);
    }
    let seg = ip.segments();
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() || ip.is_unicast_link_local() {
        return false;
    }
    // fc00::/7 (unique local), 2001:db8::/32 (documentation), 64:ff9b::/96 (NAT64 with private v4).
    if (seg[0] & 0xfe00) == 0xfc00 || (seg[0] == 0x2001 && seg[1] == 0x0db8) {
        return false;
    }
    if seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2..6] == [0, 0, 0, 0] {
        let embedded = Ipv4Addr::new(
            (seg[6] >> 8) as u8,
            seg[6] as u8,
            (seg[7] >> 8) as u8,
            seg[7] as u8,
        );
        return is_public_ipv4(embedded);
    }
    true
}

pub fn system_time_unix(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(dur) => i64::try_from(dur.as_secs()).unwrap_or(i64::MAX),
        Err(err) => {
            let secs = i64::try_from(err.duration().as_secs()).unwrap_or(i64::MAX);
            -secs
        }
    }
}

/// Formats Unix seconds as canonical UTC RFC 3339 (`YYYY-MM-DDTHH:MM:SSZ`).
pub fn format_rfc3339_utc(unix_secs: i64) -> String {
    let days = unix_secs.div_euclid(86_400);
    let rem = unix_secs.rem_euclid(86_400);
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Strictly parses an RFC 3339 timestamp (`YYYY-MM-DDTHH:MM:SS[.frac](Z|[+-]HH:MM)`)
/// into Unix epoch seconds.
pub fn parse_rfc3339_unix(input: &str) -> Option<i64> {
    let b = input.as_bytes();
    if b.len() < 20 || b.len() > 64 {
        return None;
    }
    if b[4] != b'-'
        || b[7] != b'-'
        || !matches!(b[10], b'T' | b't')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let year = parse_digits(&b[0..4])? as i32;
    let month = parse_digits(&b[5..7])?;
    let day = parse_digits(&b[8..10])?;
    let hour = parse_digits(&b[11..13])? as i64;
    let minute = parse_digits(&b[14..16])? as i64;
    let second = parse_digits(&b[17..19])? as i64;
    if !(1..=12).contains(&month)
        || day < 1
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let mut idx = 19;
    if idx < b.len() && b[idx] == b'.' {
        idx += 1;
        let frac_start = idx;
        while idx < b.len() && b[idx].is_ascii_digit() {
            idx += 1;
        }
        if idx == frac_start {
            return None;
        }
    }
    let tz = &b[idx..];
    let offset_secs: i64 = match tz {
        [b'Z'] | [b'z'] => 0,
        [sign @ (b'+' | b'-'), h1, h2, b':', m1, m2] => {
            let tz_h = parse_digits(&[*h1, *h2])? as i64;
            let tz_m = parse_digits(&[*m1, *m2])? as i64;
            if tz_h > 23 || tz_m > 59 {
                return None;
            }
            let mag = tz_h * 3_600 + tz_m * 60;
            if *sign == b'-' {
                if mag == 0 {
                    0
                } else {
                    -mag
                }
            } else {
                mag
            }
        }
        _ => return None,
    };

    let days = days_from_civil(year, month, day);
    days.checked_mul(86_400)?
        .checked_add(hour * 3_600 + minute * 60 + second)?
        .checked_sub(offset_secs)
}

fn parse_digits(slice: &[u8]) -> Option<u32> {
    let mut acc = 0u32;
    for &b in slice {
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add(u32::from(b - b'0'))?;
    }
    Some(acc)
}

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let y = i64::from(year) - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + u64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year as i32, m as u32, d as u32)
}
