//! OS-level physical interface discovery and socket binding (#1084).
//!
//! Single source of truth shared by `ppvpn-account` (Level 1 DoH/ECH) and
//! host `BootstrapRelay` adapters (Level 2 `BootstrapDialer`).

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::net::{TcpSocket, TcpStream};

#[path = "physical_net_routes.rs"]
mod routes;

use routes::detect_snapshot;
#[cfg(windows)]
use routes::windows_interface_by_name;
#[cfg(test)]
pub(crate) use routes::{parse_darwin_default_routes, parse_linux_default_routes_and_interfaces};

/// Host-provided socket protection callback (e.g. Android `VpnService.protect`
/// or iOS packet-tunnel protection).
pub type SocketProtectFn = Arc<dyn Fn(i32) -> io::Result<()> + Send + Sync>;

/// Resolved physical non-tunnel egress interface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalInterface {
    pub name: String,
    pub index: u32,
}

/// Snapshot of the OS default route and active tunnel state.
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
            .interface_override = iface
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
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

    /// Resolves the physical egress interface name and virtual-TUN state for
    /// host `BootstrapDialer` instances. Fails with `InvalidInput` if an
    /// explicit override names a virtual tunnel interface.
    pub fn resolve_bootstrap_egress(&self) -> io::Result<(Option<String>, bool)> {
        let override_iface = self.interface_override();
        if let Some(ref name) = override_iface {
            if is_virtual_tunnel_interface(name) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("refusing to bind bootstrap dialer to virtual interface {name}"),
                ));
            }
        }
        let snapshot = self.snapshot();
        let physical = override_iface.or_else(|| snapshot.physical_default.map(|p| p.name));
        Ok((physical, snapshot.default_route_is_virtual))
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

/// Returns `true` for active VPN/tunnel interface names whose presence with
/// `IFF_UP` signals policy-routed tunnel isolation may be active even when no
/// `0.0.0.0/0` route appears in the main routing table.
fn is_active_tunnel_interface(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    const PREFIXES: &[&str] = &[
        "ppvpn",
        "tun",
        "utun",
        "tap",
        "wg",
        "wireguard",
        "wintun",
        "tailscale",
        "ipsec",
    ];
    PREFIXES.iter().any(|prefix| lower.starts_with(prefix))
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
            Some(iface) => bind_unix_socket(socket, fd, is_v6, &iface),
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
    _socket: &TcpSocket,
    fd: i32,
    is_v6: bool,
    iface: &PhysicalInterface,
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

/// Binds using `SO_BINDTOIFINDEX` (Linux 5.0+, unprivileged-friendly),
/// falling back to `SO_BINDTODEVICE` on `ENOPROTOOPT | EINVAL`, and finally
/// to the interface's local source IP on `EPERM` (never silently leaving the
/// socket unbound).
#[cfg(any(target_os = "linux", target_os = "android"))]
fn bind_unix_socket(
    socket: &TcpSocket,
    fd: i32,
    is_v6: bool,
    iface: &PhysicalInterface,
) -> io::Result<()> {
    use std::sync::atomic::{AtomicBool, Ordering};

    const SO_BINDTOIFINDEX: libc::c_int = 62;
    static BY_NAME: AtomicBool = AtomicBool::new(false);

    if is_virtual_tunnel_interface(&iface.name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to bind Linux control-plane socket to virtual interface",
        ));
    }

    let mut bind_err = None;
    if !BY_NAME.load(Ordering::Relaxed) && iface.index != 0 {
        let idx = iface.index as libc::c_int;
        // SAFETY: `idx` is a valid `c_int` buffer matching the supplied length.
        let rc = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                SO_BINDTOIFINDEX,
                (&idx as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if matches!(err.raw_os_error(), Some(libc::ENOPROTOOPT | libc::EINVAL)) {
            BY_NAME.store(true, Ordering::Relaxed);
        } else {
            bind_err = Some(err);
        }
    }

    if bind_err.is_none() {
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
        if rc == 0 {
            return Ok(());
        }
        bind_err = Some(io::Error::last_os_error());
    }

    let err = bind_err.expect("set on failure");
    if err.raw_os_error() == Some(libc::EPERM) {
        if let Some(local_ip) = interface_local_ip(&iface.name, is_v6) {
            return socket.bind(SocketAddr::new(local_ip, 0));
        }
    }
    Err(err)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn interface_local_ip(iface_name: &str, want_v6: bool) -> Option<IpAddr> {
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `getifaddrs` populates `head`, freed below.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return None;
    }
    let mut chosen: Option<IpAddr> = None;
    let mut cur = head;
    while !cur.is_null() {
        // SAFETY: valid entry owned by `head`.
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        if ifa.ifa_addr.is_null()
            || ifa.ifa_flags & libc::IFF_UP as u32 == 0
            || ifa.ifa_flags & libc::IFF_LOOPBACK as u32 != 0
        {
            continue;
        }
        // SAFETY: `ifa_name` is NUL-terminated.
        let name = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }.to_string_lossy();
        if name != iface_name {
            continue;
        }
        // SAFETY: `ifa_addr` is non-null.
        let family = unsafe { (*ifa.ifa_addr).sa_family };
        if !want_v6 && i32::from(family) == libc::AF_INET {
            // SAFETY: AF_INET sockaddr is sockaddr_in.
            let sin = unsafe { &*(ifa.ifa_addr.cast::<libc::sockaddr_in>()) };
            let ip = std::net::Ipv4Addr::from(sin.sin_addr.s_addr.to_ne_bytes());
            if !ip.is_loopback() && !ip.is_unspecified() {
                chosen = Some(IpAddr::V4(ip));
                break;
            }
        } else if want_v6 && i32::from(family) == libc::AF_INET6 {
            // SAFETY: AF_INET6 sockaddr is sockaddr_in6.
            let sin6 = unsafe { &*(ifa.ifa_addr.cast::<libc::sockaddr_in6>()) };
            let ip = std::net::Ipv6Addr::from(sin6.sin6_addr.s6_addr);
            if !ip.is_loopback() && !ip.is_unspecified() && (ip.segments()[0] & 0xffc0) != 0xfe80 {
                chosen = Some(IpAddr::V6(ip));
                break;
            }
        }
    }
    // SAFETY: frees the list returned by `getifaddrs`.
    unsafe { libc::freeifaddrs(head) };
    chosen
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
    _socket: &TcpSocket,
    _fd: i32,
    _is_v6: bool,
    _iface: &PhysicalInterface,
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

#[cfg(test)]
#[path = "physical_net_tests.rs"]
mod tests;
