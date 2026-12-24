//! Windows Filtering Platform (WFP) backend for Kill Switch.
//!
//! Uses a dedicated dynamic WFP session (`FWPM_SESSION_FLAG_DYNAMIC`),
//! dedicated Provider, and high-priority Sublayer (`0xFFFE`), completely
//! independent of `ppvpn-core`'s internal `strict_route` sublayer.
//!
//! Filter planning (`build_filter_specs`) compiles on all platforms so unit
//! and snapshot tests run in Linux CI as well as on Windows.

#![cfg_attr(not(any(windows, test)), allow(dead_code))]

use crate::killswitch::policy::{
    lan_v4_prefixes, lan_v6_prefixes, tun_v4_cidr, tun_v6_cidr, Ipv4Cidr, Ipv6Cidr,
    KillSwitchPolicy,
};
use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Dedicated high-priority sublayer weight (independent of `ppvpn-core`).
pub const SUBLAYER_WEIGHT: u16 = 0xFFFE;

/// WFP layer targeted by a filter specification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WfpLayer {
    AleAuthConnectV4,
    AleAuthConnectV6,
}

/// Filter action inside the Kill Switch sublayer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WfpAction {
    Permit { hard: bool },
    Block,
}

/// Logical condition attached to a [`WfpFilterSpec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WfpCondition {
    ServiceAppId,
    LoopbackFlag,
    LocalInterfaceIndex(u32),
    Protocol(u8),
    LocalPort(u16),
    RemotePort(u16),
    RemoteV4(Ipv4Cidr),
    RemoteV6(Ipv6Cidr),
}

/// Portable specification of one WFP filter rule, verified by unit tests on
/// every platform and translated directly to `FWPM_FILTER0` on Windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WfpFilterSpec {
    pub name: &'static str,
    pub layer: WfpLayer,
    pub weight: u8,
    pub action: WfpAction,
    pub conditions: Vec<WfpCondition>,
}

const PROTO_ICMP: u8 = 1;
const PROTO_TCP: u8 = 6;
const PROTO_UDP: u8 = 17;
const PROTO_ICMPV6: u8 = 58;

