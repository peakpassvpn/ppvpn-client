//! OS-level default-route and interface discovery shared by `physical_net` (#1084).

#[cfg(any(target_os = "linux", target_os = "android"))]
use super::unix_interface_by_name;
use super::{
    is_active_tunnel_interface, is_virtual_tunnel_interface, PhysicalInterface, PhysicalNetSnapshot,
};

#[cfg(any(target_os = "macos", target_os = "ios"))]
pub(super) fn detect_snapshot() -> PhysicalNetSnapshot {
    use std::io;

    const CTL_NET: libc::c_int = 4;
    const PF_ROUTE: libc::c_int = 17;
    const NET_RT_DUMP: libc::c_int = 1;

    let mut mib = [CTL_NET, PF_ROUTE, 0, 0, NET_RT_DUMP, 0];
    let mut buf = Vec::new();
    // Retry on ENOMEM because the routing table can grow between size query and read.
    for _ in 0..3 {
        let mut size: usize = 0;
        // SAFETY: querying buffer size only with null output pointer.
        if unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as u32,
                std::ptr::null_mut(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        } != 0
            || size == 0
        {
            return PhysicalNetSnapshot::default();
        }
        buf.resize(size.saturating_add(size / 4).saturating_add(1024), 0);
        let mut len = buf.len();
        // SAFETY: `buf` is writable for `len` bytes.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as u32,
                buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc == 0 {
            buf.truncate(len);
            return parse_darwin_default_routes(&buf, |index| {
                let mut name_buf = [0i8; libc::IF_NAMESIZE];
                // SAFETY: `name_buf` has `IF_NAMESIZE` writable bytes.
                if unsafe { libc::if_indextoname(index, name_buf.as_mut_ptr()) }.is_null() {
                    return None;
                }
                // SAFETY: `if_indextoname` NUL-terminates on success.
                Some(
                    unsafe { std::ffi::CStr::from_ptr(name_buf.as_ptr()) }
                        .to_string_lossy()
                        .into_owned(),
                )
            });
        }
        if io::Error::last_os_error().raw_os_error() != Some(libc::ENOMEM) {
            return PhysicalNetSnapshot::default();
        }
    }
    PhysicalNetSnapshot::default()
}

/// Parses a BSD/macOS `NET_RT_DUMP` buffer, preferring unscoped
/// (`!RTF_IFSCOPE`) physical default routes over interface-scoped secondary
/// defaults.
#[cfg_attr(
    not(any(target_os = "macos", target_os = "ios", test)),
    allow(dead_code)
)]
pub(crate) fn parse_darwin_default_routes(
    buf: &[u8],
    resolve_name: impl Fn(u32) -> Option<String>,
) -> PhysicalNetSnapshot {
    const RTM_HEADER_LEN: usize = 92;
    const RTF_UP: i32 = 0x1;
    const RTF_REJECT: i32 = 0x8;
    const RTF_BLACKHOLE: i32 = 0x1000;
    const RTF_IFSCOPE: i32 = 0x100_0000;
    const RTA_DST: i32 = 0x1;
    const RTA_NETMASK: i32 = 0x4;
    const AF_INET_NUM: u8 = 2;
    const AF_INET6_NUM: u8 = 30;

    let mut cursor = buf;
    let mut unscoped_physical: Option<PhysicalInterface> = None;
    let mut scoped_physical: Option<PhysicalInterface> = None;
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
            .is_some_and(|sa| sa.len() >= 8 && sa[1] == AF_INET_NUM && sa[4..8] == [0; 4])
            && mask.is_none_or(|sa| sa.get(4..8).is_none_or(|b| b.iter().all(|&x| x == 0)));
        let is_default_v6 = dst.is_some_and(|sa| {
            sa.len() >= 24 && sa[1] == AF_INET6_NUM && sa[8..24].iter().all(|&x| x == 0)
        }) && mask
            .is_none_or(|sa| sa.get(8..).is_none_or(|b| b.iter().all(|&x| x == 0)));
        if !is_default_v4 && !is_default_v6 {
            continue;
        }
        let Some(name) = resolve_name(index) else {
            continue;
        };
        let is_scoped = flags & RTF_IFSCOPE != 0;
        if is_virtual_tunnel_interface(&name) {
            if !is_scoped || is_active_tunnel_interface(&name) {
                virtual_default = true;
            }
            continue;
        }
        let candidate = PhysicalInterface { name, index };
        if !is_scoped && unscoped_physical.is_none() {
            unscoped_physical = Some(candidate);
        } else if is_scoped && scoped_physical.is_none() {
            scoped_physical = Some(candidate);
        }
    }
    PhysicalNetSnapshot {
        physical_default: unscoped_physical.or(scoped_physical),
        default_route_is_virtual: virtual_default,
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) fn detect_snapshot() -> PhysicalNetSnapshot {
    let v4 = std::fs::read_to_string("/proc/net/route").unwrap_or_default();
    let v6 = std::fs::read_to_string("/proc/net/ipv6_route").unwrap_or_default();
    let up_ifaces = linux_up_interfaces();
    let (physical_name, virtual_default) =
        parse_linux_default_routes_and_interfaces(&v4, &v6, &up_ifaces);
    let physical_default = physical_name.and_then(|name| unix_interface_by_name(&name));
    PhysicalNetSnapshot {
        physical_default,
        default_route_is_virtual: virtual_default,
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn linux_up_interfaces() -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/sys/class/net") {
        for entry in entries.flatten() {
            let Ok(flags_text) = std::fs::read_to_string(entry.path().join("flags")) else {
                continue;
            };
            let hex = flags_text.trim().trim_start_matches("0x");
            if u32::from_str_radix(hex, 16).is_ok_and(|f| f & (libc::IFF_UP as u32) != 0) {
                if let Some(name) = entry.file_name().to_str() {
                    out.push(name.to_owned());
                }
            }
        }
        return out;
    }
    if let Ok(ifaces) = getifaddrs::getifaddrs() {
        for iface in ifaces {
            if iface.flags.contains(getifaddrs::InterfaceFlags::UP) && !out.contains(&iface.name) {
                out.push(iface.name);
            }
        }
    }
    out
}

