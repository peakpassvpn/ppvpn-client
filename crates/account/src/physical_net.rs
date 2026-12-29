//! OS-level physical interface discovery and socket binding (#1084).
//!
//! Recovery sockets (Level 1 DoH/ECH and Level 2 out-of-band relay) must stay
//! outside the client's own virtual TUN interface so control-plane refreshes
//! can never deadlock inside a broken or expired tunnel.

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::net::{TcpSocket, TcpStream};

/// Host-provided socket protection callback (e.g. Android `VpnService.protect`
/// or iOS packet-tunnel protection).
pub type SocketProtectFn = Arc<dyn Fn(i32) -> io::Result<()> + Send + Sync>;

/// Resolved physical non-tunnel egress interface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalInterface {
    pub name: String,
    pub index: u32,
}

/// Snapshot of the OS default route used for diagnostics and deadlock checks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PhysicalNetSnapshot {
    pub physical_default: Option<PhysicalInterface>,
    pub default_route_is_virtual: bool,
}

/// Shared runtime policy governing how recovery sockets isolate themselves
/// from the client's virtual TUN.
#[derive(Clone, Default)]
pub struct PhysicalBindPolicy {
    inner: Arc<Mutex<PolicyState>>,
}

#[derive(Default)]
struct PolicyState {
    protect: Option<SocketProtectFn>,
    interface_override: Option<String>,
    #[cfg(test)]
    test_snapshot: Option<PhysicalNetSnapshot>,
}

impl PhysicalBindPolicy {
    pub fn set_protect(&self, protect: Option<SocketProtectFn>) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).protect = protect;
    }

    pub fn set_interface_override(&self, iface: Option<String>) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .interface_override = iface.filter(|s| !s.trim().is_empty());
    }

    pub fn protect_fn(&self) -> Option<SocketProtectFn> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .protect
            .clone()
    }

    pub fn interface_override(&self) -> Option<String> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .interface_override
            .clone()
    }

    #[cfg(test)]
    pub(crate) fn set_test_snapshot(&self, snapshot: Option<PhysicalNetSnapshot>) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .test_snapshot = snapshot;
    }

    pub fn snapshot(&self) -> PhysicalNetSnapshot {
        #[cfg(test)]
        if let Some(snapshot) = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .test_snapshot
            .clone()
        {
            return snapshot;
        }
        detect_snapshot()
    }
}

/// Returns `true` for virtual tunnel, loopback, or Apple peer-to-peer names
/// that must never be selected as the physical bypass interface.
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

/// Detects the active non-tunnel physical default interface, if present.
pub fn default_physical_interface() -> Option<PhysicalInterface> {
    detect_snapshot().physical_default
}

/// Connects a TCP socket to `addr` after binding it to the physical non-tunnel
/// egress interface (exempting loopback targets so local tests and endpoints
/// continue to work without `EADDRNOTAVAIL`).
pub async fn connect_tcp_physical(
    addr: SocketAddr,
    timeout: Duration,
    policy: &PhysicalBindPolicy,
) -> io::Result<TcpStream> {
    let socket = if addr.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };
    bind_tcp_socket(&socket, addr.ip(), policy)?;
    tokio::time::timeout(timeout, socket.connect(addr))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "physical TCP connect timed out"))?
}