/// Builds the complete ordered set of WFP filter specifications for `policy`.
///
/// Weights inside the Kill Switch sublayer (higher wins):
/// - `15`: Permit (hard) `ppvpn-service.exe` (`ALE_APP_ID`)
/// - `14`: Permit Loopback (`IS_LOOPBACK` + `127.0.0.0/8` / `::1/128`)
/// - `13`: Permit active TUN interface (`LOCAL_INTERFACE_INDEX`, when up)
/// - `12`: Permit DHCPv4, DHCPv6, IPv6 NDP (ICMPv6 133–136)
/// - `11`: Permit candidate ingress endpoints (IP + port TCP/UDP, ICMP/ICMPv6)
/// - `10`: Block TUN own subnets (`10.60.159.88/30`, `fde2:ec40:9312:c7fd::/126`)
/// - `9`:  Block unmanaged DNS (TCP/UDP port 53 & 853)
/// - `8`:  Permit carved private/LAN/link-local/multicast/broadcast subnets
/// - `1`:  Block all remaining outbound IPv4 and IPv6
pub fn build_filter_specs(
    policy: &KillSwitchPolicy,
    tun_if_index: Option<u32>,
) -> Vec<WfpFilterSpec> {
    let mut specs = Vec::new();
    let both_layers = [WfpLayer::AleAuthConnectV4, WfpLayer::AleAuthConnectV6];

    // 15: ppvpn-service.exe itself (hard permit).
    for layer in both_layers {
        specs.push(WfpFilterSpec {
            name: "ppvpn-killswitch-allow-service",
            layer,
            weight: 15,
            action: WfpAction::Permit { hard: true },
            conditions: vec![WfpCondition::ServiceAppId],
        });
    }

    // 14: Loopback (flag + explicit 127.0.0.0/8 & ::1/128).
    for layer in both_layers {
        specs.push(WfpFilterSpec {
            name: "ppvpn-killswitch-allow-loopback-flag",
            layer,
            weight: 14,
            action: WfpAction::Permit { hard: false },
            conditions: vec![WfpCondition::LoopbackFlag],
        });
    }
    specs.push(WfpFilterSpec {
        name: "ppvpn-killswitch-allow-loopback-v4",
        layer: WfpLayer::AleAuthConnectV4,
        weight: 14,
        action: WfpAction::Permit { hard: false },
        conditions: vec![WfpCondition::RemoteV4(Ipv4Cidr {
            addr: Ipv4Addr::new(127, 0, 0, 0),
            prefix_len: 8,
        })],
    });
    specs.push(WfpFilterSpec {
        name: "ppvpn-killswitch-allow-loopback-v6",
        layer: WfpLayer::AleAuthConnectV6,
        weight: 14,
        action: WfpAction::Permit { hard: false },
        conditions: vec![WfpCondition::RemoteV6(Ipv6Cidr {
            addr: Ipv6Addr::LOCALHOST,
            prefix_len: 128,
        })],
    });

    // 13: Active TUN interface (only while core is up).
    if let Some(index) = tun_if_index {
        for layer in both_layers {
            specs.push(WfpFilterSpec {
                name: "ppvpn-killswitch-allow-tun",
                layer,
                weight: 13,
                action: WfpAction::Permit { hard: false },
                conditions: vec![WfpCondition::LocalInterfaceIndex(index)],
            });
        }
    }

    // 12: DHCPv4, DHCPv6, IPv6 NDP (ICMPv6 types 133-136).
    specs.push(WfpFilterSpec {
        name: "ppvpn-killswitch-allow-dhcpv4",
        layer: WfpLayer::AleAuthConnectV4,
        weight: 12,
        action: WfpAction::Permit { hard: false },
        conditions: vec![
            WfpCondition::Protocol(PROTO_UDP),
            WfpCondition::LocalPort(68),
            WfpCondition::RemotePort(67),
        ],
    });
    specs.push(WfpFilterSpec {
        name: "ppvpn-killswitch-allow-dhcpv6",
        layer: WfpLayer::AleAuthConnectV6,
        weight: 12,
        action: WfpAction::Permit { hard: false },
        conditions: vec![
            WfpCondition::Protocol(PROTO_UDP),
            WfpCondition::LocalPort(546),
            WfpCondition::RemotePort(547),
        ],
    });
    for icmpv6_type in 133u16..=136u16 {
        specs.push(WfpFilterSpec {
            name: "ppvpn-killswitch-allow-ndp",
            layer: WfpLayer::AleAuthConnectV6,
            weight: 12,
            action: WfpAction::Permit { hard: false },
            conditions: vec![
                WfpCondition::Protocol(PROTO_ICMPV6),
                WfpCondition::LocalPort(icmpv6_type),
            ],
        });
    }

    // 11: Candidate ingress endpoints (TCP/UDP to IP+port, ICMP/ICMPv6 to IP).
    let mut ingress_ips = BTreeSet::new();
    for ep in &policy.ingresses {
        ingress_ips.insert(ep.ip);
        for proto in [PROTO_TCP, PROTO_UDP] {
            match ep.ip {
                IpAddr::V4(v4) => specs.push(WfpFilterSpec {
                    name: "ppvpn-killswitch-allow-ingress-v4",
                    layer: WfpLayer::AleAuthConnectV4,
                    weight: 11,
                    action: WfpAction::Permit { hard: false },
                    conditions: vec![
                        WfpCondition::Protocol(proto),
                        WfpCondition::RemoteV4(Ipv4Cidr {
                            addr: v4,
                            prefix_len: 32,
                        }),
                        WfpCondition::RemotePort(ep.port),
                    ],
                }),
                IpAddr::V6(v6) => specs.push(WfpFilterSpec {
                    name: "ppvpn-killswitch-allow-ingress-v6",
                    layer: WfpLayer::AleAuthConnectV6,
                    weight: 11,
                    action: WfpAction::Permit { hard: false },
                    conditions: vec![
                        WfpCondition::Protocol(proto),
                        WfpCondition::RemoteV6(Ipv6Cidr {
                            addr: v6,
                            prefix_len: 128,
                        }),
                        WfpCondition::RemotePort(ep.port),
                    ],
                }),
            }
        }
    }
    for ip in ingress_ips {
        match ip {
            IpAddr::V4(v4) => specs.push(WfpFilterSpec {
                name: "ppvpn-killswitch-allow-ingress-icmp-v4",
                layer: WfpLayer::AleAuthConnectV4,
                weight: 11,
                action: WfpAction::Permit { hard: false },
                conditions: vec![
                    WfpCondition::Protocol(PROTO_ICMP),
                    WfpCondition::RemoteV4(Ipv4Cidr {
                        addr: v4,
                        prefix_len: 32,
                    }),
                ],
            }),
            IpAddr::V6(v6) => specs.push(WfpFilterSpec {
                name: "ppvpn-killswitch-allow-ingress-icmp-v6",
                layer: WfpLayer::AleAuthConnectV6,
                weight: 11,
                action: WfpAction::Permit { hard: false },
                conditions: vec![
                    WfpCondition::Protocol(PROTO_ICMPV6),
                    WfpCondition::RemoteV6(Ipv6Cidr {
                        addr: v6,
                        prefix_len: 128,
                    }),
                ],
            }),
        }
    }

    // 10: Explicitly block TUN's own subnets on non-TUN interfaces.
    specs.push(WfpFilterSpec {
        name: "ppvpn-killswitch-block-tun-subnet-v4",
        layer: WfpLayer::AleAuthConnectV4,
        weight: 10,
        action: WfpAction::Block,
        conditions: vec![WfpCondition::RemoteV4(tun_v4_cidr())],
    });
    specs.push(WfpFilterSpec {
        name: "ppvpn-killswitch-block-tun-subnet-v6",
        layer: WfpLayer::AleAuthConnectV6,
        weight: 10,
        action: WfpAction::Block,
        conditions: vec![WfpCondition::RemoteV6(tun_v6_cidr())],
    });

    // 9: Block unmanaged plaintext & encrypted DNS (port 53 & 853).
    for layer in both_layers {
        for proto in [PROTO_UDP, PROTO_TCP] {
            for port in [53u16, 853u16] {
                specs.push(WfpFilterSpec {
                    name: "ppvpn-killswitch-block-dns",
                    layer,
                    weight: 9,
                    action: WfpAction::Block,
                    conditions: vec![
                        WfpCondition::Protocol(proto),
                        WfpCondition::RemotePort(port),
                    ],
                });
            }
        }
    }

    // 8: Carved private / LAN / link-local / multicast / broadcast subnets.
    for cidr in lan_v4_prefixes() {
        specs.push(WfpFilterSpec {
            name: "ppvpn-killswitch-allow-lan-v4",
            layer: WfpLayer::AleAuthConnectV4,
            weight: 8,
            action: WfpAction::Permit { hard: false },
            conditions: vec![WfpCondition::RemoteV4(cidr)],
        });
    }
    for cidr in lan_v6_prefixes() {
        specs.push(WfpFilterSpec {
            name: "ppvpn-killswitch-allow-lan-v6",
            layer: WfpLayer::AleAuthConnectV6,
            weight: 8,
            action: WfpAction::Permit { hard: false },
            conditions: vec![WfpCondition::RemoteV6(cidr)],
        });
    }

    // 1: Block all remaining outbound IPv4 and IPv6 traffic.
    for layer in both_layers {
        specs.push(WfpFilterSpec {
            name: "ppvpn-killswitch-block-all",
            layer,
            weight: 1,
            action: WfpAction::Block,
            conditions: Vec::new(),
        });
    }

    specs
}

