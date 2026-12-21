//! Desktop physical default-interface classification (`NetworkType`) and
//! sleep-wake / interface-change observation (`#1030`).
//!
//! - Uses zero external subprocesses:
//!   - macOS: `getifaddrs` + `ioctl(SIOCGIFMEDIA)` (`IFM_IEEE80211` vs `IFM_ETHER`).
//!   - Windows: IP Helper `GetAdaptersAddresses` (`IfType`) + `GetIpForwardTable2`
//!     physical `0.0.0.0/0` default route (preserved underneath Wintun `/1` split routes).
//!   - Linux: `/proc/net/route` physical `00000000` route + `/sys/class/net/<if>/wireless`.
//! - Detects system sleep/wake via wall-clock vs timer-interval drift so waking
//!   onto the same Wi-Fi IP still grants `Enhanced` its post-wake settling grace.

use std::sync::Weak;
use std::time::{Duration, SystemTime};

use ppvpn_account::route_dispatch::NetworkType;

use crate::session::ClientRef;
use crate::Client;

/// Minimum excess wall-clock elapsed time beyond an awaited timer interval that
/// indicates the host OS suspended execution (laptop sleep / S3 / S0ix).
pub(crate) const SLEEP_WAKE_DRIFT: Duration = Duration::from_secs(15);

/// Background desktop polling cadence for physical default-route switches (when
/// `StandardCore` is stopped) and system sleep-wake jumps.
const DESKTOP_OBSERVER_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DesktopNetworkSnapshot {
    /// Stable identifier of the active physical interface (e.g. `"en0"`, `"if#12"`),
    /// or `None` when offline / indeterminate.
    pub signature: Option<String>,
    pub network_type: NetworkType,
}

/// Returns `true` when wall-clock time advanced by more than `expected + SLEEP_WAKE_DRIFT`,
/// indicating the machine woke from system sleep while a timer was parked.
pub(crate) fn detected_system_wake(expected: Duration, wall_elapsed: Option<Duration>) -> bool {
    let Some(elapsed) = wall_elapsed else {
        return false;
    };
    elapsed > expected.saturating_add(SLEEP_WAKE_DRIFT)
}

pub(crate) fn is_virtual_or_tunnel_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    for prefix in [
        "lo",
        "utun",
        "tun",
        "tap",
        "ppvpn",
        "wg",
        "tailscale",
        "zt",
        "awdl",
        "llw",
        "anpi",
        "bridge",
        "gif",
        "stf",
        "ipsec",
        "ppp",
        "veth",
        "docker",
        "br-",
        "virbr",
        "vmnet",
        "vboxnet",
    ] {
        if lower == prefix || lower.starts_with(prefix) {
            return true;
        }
    }
    false
}

/// Probes the current physical network interface and its [`NetworkType`],
/// optionally guided by a `(name, index)` hint from Sail's `Event::NetworkChanged`.
pub(crate) fn probe_desktop_network(
    hint_name: Option<&str>,
    hint_index: Option<u32>,
) -> DesktopNetworkSnapshot {
    os::probe(hint_name, hint_index)
}