fn bind_tcp_socket(
    socket: &TcpSocket,
    target_ip: IpAddr,
    policy: &PhysicalBindPolicy,
) -> io::Result<()> {
    if target_ip.is_loopback() {
        return Ok(());
    }
    let is_v6 = target_ip.is_ipv6();
    let protect = policy.protect_fn();
    let override_iface = policy.interface_override();
    let snapshot = policy.snapshot();

    if let Some(ref name) = override_iface {
        if is_virtual_tunnel_interface(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("refusing to bind control-plane socket to virtual interface {name}"),
            ));
        }
    }

    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let fd = socket.as_raw_fd();
        if let Some(protect) = protect {
            protect(fd)?;
            // Android UI uses addDisallowedApplication and :tunnel relies on protect(fd).
            #[cfg(target_os = "android")]
            return Ok(());
        }
        let chosen = override_iface
            .as_deref()
            .and_then(unix_interface_by_name)
            .or(snapshot.physical_default);
        match chosen {
            Some(iface) => bind_unix_socket(fd, is_v6, &iface, snapshot.default_route_is_virtual),
            None if snapshot.default_route_is_virtual => Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "virtual TUN owns default route and no physical interface was found",
            )),
            None => Ok(()),
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        let _ = protect;
        let raw = socket.as_raw_socket();
        let chosen = override_iface
            .as_deref()
            .and_then(windows_interface_by_name)
            .or(snapshot.physical_default);
        match chosen {
            Some(iface) => bind_windows_socket(raw as usize, is_v6, iface.index),
            None if snapshot.default_route_is_virtual => Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "virtual TUN owns default route and no physical interface was found",
            )),
            None => Ok(()),
        }
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = (socket, is_v6, protect, override_iface, snapshot);
        Ok(())
    }
}

#[cfg(unix)]
fn unix_interface_by_name(name: &str) -> Option<PhysicalInterface> {
    if is_virtual_tunnel_interface(name) {
        return None;
    }
    let c_name = std::ffi::CString::new(name).ok()?;
    // SAFETY: `c_name` is NUL-terminated.
    let index = unsafe { libc::if_nametoindex(c_name.as_ptr()) };
    (index != 0).then(|| PhysicalInterface {
        name: name.to_string(),
        index,
    })
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn bind_unix_socket(
    fd: i32,
    is_v6: bool,
    iface: &PhysicalInterface,
    _default_is_virtual: bool,
) -> io::Result<()> {
    if is_virtual_tunnel_interface(&iface.name) || iface.index == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to bind Apple control-plane socket to virtual interface",
        ));
    }
    let (level, option) = if is_v6 {
        (libc::IPPROTO_IPV6, libc::IPV6_BOUND_IF)
    } else {
        (libc::IPPROTO_IP, libc::IP_BOUND_IF)
    };
    let idx: libc::c_uint = iface.index;
    // SAFETY: `idx` is a valid `c_uint` buffer matching the supplied length.
    if unsafe {
        libc::setsockopt(
            fd,
            level,
            option,
            (&idx as *const libc::c_uint).cast(),
            std::mem::size_of_val(&idx) as libc::socklen_t,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn bind_unix_socket(
    fd: i32,
    _is_v6: bool,
    iface: &PhysicalInterface,
    default_is_virtual: bool,
) -> io::Result<()> {
    if is_virtual_tunnel_interface(&iface.name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to bind Linux control-plane socket to virtual interface",
        ));
    }
    let c_name = std::ffi::CString::new(iface.name.as_str())
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: `c_name` is a NUL-terminated interface name.
    let rc = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_BINDTODEVICE,
            c_name.as_ptr().cast(),
            c_name.as_bytes_with_nul().len() as libc::socklen_t,
        )
    };
    if rc != 0 {
        let err = io::Error::last_os_error();
        if !default_is_virtual && err.raw_os_error() == Some(libc::EPERM) {
            tracing::warn!(
                iface = %iface.name,
                "control-plane SO_BINDTODEVICE denied without active TUN; proceeding direct"
            );
            return Ok(());
        }
        return Err(err);
    }
    Ok(())
}

#[cfg(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "linux",
        target_os = "android"
    ))
))]
fn bind_unix_socket(
    _fd: i32,
    _is_v6: bool,
    _iface: &PhysicalInterface,
    _default_is_virtual: bool,
) -> io::Result<()> {
    Ok(())
}

