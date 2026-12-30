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
fn linux_parser_detects_policy_routed_tun_split_routes_and_picks_lowest_metric() {
    // Main table has no default route on ppvpn0, but ppvpn0 is IFF_UP (policy routing).
    let v4 = "\
Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT
wlan0\t00000000\t0101A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0
eth0\t00000000\t0100A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0
";
    let (chosen, virtual_active) =
        parse_linux_default_routes_and_interfaces(v4, "", &["eth0".into(), "ppvpn0".into()]);
    assert_eq!(chosen.as_deref(), Some("eth0"));
    assert!(virtual_active);

    // Split IPv4 route (0.0.0.0/1 in LE hex: mask 00000080) marks virtual active.
    let split_v4 = "\
Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT
tun9\t00000000\t00000000\t0001\t0\t0\t5\t00000080\t0\t0\t0
eth0\t00000000\t0100A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0
";
    let (chosen, virtual_active) = parse_linux_default_routes_and_interfaces(split_v4, "", &[]);
    assert_eq!(chosen.as_deref(), Some("eth0"));
    assert!(virtual_active);

    // Split IPv6 route 2000::/3 marks virtual active.
    let split_v6 = "20000000000000000000000000000000 03 00000000000000000000000000000000 00 00000000000000000000000000000000 00000064 00000001 00000000 00000001 tun0\n";
    let (chosen, virtual_active) = parse_linux_default_routes_and_interfaces(v4, split_v6, &[]);
    assert_eq!(chosen.as_deref(), Some("eth0"));
    assert!(virtual_active);

    // TUN-only main table returns no physical default.
    let tun_only = "\
Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT
ppvpn0\t00000000\t00000000\t0001\t0\t0\t10\t00000000\t0\t0\t0
";
    let (chosen, virtual_active) = parse_linux_default_routes_and_interfaces(tun_only, "", &[]);
    assert_eq!(chosen, None);
    assert!(virtual_active);
}

fn darwin_default_route_msg(if_index: u16, flags: i32) -> Vec<u8> {
    let mut dst = [0u8; 16];
    dst[0] = 16;
    dst[1] = 2; // AF_INET
    let mut msg = vec![0u8; 92 + dst.len()];
    let len = msg.len() as u16;
    msg[0..2].copy_from_slice(&len.to_ne_bytes());
    msg[4..6].copy_from_slice(&if_index.to_ne_bytes());
    msg[8..12].copy_from_slice(&flags.to_ne_bytes());
    msg[12..16].copy_from_slice(&1i32.to_ne_bytes()); // RTA_DST
    msg[92..].copy_from_slice(&dst);
    msg
}

#[test]
fn darwin_parser_prefers_unscoped_primary_physical_route_over_scoped_secondary() {
    const RTF_UP: i32 = 0x1;
    const RTF_IFSCOPE: i32 = 0x100_0000;
    let mut buf = Vec::new();
    // Secondary interface appears first, but has RTF_IFSCOPE.
    buf.extend_from_slice(&darwin_default_route_msg(5, RTF_UP | RTF_IFSCOPE));
    // utun appears as virtual default.
    buf.extend_from_slice(&darwin_default_route_msg(12, RTF_UP));
    // Primary physical interface is unscoped.
    buf.extend_from_slice(&darwin_default_route_msg(7, RTF_UP));

    let snap = parse_darwin_default_routes(&buf, |idx| match idx {
        5 => Some("en8".into()),
        7 => Some("en0".into()),
        12 => Some("utun4".into()),
        _ => None,
    });
    assert_eq!(
        snap.physical_default,
        Some(PhysicalInterface {
            name: "en0".into(),
            index: 7,
        })
    );
    assert!(snap.default_route_is_virtual);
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

#[test]
fn resolve_bootstrap_egress_honors_override_and_rejects_virtual_names() {
    let policy = PhysicalBindPolicy::default();
    policy.set_test_snapshot(Some(PhysicalNetSnapshot {
        physical_default: None,
        default_route_is_virtual: true,
    }));
    policy.set_interface_override(Some("en0".into()));
    assert_eq!(
        policy.resolve_bootstrap_egress().unwrap(),
        (Some("en0".into()), true)
    );
    policy.set_interface_override(Some("utun4".into()));
    assert_eq!(
        policy.resolve_bootstrap_egress().unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    policy.set_interface_override(None);
    assert_eq!(policy.resolve_bootstrap_egress().unwrap(), (None, true));
}
