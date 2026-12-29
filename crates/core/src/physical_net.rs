//! Physical non-tunnel interface discovery for `BootstrapDialer` (#1084).
//!
//! When the client's own Enhanced Mode TUN holds the default route, a headless
//! `sail` bootstrap instance has no TUN inbound of its own and would otherwise
//! inherit the virtual default route unless explicitly bound to the physical
//! egress interface.

/// Resolved physical non-tunnel egress interface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalInterface {
    pub name: String,
    pub index: u32,
}

/// Snapshot of the OS default route.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PhysicalNetSnapshot {
    pub physical_default: Option<PhysicalInterface>,
    pub default_route_is_virtual: bool,
}

/// Returns `true` for virtual tunnel, loopback, or Apple peer-to-peer names
/// that must never be selected as a physical egress interface.
pub fn is_virtual_tunnel_interface(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return true;
    }
    const EXACT: &[&str] = &["lo", "lo0"];
    const PREFIXES: &[&str] = &[
        "utun",
        "tun",
        "tap",
        "ppvpn",
        "wg",
        "wireguard",
        "wintun",
        "ipsec",
        "ppp",
        "awdl",
        "llw",
        "tailscale",
        "loopback",
    ];
    EXACT.contains(&lower.as_str())
        || PREFIXES.iter().any(|prefix| lower.starts_with(prefix))
        || lower.contains("wintun")
        || lower.contains("ppvpn")
}

/// Detects the current physical non-tunnel default interface and whether a
/// virtual tunnel holds a default route.
pub fn detect_snapshot() -> PhysicalNetSnapshot {
    detect_snapshot_os()
}