/// Spawns the lightweight desktop network & sleep-wake observer on `Client`'s
/// Tokio runtime (production non-mobile builds only).
pub(crate) fn spawn_desktop_observer(weak: Weak<Client>, handle: &tokio::runtime::Handle) {
    handle.spawn(async move {
        let mut last = probe_desktop_network(None, None);
        if let Some(client) = ClientRef::upgrade(&weak) {
            if last.network_type != NetworkType::Unknown {
                client.seed_initial_network_type(last.network_type);
            }
        } else {
            return;
        }

        loop {
            let wall_before = SystemTime::now();
            tokio::time::sleep(DESKTOP_OBSERVER_INTERVAL).await;
            let woke = detected_system_wake(DESKTOP_OBSERVER_INTERVAL, wall_before.elapsed().ok());
            let Some(client) = ClientRef::upgrade(&weak) else {
                return;
            };
            if client.is_shut_down() {
                return;
            }
            let current = probe_desktop_network(None, None);
            let changed = current != last;
            last = current.clone();
            if woke || changed {
                tracing::info!(
                    woke,
                    changed,
                    interface = ?current.signature,
                    network_type = ?current.network_type,
                    "desktop network observer: host wake or physical path change"
                );
                client.on_desktop_network_or_wake(current.network_type);
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Platform probes (zero subprocesses)
// ---------------------------------------------------------------------------

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn classify_bsd_media_word(active_word: i32) -> NetworkType {
    const IFM_NMASK: i32 = 0x0000_00e0;
    const IFM_ETHER: i32 = 0x0000_0020;
    const IFM_IEEE80211: i32 = 0x0000_0080;
    match active_word & IFM_NMASK {
        IFM_IEEE80211 => NetworkType::Wifi,
        IFM_ETHER => NetworkType::Wired,
        _ => NetworkType::Unknown,
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_linux_proc_default_iface(proc_net_route: &str) -> Option<String> {
    let mut best: Option<(u32, String)> = None;
    for line in proc_net_route.lines().skip(1) {
        let mut fields = line.split_whitespace();
        let Some(iface) = fields.next() else {
            continue;
        };
        let Some(dest) = fields.next() else {
            continue;
        };
        if dest != "00000000" || is_virtual_or_tunnel_name(iface) {
            continue;
        }
        let flags = fields
            .nth(1)
            .and_then(|raw| u32::from_str_radix(raw, 16).ok())
            .unwrap_or(0);
        // RTF_UP == 0x0001
        if flags & 0x1 == 0 {
            continue;
        }
        let metric = fields
            .nth(2)
            .and_then(|raw| raw.parse::<u32>().ok())
            .unwrap_or(0);
        if best.as_ref().is_none_or(|(m, _)| metric < *m) {
            best = Some((metric, iface.to_string()));
        }
    }
    best.map(|(_, name)| name)
}

#[cfg_attr(not(windows), allow(dead_code))]
fn classify_windows_if_type(if_type: u32) -> NetworkType {
    match if_type {
        // IF_TYPE_IEEE80211
        71 => NetworkType::Wifi,
        // IF_TYPE_ETHERNET_CSMACD | IF_TYPE_GIGABITETHERNET
        6 | 117 => NetworkType::Wired,
        // IF_TYPE_WWANPP | IF_TYPE_WWANPP2
        243 | 244 => NetworkType::Cellular,
        _ => NetworkType::Unknown,
    }
}

#[cfg(target_os = "macos")]
mod os {
    use super::{
        classify_bsd_media_word, is_virtual_or_tunnel_name, DesktopNetworkSnapshot, NetworkType,
    };

    /// Darwin `struct ifmediareq` (`<net/if.h>`, `#pragma pack(4)` -> 44 bytes).
    /// `_IOWR('i', 56, struct ifmediareq)` == `0xc02c_6938`.
    #[repr(C, packed(4))]
    struct IfMediaReq {
        ifm_name: [libc::c_char; libc::IFNAMSIZ],
        ifm_current: libc::c_int,
        ifm_mask: libc::c_int,
        ifm_status: libc::c_int,
        ifm_active: libc::c_int,
        ifm_count: libc::c_int,
        ifm_ulist: *mut libc::c_int,
    }

    const _: () = assert!(std::mem::size_of::<IfMediaReq>() == 44);
    const SIOCGIFMEDIA: libc::c_ulong = 0xc02c_6938;
    const IFM_AVALID: libc::c_int = 0x0000_0001;
    const IFM_ACTIVE: libc::c_int = 0x0000_0002;

    fn query_media(sock: libc::c_int, name: &str) -> Option<(bool, NetworkType)> {
        let bytes = name.as_bytes();
        if bytes.is_empty() || bytes.len() >= libc::IFNAMSIZ {
            return None;
        }
        let mut req = IfMediaReq {
            ifm_name: [0; libc::IFNAMSIZ],
            ifm_current: 0,
            ifm_mask: 0,
            ifm_status: 0,
            ifm_active: 0,
            ifm_count: 0,
            ifm_ulist: std::ptr::null_mut(),
        };
        for (idx, &b) in bytes.iter().enumerate() {
            req.ifm_name[idx] = b as libc::c_char;
        }
        let rc = unsafe { libc::ioctl(sock, SIOCGIFMEDIA, &mut req) };
        if rc != 0 {
            return None;
        }
        let status = req.ifm_status;
        let active = req.ifm_active;
        let attached = (status & (IFM_AVALID | IFM_ACTIVE)) == (IFM_AVALID | IFM_ACTIVE);
        Some((attached, classify_bsd_media_word(active)))
    }

    pub(super) fn probe(
        hint_name: Option<&str>,
        _hint_index: Option<u32>,
    ) -> DesktopNetworkSnapshot {
        let sock = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
        if sock < 0 {
            return DesktopNetworkSnapshot::default();
        }
        struct FdGuard(libc::c_int);
        impl Drop for FdGuard {
            fn drop(&mut self) {
                unsafe {
                    libc::close(self.0);
                }
            }
        }
        let _guard = FdGuard(sock);

        if let Some(name) = hint_name.filter(|n| !n.is_empty() && !is_virtual_or_tunnel_name(n)) {
            if let Some((_, kind)) = query_media(sock, name) {
                if kind != NetworkType::Unknown {
                    return DesktopNetworkSnapshot {
                        signature: Some(name.to_string()),
                        network_type: kind,
                    };
                }
            }
        }

        // Scan active non-virtual interfaces with an assigned IPv4/IPv6 address
        // and attached physical link (`IFM_ACTIVE`), preferring Wired over Wifi
        // when both links are simultaneously up (matching macOS service order).
        let mut addrs: *mut libc::ifaddrs = std::ptr::null_mut();
        if unsafe { libc::getifaddrs(&mut addrs) } != 0 || addrs.is_null() {
            return DesktopNetworkSnapshot::default();
        }
        let mut candidates: Vec<(String, NetworkType)> = Vec::new();
        let mut cursor = addrs;
        while !cursor.is_null() {
            let ifa = unsafe { &*cursor };
            cursor = ifa.ifa_next;
            let flags = ifa.ifa_flags as libc::c_int;
            if (flags & libc::IFF_UP) == 0
                || (flags & libc::IFF_RUNNING) == 0
                || (flags & libc::IFF_LOOPBACK) != 0
                || (flags & libc::IFF_POINTOPOINT) != 0
                || ifa.ifa_addr.is_null()
            {
                continue;
            }
            let family = unsafe { (*ifa.ifa_addr).sa_family as libc::c_int };
            if family != libc::AF_INET && family != libc::AF_INET6 {
                continue;
            }
            let Ok(name) = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }.to_str() else {
                continue;
            };
            if is_virtual_or_tunnel_name(name) || candidates.iter().any(|(seen, _)| seen == name) {
                continue;
            }
            if let Some((true, kind)) = query_media(sock, name) {
                if kind != NetworkType::Unknown {
                    candidates.push((name.to_string(), kind));
                }
            }
        }
        unsafe { libc::freeifaddrs(addrs) };

        candidates.sort_by_key(|(name, kind)| {
            let rank = match kind {
                NetworkType::Wired => 0u8,
                NetworkType::Wifi => 1u8,
                _ => 2u8,
            };
            (rank, name.clone())
        });
        match candidates.into_iter().next() {
            Some((name, network_type)) => DesktopNetworkSnapshot {
                signature: Some(name),
                network_type,
            },
            None => DesktopNetworkSnapshot::default(),
        }
    }
}

#[cfg(target_os = "linux")]
mod os {
    use std::path::Path;

    use super::{
        is_virtual_or_tunnel_name, parse_linux_proc_default_iface, DesktopNetworkSnapshot,
        NetworkType,
    };

    fn classify_sysfs(iface: &str) -> NetworkType {
        let base = Path::new("/sys/class/net").join(iface);
        if !base.exists() {
            return NetworkType::Unknown;
        }
        if base.join("wireless").exists() || base.join("phy80211").exists() {
            NetworkType::Wifi
        } else {
            NetworkType::Wired
        }
    }

    pub(super) fn probe(
        hint_name: Option<&str>,
        _hint_index: Option<u32>,
    ) -> DesktopNetworkSnapshot {
        let iface = hint_name
            .filter(|n| !n.is_empty() && !is_virtual_or_tunnel_name(n))
            .map(str::to_string)
            .or_else(|| {
                std::fs::read_to_string("/proc/net/route")
                    .ok()
                    .and_then(|text| parse_linux_proc_default_iface(&text))
            });
        match iface {
            Some(name) => {
                let network_type = classify_sysfs(&name);
                DesktopNetworkSnapshot {
                    signature: Some(name),
                    network_type,
                }
            }
            None => DesktopNetworkSnapshot::default(),
        }
    }
}

#[cfg(windows)]
mod os {
    use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        FreeMibTable, GetAdaptersAddresses, GetIpForwardTable2, GAA_FLAG_SKIP_ANYCAST,
        GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH,
        MIB_IPFORWARD_TABLE2,
    };
    use windows_sys::Win32::Networking::WinSock::AF_INET;

    use super::{
        classify_windows_if_type, is_virtual_or_tunnel_name, DesktopNetworkSnapshot, NetworkType,
    };

    const OPER_STATUS_UP: i32 = 1;
    // IF_TYPE_PROP_VIRTUAL (53), IF_TYPE_TUNNEL (131), IF_TYPE_SOFTWARE_LOOPBACK (24)
    fn is_virtual_if_type(if_type: u32) -> bool {
        matches!(if_type, 24 | 53 | 131)
    }

    unsafe fn wide(ptr: *const u16) -> String {
        if ptr.is_null() {
            return String::new();
        }
        let mut len = 0usize;
        while *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }

    struct PhysAdapter {
        index: u32,
        alias: String,
        if_type: u32,
        metric: u32,
    }

    fn physical_adapters() -> Vec<PhysAdapter> {
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
        let mut size: u32 = 15 * 1024;
        let mut buffer: Vec<u64> = Vec::new();
        let mut rc = ERROR_BUFFER_OVERFLOW;
        for _ in 0..3 {
            buffer = vec![0u64; (size as usize).div_ceil(8)];
            rc = unsafe {
                GetAdaptersAddresses(
                    u32::from(AF_INET),
                    flags,
                    std::ptr::null(),
                    buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>(),
                    &mut size,
                )
            };
            if rc != ERROR_BUFFER_OVERFLOW {
                break;
            }
        }
        if rc != NO_ERROR {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut cur = buffer.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        unsafe {
            while !cur.is_null() {
                let a = &*cur;
                cur = a.Next;
                if a.OperStatus != OPER_STATUS_UP || is_virtual_if_type(a.IfType) {
                    continue;
                }
                let alias = wide(a.FriendlyName);
                let desc = wide(a.Description);
                let combined = format!("{alias} [{desc}]");
                if is_virtual_or_tunnel_name(&alias)
                    || crate::detect::is_tunnel_interface(&combined)
                {
                    continue;
                }
                out.push(PhysAdapter {
                    index: a.Anonymous1.Anonymous.IfIndex,
                    alias,
                    if_type: a.IfType,
                    metric: a.Ipv4Metric,
                });
            }
        }
        out
    }

    fn best_physical_default_route_index(adapters: &[PhysAdapter]) -> Option<u32> {
        let mut table: *mut MIB_IPFORWARD_TABLE2 = std::ptr::null_mut();
        let rc = unsafe { GetIpForwardTable2(AF_INET, &mut table) };
        if rc != NO_ERROR || table.is_null() {
            return None;
        }
        let mut best: Option<(u64, u32)> = None;
        unsafe {
            let rows =
                std::slice::from_raw_parts((*table).Table.as_ptr(), (*table).NumEntries as usize);
            for row in rows {
                let prefix = &row.DestinationPrefix;
                if prefix.Prefix.si_family != AF_INET || prefix.PrefixLength != 0 {
                    continue;
                }
                if prefix.Prefix.Ipv4.sin_addr.S_un.S_addr != 0 {
                    continue;
                }
                let Some(adapter) = adapters.iter().find(|a| a.index == row.InterfaceIndex) else {
                    continue;
                };
                let total_metric = u64::from(row.Metric) + u64::from(adapter.metric);
                if best.is_none_or(|(m, _)| total_metric < m) {
                    best = Some((total_metric, adapter.index));
                }
            }
            FreeMibTable(table.cast());
        }
        best.map(|(_, idx)| idx)
    }

    pub(super) fn probe(
        hint_name: Option<&str>,
        hint_index: Option<u32>,
    ) -> DesktopNetworkSnapshot {
        let adapters = physical_adapters();
        let chosen = hint_index
            .and_then(|idx| adapters.iter().find(|a| a.index == idx))
            .or_else(|| {
                hint_name
                    .and_then(|name| adapters.iter().find(|a| a.alias.eq_ignore_ascii_case(name)))
            })
            .or_else(|| {
                best_physical_default_route_index(&adapters)
                    .and_then(|idx| adapters.iter().find(|a| a.index == idx))
            });
        match chosen {
            Some(a) => DesktopNetworkSnapshot {
                signature: Some(format!("if#{}:{}", a.index, a.alias)),
                network_type: classify_windows_if_type(a.if_type),
            },
            None => DesktopNetworkSnapshot::default(),
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
mod os {
    use super::DesktopNetworkSnapshot;

    pub(super) fn probe(_: Option<&str>, _: Option<u32>) -> DesktopNetworkSnapshot {
        DesktopNetworkSnapshot::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_wake_detector_distinguishes_normal_jitter_from_sleep() {
        let interval = Duration::from_secs(30);
        assert!(!detected_system_wake(interval, None));
        assert!(!detected_system_wake(
            interval,
            Some(Duration::from_secs(30))
        ));
        assert!(!detected_system_wake(
            interval,
            Some(Duration::from_secs(44))
        ));
        assert!(detected_system_wake(
            interval,
            Some(Duration::from_secs(46))
        ));
        assert!(detected_system_wake(
            Duration::from_secs(5),
            Some(Duration::from_secs(120))
        ));
    }

    #[test]
    fn media_and_if_type_classifiers_map_wifi_wired_and_cellular() {
        // BSD if_media active words (e.g. 0x100030 = IFM_FDX | IFM_ETHER | IFM_1000_T;
        // 0x80 = IFM_IEEE80211).
        assert_eq!(classify_bsd_media_word(0x0010_0030), NetworkType::Wired);
        assert_eq!(classify_bsd_media_word(0x0000_0080), NetworkType::Wifi);
        assert_eq!(classify_bsd_media_word(0), NetworkType::Unknown);

        assert_eq!(classify_windows_if_type(71), NetworkType::Wifi);
        assert_eq!(classify_windows_if_type(6), NetworkType::Wired);
        assert_eq!(classify_windows_if_type(117), NetworkType::Wired);
        assert_eq!(classify_windows_if_type(243), NetworkType::Cellular);
        assert_eq!(classify_windows_if_type(53), NetworkType::Unknown);
    }

    #[test]
    fn linux_proc_route_picks_lowest_metric_physical_default_route() {
        let sample = "\
Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT
ppvpn0\t00000000\t00000000\t0001\t0\t0\t10\t00000080\t0\t0\t0
wlan0\t00000000\t0101A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0
eth0\t00000000\t0100A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0
eth1\t0001A8C0\t00000000\t0001\t0\t0\t50\t00FFFFFF\t0\t0\t0
";
        assert_eq!(
            parse_linux_proc_default_iface(sample).as_deref(),
            Some("eth0")
        );
    }
}