#[cfg(windows)]
mod platform {
    use super::*;
    use crate::killswitch::wfp_sys as sys;
    use anyhow::{anyhow, Result};
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use winapi::shared::guiddef::GUID;
    use winapi::um::winnt::HANDLE;

    const PROVIDER_KEY: GUID = sys::guid(
        0x7a42_8f91,
        0x3b6c,
        0x4d1e,
        [0x9a, 0x2f, 0x5c, 0x8e, 0x11, 0x4b, 0x67, 0x01],
    );
    const SUBLAYER_KEY: GUID = sys::guid(
        0x7a42_8f91,
        0x3b6c,
        0x4d1e,
        [0x9a, 0x2f, 0x5c, 0x8e, 0x11, 0x4b, 0x67, 0x02],
    );

    fn wide(text: &str) -> Vec<u16> {
        OsStr::new(text)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn check(op: &str, code: u32) -> Result<()> {
        if code == 0 {
            Ok(())
        } else {
            Err(anyhow!("{op} failed with Win32 error 0x{code:08x}"))
        }
    }

    fn resolve_interface_index(alias: &str) -> Result<u32> {
        let alias_w = wide(alias);
        let mut luid: u64 = 0;
        check("ConvertInterfaceAliasToLuid", unsafe {
            sys::ConvertInterfaceAliasToLuid(alias_w.as_ptr(), &mut luid)
        })?;
        let mut index: u32 = 0;
        check("ConvertInterfaceLuidToIndex", unsafe {
            sys::ConvertInterfaceLuidToIndex(&luid, &mut index)
        })?;
        if index == 0 {
            return Err(anyhow!("TUN interface {alias:?} has index 0"));
        }
        Ok(index)
    }

    pub struct WfpFirewall {
        engine: HANDLE,
        filter_ids: Vec<u64>,
    }

    // SAFETY: `WfpFirewall` is only accessed under the service's `CoreManager` mutex.
    unsafe impl Send for WfpFirewall {}

    impl Drop for WfpFirewall {
        fn drop(&mut self) {
            let _ = self.close_engine();
        }
    }

    impl WfpFirewall {
        pub fn new() -> Self {
            Self {
                engine: std::ptr::null_mut(),
                filter_ids: Vec::new(),
            }
        }

        fn ensure_session(&mut self) -> Result<bool> {
            if !self.engine.is_null() {
                return Ok(false);
            }
            let mut session_name = wide("PPVPN Kill Switch Session");
            let display = sys::FWPM_DISPLAY_DATA0 {
                name: session_name.as_mut_ptr(),
                description: std::ptr::null_mut(),
            };
            let session = sys::FWPM_SESSION0 {
                sessionKey: unsafe { std::mem::zeroed() },
                displayData: display,
                flags: sys::FWPM_SESSION_FLAG_DYNAMIC,
                txnWaitTimeoutInMSec: 0,
                processId: 0,
                sid: std::ptr::null_mut(),
                username: std::ptr::null_mut(),
                kernelMode: 0,
            };
            let mut engine: HANDLE = std::ptr::null_mut();
            check("FwpmEngineOpen0", unsafe {
                sys::FwpmEngineOpen0(
                    std::ptr::null(),
                    sys::RPC_C_AUTHN_WINNT,
                    std::ptr::null_mut(),
                    &session,
                    &mut engine,
                )
            })?;
            self.engine = engine;

            let setup = (|| -> Result<()> {
                let mut prov_name = wide("PPVPN Kill Switch Provider");
                let provider = sys::FWPM_PROVIDER0 {
                    providerKey: PROVIDER_KEY,
                    displayData: sys::FWPM_DISPLAY_DATA0 {
                        name: prov_name.as_mut_ptr(),
                        description: std::ptr::null_mut(),
                    },
                    flags: 0,
                    providerData: sys::FWP_BYTE_BLOB {
                        size: 0,
                        data: std::ptr::null_mut(),
                    },
                    serviceName: std::ptr::null_mut(),
                };
                check("FwpmProviderAdd0", unsafe {
                    sys::FwpmProviderAdd0(engine, &provider, std::ptr::null_mut())
                })?;

                let mut sub_name = wide("PPVPN Kill Switch Sublayer");
                let mut provider_key = PROVIDER_KEY;
                let sublayer = sys::FWPM_SUBLAYER0 {
                    subLayerKey: SUBLAYER_KEY,
                    displayData: sys::FWPM_DISPLAY_DATA0 {
                        name: sub_name.as_mut_ptr(),
                        description: std::ptr::null_mut(),
                    },
                    flags: 0,
                    providerKey: &mut provider_key,
                    providerData: sys::FWP_BYTE_BLOB {
                        size: 0,
                        data: std::ptr::null_mut(),
                    },
                    weight: SUBLAYER_WEIGHT,
                };
                check("FwpmSubLayerAdd0", unsafe {
                    sys::FwpmSubLayerAdd0(engine, &sublayer, std::ptr::null_mut())
                })?;
                Ok(())
            })();

            if let Err(err) = setup {
                let _ = self.close_engine();
                return Err(err);
            }
            Ok(true)
        }

        fn close_engine(&mut self) -> Result<()> {
            let engine = std::mem::replace(&mut self.engine, std::ptr::null_mut());
            self.filter_ids.clear();
            if engine.is_null() {
                return Ok(());
            }
            check("FwpmEngineClose0", unsafe { sys::FwpmEngineClose0(engine) })
        }

        fn add_filter(
            engine: HANDLE,
            app_id: *mut sys::FWP_BYTE_BLOB,
            spec: &WfpFilterSpec,
        ) -> Result<u64> {
            let mut v4_storage: Vec<sys::FWP_V4_ADDR_AND_MASK> = Vec::new();
            let mut v6_storage: Vec<sys::FWP_V6_ADDR_AND_MASK> = Vec::new();
            for cond in &spec.conditions {
                match cond {
                    WfpCondition::RemoteV4(cidr) => v4_storage.push(sys::FWP_V4_ADDR_AND_MASK {
                        addr: u32::from(cidr.addr),
                        mask: cidr.mask_u32(),
                    }),
                    WfpCondition::RemoteV6(cidr) => v6_storage.push(sys::FWP_V6_ADDR_AND_MASK {
                        addr: cidr.addr.octets(),
                        prefixLength: cidr.prefix_len,
                    }),
                    _ => {}
                }
            }

            let mut v4_idx = 0usize;
            let mut v6_idx = 0usize;
            let mut raw_conds: Vec<sys::FWPM_FILTER_CONDITION0> =
                Vec::with_capacity(spec.conditions.len());
            for cond in &spec.conditions {
                let raw = match *cond {
                    WfpCondition::ServiceAppId => sys::FWPM_FILTER_CONDITION0 {
                        fieldKey: sys::FWPM_CONDITION_ALE_APP_ID,
                        matchType: sys::FWP_MATCH_EQUAL,
                        conditionValue: sys::FWP_VALUE0 {
                            r#type: sys::FWP_BYTE_BLOB_TYPE,
                            value: sys::FWP_VALUE0_DATA { byteBlob: app_id },
                        },
                    },
                    WfpCondition::LoopbackFlag => sys::FWPM_FILTER_CONDITION0 {
                        fieldKey: sys::FWPM_CONDITION_FLAGS,
                        matchType: sys::FWP_MATCH_FLAGS_ALL_SET,
                        conditionValue: sys::FWP_VALUE0 {
                            r#type: sys::FWP_UINT32,
                            value: sys::FWP_VALUE0_DATA {
                                uint32: sys::FWP_CONDITION_FLAG_IS_LOOPBACK,
                            },
                        },
                    },
                    WfpCondition::LocalInterfaceIndex(idx) => sys::FWPM_FILTER_CONDITION0 {
                        fieldKey: sys::FWPM_CONDITION_LOCAL_INTERFACE_INDEX,
                        matchType: sys::FWP_MATCH_EQUAL,
                        conditionValue: sys::FWP_VALUE0 {
                            r#type: sys::FWP_UINT32,
                            value: sys::FWP_VALUE0_DATA { uint32: idx },
                        },
                    },
                    WfpCondition::Protocol(proto) => sys::FWPM_FILTER_CONDITION0 {
                        fieldKey: sys::FWPM_CONDITION_IP_PROTOCOL,
                        matchType: sys::FWP_MATCH_EQUAL,
                        conditionValue: sys::FWP_VALUE0 {
                            r#type: sys::FWP_UINT8,
                            value: sys::FWP_VALUE0_DATA { uint8: proto },
                        },
                    },
                    WfpCondition::LocalPort(port) => sys::FWPM_FILTER_CONDITION0 {
                        fieldKey: sys::FWPM_CONDITION_IP_LOCAL_PORT,
                        matchType: sys::FWP_MATCH_EQUAL,
                        conditionValue: sys::FWP_VALUE0 {
                            r#type: sys::FWP_UINT16,
                            value: sys::FWP_VALUE0_DATA { uint16: port },
                        },
                    },
                    WfpCondition::RemotePort(port) => sys::FWPM_FILTER_CONDITION0 {
                        fieldKey: sys::FWPM_CONDITION_IP_REMOTE_PORT,
                        matchType: sys::FWP_MATCH_EQUAL,
                        conditionValue: sys::FWP_VALUE0 {
                            r#type: sys::FWP_UINT16,
                            value: sys::FWP_VALUE0_DATA { uint16: port },
                        },
                    },
                    WfpCondition::RemoteV4(_) => {
                        let ptr = &mut v4_storage[v4_idx] as *mut sys::FWP_V4_ADDR_AND_MASK;
                        v4_idx += 1;
                        sys::FWPM_FILTER_CONDITION0 {
                            fieldKey: sys::FWPM_CONDITION_IP_REMOTE_ADDRESS,
                            matchType: sys::FWP_MATCH_EQUAL,
                            conditionValue: sys::FWP_VALUE0 {
                                r#type: sys::FWP_V4_ADDR_MASK,
                                value: sys::FWP_VALUE0_DATA { v4AddrMask: ptr },
                            },
                        }
                    }
                    WfpCondition::RemoteV6(_) => {
                        let ptr = &mut v6_storage[v6_idx] as *mut sys::FWP_V6_ADDR_AND_MASK;
                        v6_idx += 1;
                        sys::FWPM_FILTER_CONDITION0 {
                            fieldKey: sys::FWPM_CONDITION_IP_REMOTE_ADDRESS,
                            matchType: sys::FWP_MATCH_EQUAL,
                            conditionValue: sys::FWP_VALUE0 {
                                r#type: sys::FWP_V6_ADDR_MASK,
                                value: sys::FWP_VALUE0_DATA { v6AddrMask: ptr },
                            },
                        }
                    }
                };
                raw_conds.push(raw);
            }

            let mut name_w = wide(spec.name);
            let mut provider_key = PROVIDER_KEY;
            let (action_type, flags) = match spec.action {
                WfpAction::Permit { hard: true } => (
                    sys::FWP_ACTION_PERMIT,
                    sys::FWPM_FILTER_FLAG_CLEAR_ACTION_RIGHT,
                ),
                WfpAction::Permit { hard: false } => (sys::FWP_ACTION_PERMIT, 0),
                WfpAction::Block => (sys::FWP_ACTION_BLOCK, 0),
            };
            let layer_key = match spec.layer {
                WfpLayer::AleAuthConnectV4 => sys::FWPM_LAYER_ALE_AUTH_CONNECT_V4,
                WfpLayer::AleAuthConnectV6 => sys::FWPM_LAYER_ALE_AUTH_CONNECT_V6,
            };
            let filter = sys::FWPM_FILTER0 {
                filterKey: unsafe { std::mem::zeroed() },
                displayData: sys::FWPM_DISPLAY_DATA0 {
                    name: name_w.as_mut_ptr(),
                    description: std::ptr::null_mut(),
                },
                flags,
                providerKey: &mut provider_key,
                providerData: sys::FWP_BYTE_BLOB {
                    size: 0,
                    data: std::ptr::null_mut(),
                },
                layerKey: layer_key,
                subLayerKey: SUBLAYER_KEY,
                weight: sys::FWP_VALUE0 {
                    r#type: sys::FWP_UINT8,
                    value: sys::FWP_VALUE0_DATA { uint8: spec.weight },
                },
                numFilterConditions: raw_conds.len() as u32,
                filterCondition: if raw_conds.is_empty() {
                    std::ptr::null_mut()
                } else {
                    raw_conds.as_mut_ptr()
                },
                action: sys::FWPM_ACTION0 {
                    r#type: action_type,
                    filterType: unsafe { std::mem::zeroed() },
                },
                context: sys::FWPM_FILTER0_CONTEXT { rawContext: 0 },
                reserved: std::ptr::null_mut(),
                filterId: 0,
                effectiveWeight: unsafe { std::mem::zeroed() },
            };

            let mut id: u64 = 0;
            check(spec.name, unsafe {
                sys::FwpmFilterAdd0(engine, &filter, std::ptr::null_mut(), &mut id)
            })?;
            Ok(id)
        }
    }

    impl crate::killswitch::FirewallBackend for WfpFirewall {
        fn apply(&mut self, policy: &KillSwitchPolicy) -> Result<()> {
            let tun_if_index = match policy.tun_interface.as_deref() {
                Some(alias) => Some(resolve_interface_index(alias)?),
                None => None,
            };
            let specs = build_filter_specs(policy, tun_if_index);
            let newly_opened = self.ensure_session()?;

            let exe = std::env::current_exe()?;
            let exe_w = wide(&exe.to_string_lossy());
            let mut app_id: *mut sys::FWP_BYTE_BLOB = std::ptr::null_mut();
            if let Err(err) = check("FwpmGetAppIdFromFileName0", unsafe {
                sys::FwpmGetAppIdFromFileName0(exe_w.as_ptr(), &mut app_id)
            }) {
                if newly_opened {
                    let _ = self.close_engine();
                }
                return Err(err);
            }

            let engine = self.engine;
            let applied = (|| -> Result<Vec<u64>> {
                check("FwpmTransactionBegin0", unsafe {
                    sys::FwpmTransactionBegin0(engine, 0)
                })?;
                let inner = (|| -> Result<Vec<u64>> {
                    for &old_id in &self.filter_ids {
                        let _ = unsafe { sys::FwpmFilterDeleteById0(engine, old_id) };
                    }
                    let mut new_ids = Vec::with_capacity(specs.len());
                    for spec in &specs {
                        new_ids.push(Self::add_filter(engine, app_id, spec)?);
                    }
                    Ok(new_ids)
                })();
                match inner {
                    Ok(new_ids) => {
                        check("FwpmTransactionCommit0", unsafe {
                            sys::FwpmTransactionCommit0(engine)
                        })?;
                        Ok(new_ids)
                    }
                    Err(err) => {
                        let _ = unsafe { sys::FwpmTransactionAbort0(engine) };
                        Err(err)
                    }
                }
            })();

            unsafe {
                sys::FwpmFreeMemory0(&mut app_id as *mut _ as *mut *mut std::ffi::c_void);
            }

            match applied {
                Ok(new_ids) => {
                    self.filter_ids = new_ids;
                    Ok(())
                }
                Err(err) => {
                    if newly_opened {
                        let _ = self.close_engine();
                    }
                    Err(err)
                }
            }
        }

        fn disarm(&mut self) -> Result<()> {
            self.close_engine()
        }
    }
}

#[cfg(windows)]
pub use platform::WfpFirewall;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::killswitch::policy::IngressEndpoint;