/// Returns the active physical non-tunnel default interface, if found.
pub fn default_physical_interface() -> Option<PhysicalInterface> {
    detect_snapshot_os().physical_default
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn detect_snapshot_os() -> PhysicalNetSnapshot {
    const CTL_NET: libc::c_int = 4;
    const PF_ROUTE: libc::c_int = 17;
    const NET_RT_DUMP: libc::c_int = 1;
    const RTM_HEADER_LEN: usize = 92;
    const RTF_UP: i32 = 0x1;
    const RTF_REJECT: i32 = 0x8;
    const RTF_BLACKHOLE: i32 = 0x1000;
    const RTA_DST: i32 = 0x1;
    const RTA_NETMASK: i32 = 0x4;

    let mut mib = [CTL_NET, PF_ROUTE, 0, 0, NET_RT_DUMP, 0];
    let mut len: usize = 0;
    // SAFETY: querying required buffer size with null output pointer.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            6,
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } != 0
        || len == 0
    {
        return PhysicalNetSnapshot::default();
    }
    let mut buf = vec![0u8; len.saturating_add(1024)];
    len = buf.len();
    // SAFETY: `buf` is writable for `len` bytes.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            6,
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return PhysicalNetSnapshot::default();
    }
    let mut cursor = &buf[..len];
    let mut physical = None;
    let mut virtual_default = false;
    while cursor.len() >= RTM_HEADER_LEN {
        let msg_len = u16::from_ne_bytes([cursor[0], cursor[1]]) as usize;
        if msg_len < RTM_HEADER_LEN || msg_len > cursor.len() {
            break;
        }
        let msg = &cursor[..msg_len];
        cursor = &cursor[msg_len..];
        let index = u16::from_ne_bytes([msg[4], msg[5]]) as u32;
        let flags = i32::from_ne_bytes([msg[8], msg[9], msg[10], msg[11]]);
        let addrs = i32::from_ne_bytes([msg[12], msg[13], msg[14], msg[15]]);
        if flags & RTF_UP == 0 || flags & (RTF_REJECT | RTF_BLACKHOLE) != 0 || index == 0 {
            continue;
        }
        let mut sockaddrs = &msg[RTM_HEADER_LEN..];
        let (mut dst, mut mask) = (None, None);
        for i in 0..8 {
            let bit = 1 << i;
            if addrs & bit == 0 {
                continue;
            }
            let Some(&sa_len) = sockaddrs.first() else {
                break;
            };
            let padded = if sa_len == 0 {
                4
            } else {
                (sa_len as usize).div_ceil(4) * 4
            };
            let raw = &sockaddrs[..(sa_len as usize).min(sockaddrs.len())];
            if bit == RTA_DST {
                dst = Some(raw);
            } else if bit == RTA_NETMASK {
                mask = Some(raw);
            }
            sockaddrs = &sockaddrs[padded.min(sockaddrs.len())..];
        }
        let is_default_v4 = dst
            .is_some_and(|sa| sa.len() >= 8 && sa[1] == libc::AF_INET as u8 && sa[4..8] == [0; 4])
            && mask.is_none_or(|sa| sa.get(4..8).is_none_or(|b| b.iter().all(|&x| x == 0)));
        let is_default_v6 = dst.is_some_and(|sa| {
            sa.len() >= 24 && sa[1] == libc::AF_INET6 as u8 && sa[8..24].iter().all(|&x| x == 0)
        }) && mask
            .is_none_or(|sa| sa.get(8..).is_none_or(|b| b.iter().all(|&x| x == 0)));
        if !is_default_v4 && !is_default_v6 {
            continue;
        }
        let mut name_buf = [0i8; libc::IF_NAMESIZE];
        // SAFETY: `name_buf` holds `IF_NAMESIZE` writable bytes.
        if unsafe { libc::if_indextoname(index, name_buf.as_mut_ptr()) }.is_null() {
            continue;
        }
        // SAFETY: `if_indextoname` NUL-terminates on success.
        let name = unsafe { std::ffi::CStr::from_ptr(name_buf.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        if is_virtual_tunnel_interface(&name) {
            virtual_default = true;
        } else if physical.is_none() {
            physical = Some(PhysicalInterface { name, index });
        }
    }
    PhysicalNetSnapshot {
        physical_default: physical,
        default_route_is_virtual: virtual_default,
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn detect_snapshot_os() -> PhysicalNetSnapshot {
    let v4 = std::fs::read_to_string("/proc/net/route").unwrap_or_default();
    let v6 = std::fs::read_to_string("/proc/net/ipv6_route").unwrap_or_default();
    let (physical_name, virtual_default) = parse_linux_default_routes(&v4, &v6);
    let physical_default = physical_name.and_then(|name| {
        let c_name = std::ffi::CString::new(name.as_str()).ok()?;
        // SAFETY: `c_name` is NUL-terminated.
        let index = unsafe { libc::if_nametoindex(c_name.as_ptr()) };
        (index != 0).then_some(PhysicalInterface { name, index })
    });
    PhysicalNetSnapshot {
        physical_default,
        default_route_is_virtual: virtual_default,
    }
}

#[cfg_attr(
    not(any(target_os = "linux", target_os = "android", test)),
    allow(dead_code)
)]
fn parse_linux_default_routes(proc_route_v4: &str, proc_route_v6: &str) -> (Option<String>, bool) {
    let mut physical_candidates: Vec<(u32, String)> = Vec::new();
    let mut virtual_default = false;
    for line in proc_route_v4.lines().skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 8 || fields[1] != "00000000" || fields[7] != "00000000" {
            continue;
        }
        let Ok(flags) = u32::from_str_radix(fields[3], 16) else {
            continue;
        };
        if flags & 0x1 == 0 {
            continue;
        }
        let metric = fields[6].parse::<u32>().unwrap_or(u32::MAX);
        if is_virtual_tunnel_interface(fields[0]) {
            virtual_default = true;
        } else {
            physical_candidates.push((metric, fields[0].to_string()));
        }
    }
    for line in proc_route_v6.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 10 || fields[1] != "00" || !fields[0].bytes().all(|b| b == b'0') {
            continue;
        }
        let Ok(flags) = u32::from_str_radix(fields[8], 16) else {
            continue;
        };
        if flags & 0x1 == 0 || flags & 0x200 != 0 {
            continue;
        }
        let metric = u32::from_str_radix(fields[5], 16).unwrap_or(u32::MAX);
        if is_virtual_tunnel_interface(fields[9]) {
            virtual_default = true;
        } else {
            physical_candidates.push((metric, fields[9].to_string()));
        }
    }
    physical_candidates.sort_by_key(|(metric, _)| *metric);
    (
        physical_candidates.into_iter().next().map(|(_, n)| n),
        virtual_default,
    )
}