/// Parses Linux `/proc/net/route`, `/proc/net/ipv6_route`, and active
/// (`IFF_UP`) interface names, detecting both split routes (`0.0.0.0/1`,
/// `128.0.0.0/1`, `1.0.0.0/8`, `2000::/3`, `::/1`, `8000::/1`) and
/// policy-routed virtual TUN interfaces that install no main-table default.
#[cfg_attr(
    not(any(target_os = "linux", target_os = "android", test)),
    allow(dead_code)
)]
pub(crate) fn parse_linux_default_routes_and_interfaces(
    proc_route_v4: &str,
    proc_route_v6: &str,
    up_interfaces: &[String],
) -> (Option<String>, bool) {
    let mut physical_candidates: Vec<(u32, String)> = Vec::new();
    let mut virtual_active = up_interfaces
        .iter()
        .any(|name| is_active_tunnel_interface(name));

    for line in proc_route_v4.lines().skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 8 {
            continue;
        }
        let Ok(flags) = u32::from_str_radix(fields[3], 16) else {
            continue;
        };
        if flags & 0x1 == 0 {
            continue;
        }
        let Ok(dst_raw) = u32::from_str_radix(fields[1], 16) else {
            continue;
        };
        let Ok(mask_raw) = u32::from_str_radix(fields[7], 16) else {
            continue;
        };
        let dst = std::net::Ipv4Addr::from(dst_raw.to_ne_bytes()).octets();
        let mask = std::net::Ipv4Addr::from(mask_raw.to_ne_bytes()).octets();
        let is_default = dst == [0, 0, 0, 0] && mask == [0, 0, 0, 0];
        let is_split = matches!(
            (dst, mask),
            ([0, 0, 0, 0], [128, 0, 0, 0])
                | ([128, 0, 0, 0], [128, 0, 0, 0])
                | ([1, 0, 0, 0], [255, 0, 0, 0])
        );
        if is_virtual_tunnel_interface(fields[0]) {
            if is_default || is_split {
                virtual_active = true;
            }
            continue;
        }
        if is_default {
            let metric = fields[6].parse::<u32>().unwrap_or(u32::MAX);
            physical_candidates.push((metric, fields[0].to_string()));
        }
    }

    for line in proc_route_v6.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 10 {
            continue;
        }
        let Ok(flags) = u32::from_str_radix(fields[8], 16) else {
            continue;
        };
        if flags & 0x1 == 0 || flags & 0x200 != 0 {
            continue;
        }
        let Ok(prefix_len) = u8::from_str_radix(fields[1], 16) else {
            continue;
        };
        let is_default = prefix_len == 0 && fields[0].bytes().all(|b| b == b'0');
        let is_split = (prefix_len == 1
            && (fields[0].starts_with("0000") || fields[0].starts_with("8000")))
            || (prefix_len == 3 && fields[0].starts_with("2000"));
        if is_virtual_tunnel_interface(fields[9]) {
            if is_default || is_split {
                virtual_active = true;
            }
            continue;
        }
        if is_default {
            let metric = u32::from_str_radix(fields[5], 16).unwrap_or(u32::MAX);
            physical_candidates.push((metric, fields[9].to_string()));
        }
    }
    physical_candidates.sort_by_key(|(metric, _)| *metric);
    (
        physical_candidates.into_iter().next().map(|(_, n)| n),
        virtual_active,
    )
}

#[cfg(windows)]
pub(super) fn windows_interface_by_name(target: &str) -> Option<PhysicalInterface> {
    if is_virtual_tunnel_interface(target) {
        return None;
    }
    windows_adapters().into_iter().find(|iface| {
        !is_virtual_tunnel_interface(&iface.name) && iface.name.eq_ignore_ascii_case(target)
    })
}

#[cfg(windows)]
fn windows_adapters() -> Vec<PhysicalInterface> {
    use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
        GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH,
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
            return Vec::new();
        }
        break;
    }
    let mut out = Vec::new();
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
                out.push(PhysicalInterface {
                    name: friendly,
                    index,
                });
            }
        }
    }
    out
}

#[cfg(windows)]
pub(super) fn detect_snapshot() -> PhysicalNetSnapshot {
    use windows_sys::Win32::Foundation::NO_ERROR;
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        FreeMibTable, GetIpForwardTable2, MIB_IPFORWARD_TABLE2,
    };
    use windows_sys::Win32::Networking::WinSock::AF_UNSPEC;

    let physical_map: std::collections::HashMap<u32, PhysicalInterface> = windows_adapters()
        .into_iter()
        .map(|iface| (iface.index, iface))
        .collect();
    let mut table: *mut MIB_IPFORWARD_TABLE2 = std::ptr::null_mut();
    // SAFETY: `table` receives an OS-allocated table freed with `FreeMibTable`.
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
pub(super) fn detect_snapshot() -> PhysicalNetSnapshot {
    PhysicalNetSnapshot::default()
}