    #[test]
    fn wfp_filter_specs_cover_allowlist_dns_block_tun_carve_and_default_deny() {
        let policy = KillSwitchPolicy {
            tun_interface: Some("PPVPN".into()),
            ingresses: vec![
                IngressEndpoint {
                    ip: "203.0.113.10".parse().unwrap(),
                    port: 443,
                },
                IngressEndpoint {
                    ip: "2001:db8::20".parse().unwrap(),
                    port: 8443,
                },
            ],
        };
        let specs = build_filter_specs(&policy, Some(17));

        // Service hard-permit at top weight (15) for v4 & v6.
        assert_eq!(
            specs
                .iter()
                .filter(|s| s.weight == 15
                    && s.action == WfpAction::Permit { hard: true }
                    && s.conditions == vec![WfpCondition::ServiceAppId])
                .count(),
            2
        );

        // Active TUN interface permit at weight 13 for v4 & v6.
        assert_eq!(
            specs
                .iter()
                .filter(|s| s.weight == 13
                    && s.conditions == vec![WfpCondition::LocalInterfaceIndex(17)])
                .count(),
            2
        );

        // DHCPv4, DHCPv6, and NDP types 133-136 at weight 12.
        assert!(specs
            .iter()
            .any(|s| s.name == "ppvpn-killswitch-allow-dhcpv4" && s.weight == 12));
        assert!(specs
            .iter()
            .any(|s| s.name == "ppvpn-killswitch-allow-dhcpv6" && s.weight == 12));
        assert_eq!(
            specs
                .iter()
                .filter(|s| s.name == "ppvpn-killswitch-allow-ndp" && s.weight == 12)
                .count(),
            4
        );

        // Candidate ingresses permitted at weight 11 (TCP + UDP + ICMP per family).
        assert_eq!(
            specs
                .iter()
                .filter(|s| s.weight == 11 && s.name.starts_with("ppvpn-killswitch-allow-ingress"))
                .count(),
            6
        );

        // TUN own subnets explicitly blocked at weight 10 (> LAN weight 8).
        assert!(specs.iter().any(|s| s.weight == 10
            && s.action == WfpAction::Block
            && s.conditions == vec![WfpCondition::RemoteV4(tun_v4_cidr())]));
        assert!(specs.iter().any(|s| s.weight == 10
            && s.action == WfpAction::Block
            && s.conditions == vec![WfpCondition::RemoteV6(tun_v6_cidr())]));

        // Unmanaged DNS (53 & 853, TCP & UDP, v4 & v6 = 8 filters) blocked at weight 9 (> LAN weight 8).
        assert_eq!(
            specs
                .iter()
                .filter(|s| s.name == "ppvpn-killswitch-block-dns"
                    && s.weight == 9
                    && s.action == WfpAction::Block)
                .count(),
            8
        );

        // LAN prefixes at weight 8 never include TUN's own subnets.
        assert!(specs
            .iter()
            .any(|s| s.name == "ppvpn-killswitch-allow-lan-v4" && s.weight == 8));
        assert!(specs
            .iter()
            .any(|s| s.name == "ppvpn-killswitch-allow-lan-v6" && s.weight == 8));

        // Catch-all block at weight 1 for both v4 & v6.
        assert_eq!(
            specs
                .iter()
                .filter(|s| s.name == "ppvpn-killswitch-block-all"
                    && s.weight == 1
                    && s.action == WfpAction::Block
                    && s.conditions.is_empty())
                .count(),
            2
        );

        // Without active TUN interface, no weight-13 TUN permit rules exist.
        let without_tun = build_filter_specs(
            &KillSwitchPolicy {
                tun_interface: None,
                ..policy
            },
            None,
        );
        assert!(!without_tun.iter().any(|s| s.weight == 13));
    }
}