#[cfg(windows)]
fn detect_snapshot_os() -> PhysicalNetSnapshot {
    use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        FreeMibTable, GetAdaptersAddresses, GetIpForwardTable2, GAA_FLAG_SKIP_ANYCAST,
        GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH,
        MIB_IPFORWARD_TABLE2,
    };
    use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows_sys::Win32::Networking::WinSock::AF_UNSPEC;

    const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
    const IF_TYPE_TUNNEL: u32 = 131;

    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size: u32 = 16 * 1024;
    let mut buf: Vec<u64> = Vec::new();
    for _ in 0..3 {
        buf = vec![0u64; (size as usize).div_ceil(8)];
        let rc = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC as u32,
                flags,
                std::ptr::null(),
                buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>(),
                &mut size,
            )
        };
        if rc == ERROR_BUFFER_OVERFLOW {
            continue;
        }
        if rc != ERROR_SUCCESS {
            return PhysicalNetSnapshot::default();
        }
        break;
    }
    let mut physical_map: std::collections::HashMap<u32, PhysicalInterface> =
        std::collections::HashMap::new();
    let mut cur = buf.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    unsafe {
        while !cur.is_null() {
            let a = &*cur;
            cur = a.Next;
            if a.OperStatus != IfOperStatusUp
                || a.IfType == IF_TYPE_SOFTWARE_LOOPBACK
                || a.IfType == IF_TYPE_TUNNEL
            {
                continue;
            }
            let read_wide = |ptr: *mut u16| -> String {
                if ptr.is_null() {
                    return String::new();
                }
                let len = (0..).take_while(|&i| *ptr.add(i) != 0).count();
                String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
            };
            let friendly = read_wide(a.FriendlyName);
            let desc = read_wide(a.Description);
            if is_virtual_tunnel_interface(&friendly) || is_virtual_tunnel_interface(&desc) {
                continue;
            }
            let index = a.Anonymous1.Anonymous.IfIndex;
            if index != 0 {
                physical_map.insert(
                    index,
                    PhysicalInterface {
                        name: friendly,
                        index,
                    },
                );
            }
        }
    }
    let mut table: *mut MIB_IPFORWARD_TABLE2 = std::ptr::null_mut();
    if unsafe { GetIpForwardTable2(AF_UNSPEC, &mut table) } != NO_ERROR || table.is_null() {
        return PhysicalNetSnapshot::default();
    }
    let mut best: Option<(u32, PhysicalInterface)> = None;
    let mut virtual_default = false;
    unsafe {
        let count = (*table).NumEntries as usize;
        let rows = std::slice::from_raw_parts((*table).Table.as_ptr(), count);
        for row in rows {
            if row.DestinationPrefix.PrefixLength != 0 {
                continue;
            }
            if let Some(iface) = physical_map.get(&row.InterfaceIndex) {
                let metric = row.Metric;
                if best.as_ref().is_none_or(|(m, _)| metric < *m) {
                    best = Some((metric, iface.clone()));
                }
            } else {
                virtual_default = true;
            }
        }
        FreeMibTable(table.cast());
    }
    PhysicalNetSnapshot {
        physical_default: best.map(|(_, iface)| iface),
        default_route_is_virtual: virtual_default,
    }
}

#[cfg(all(not(unix), not(windows)))]
fn detect_snapshot_os() -> PhysicalNetSnapshot {
    PhysicalNetSnapshot::default()
}