#[cfg(windows)]
fn bind_windows_socket(raw_socket: usize, is_v6: bool, if_index: u32) -> io::Result<()> {
    use windows_sys::Win32::Networking::WinSock::{
        setsockopt, IPPROTO_IP, IPPROTO_IPV6, IPV6_UNICAST_IF, IP_UNICAST_IF, SOCKET_ERROR,
    };
    // Microsoft docs: IP_UNICAST_IF expects network byte order; IPV6_UNICAST_IF expects host order.
    let (level, option, value) = if is_v6 {
        (IPPROTO_IPV6, IPV6_UNICAST_IF, if_index.to_ne_bytes())
    } else {
        (IPPROTO_IP, IP_UNICAST_IF, if_index.to_be_bytes())
    };
    // SAFETY: `value` is a 4-byte buffer valid for the duration of `setsockopt`.
    let rc = unsafe {
        setsockopt(
            raw_socket,
            level,
            option,
            value.as_ptr(),
            value.len() as i32,
        )
    };
    if rc == SOCKET_ERROR {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn detect_snapshot() -> PhysicalNetSnapshot {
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
    // SAFETY: querying buffer size only with null output pointer.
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
        // SAFETY: `name_buf` has `IF_NAMESIZE` writable bytes.
        if unsafe { libc::if_indextoname(index, name_buf.as_mut_ptr()) }.is_null() {
            continue;
        }
        // SAFETY: `if_indextoname` writes a NUL-terminated string on success.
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
fn detect_snapshot() -> PhysicalNetSnapshot {
    let v4 = std::fs::read_to_string("/proc/net/route").unwrap_or_default();
    let v6 = std::fs::read_to_string("/proc/net/ipv6_route").unwrap_or_default();
    let (physical_name, virtual_default) = parse_linux_default_routes(&v4, &v6);
    let physical_default = physical_name.and_then(|name| unix_interface_by_name(&name));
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
fn windows_interface_by_name(target: &str) -> Option<PhysicalInterface> {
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
fn detect_snapshot() -> PhysicalNetSnapshot {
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
fn detect_snapshot() -> PhysicalNetSnapshot {
    PhysicalNetSnapshot::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_tunnel_names_are_rejected() {
        for name in [
            "",
            "lo",
            "lo0",
            "utun0",
            "utun4",
            "tun0",
            "tap1",
            "ppvpn0",
            "ppvpn-tun",
            "wg0",
            "Wintun",
            "PeakPass Wintun Tunnel",
            "Tailscale",
            "awdl0",
        ] {
            assert!(is_virtual_tunnel_interface(name), "{name}");
        }
        for name in ["en0", "en1", "eth0", "wlan0", "Ethernet", "Wi-Fi"] {
            assert!(!is_virtual_tunnel_interface(name), "{name}");
        }
    }

    #[test]
    fn linux_default_route_parser_skips_virtual_tun_and_picks_lowest_metric() {
        let v4 = "\
Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT
ppvpn0\t00000000\t00000000\t0001\t0\t0\t10\t00000000\t0\t0\t0
wlan0\t00000000\t0101A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0
eth0\t00000000\t0100A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0
";
        let (chosen, virtual_default) = parse_linux_default_routes(v4, "");
        assert_eq!(chosen.as_deref(), Some("eth0"));
        assert!(virtual_default);

        let tun_only = "\
Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT
ppvpn0\t00000000\t00000000\t0001\t0\t0\t10\t00000000\t0\t0\t0
";
        let (chosen, virtual_default) = parse_linux_default_routes(tun_only, "");
        assert_eq!(chosen, None);
        assert!(virtual_default);
    }

    #[tokio::test]
    async fn blackhole_virtual_default_route_fails_closed_without_physical_interface() {
        let policy = PhysicalBindPolicy::default();
        policy.set_test_snapshot(Some(PhysicalNetSnapshot {
            physical_default: None,
            default_route_is_virtual: true,
        }));
        let addr: SocketAddr = "203.0.113.10:443".parse().unwrap();
        let err = connect_tcp_physical(addr, Duration::from_millis(500), &policy)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotConnected);
    }
}
