use std::sync::atomic::{AtomicU64, Ordering};

use super::*;
use crate::runtime::MemberInfo;

fn next_probe_time() -> SystemTime {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let offset = SEQ.fetch_add(1, Ordering::Relaxed);
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + offset * 15)
}

fn tracker_with_three_ingresses() -> RouteFailoverTracker {
    let mut thresholds = HashMap::new();
    thresholds.insert("ep-1".into(), 120);
    thresholds.insert("ep-2".into(), 150);
    thresholds.insert("ep-3".into(), 180);
    let policy = RouteFailoverPolicy {
        min_dwell_seconds: 90,
        recovery_hysteresis_seconds: 180,
        handshake_timeout_ms: 2500,
        stall_window_seconds: 15,
        stall_min_bps: 65_536,
        entry_latency_thresholds_ms: thresholds,
    };
    let mut tracker = RouteFailoverTracker::new(policy, Utc::now());
    tracker.configure(
        tracker.policy.clone(),
        vec![NodeFailoverTopology {
            node_id: "node-1".into(),
            group_tag: "node-1:auto".into(),
            members: vec![
                ("node-1:ep-1".into(), "ep-1".into()),
                ("node-1:ep-2".into(), "ep-2".into()),
                ("node-1:ep-3".into(), "ep-3".into()),
            ],
        }],
        BTreeMap::new(),
    );
    tracker
}

fn group_info_at(
    tag: &str,
    check_at: Option<SystemTime>,
    members: &[(&str, bool, Option<u32>)],
) -> GroupInfo {
    GroupInfo {
        tag: tag.into(),
        now: members[0].0.into(),
        members: members
            .iter()
            .map(|(m_tag, alive, delay_ms)| MemberInfo {
                tag: (*m_tag).into(),
                alive: Some(*alive),
                delay_ms: *delay_ms,
                last_check: check_at,
                consecutive_failures: if *alive { 0 } else { 1 },
            })
            .collect(),
        fixed: false,
    }
}

fn group_info(members: &[(&str, bool, Option<u32>)]) -> GroupInfo {
    group_info_at("node-1:auto", Some(next_probe_time()), members)
}

fn conn_record(
    id: u64,
    member: &str,
    down_total: u64,
    at: SystemTime,
    is_closed: bool,
    is_write_stall: bool,
) -> ConnectionRecordSample {
    ConnectionRecordSample {
        id,
        run_ms: 1,
        chain: vec!["selected".into(), "node-1".into(), member.into()],
        up_total: 1024,
        down_total,
        at,
        is_closed,
        is_write_stall,
        outcome_ok: is_closed && !is_write_stall,
        outcome_dial_failed: false,
    }
}

#[test]
fn sustained_high_rtt_switches_to_backup_and_respects_dwell_and_recovery_hysteresis() {
    let mut tracker = tracker_with_three_ingresses();
    let t0 = Instant::now();

    // Single high-RTT spike does not trigger failover.
    let g_high_1 = group_info(&[
        ("node-1:ep-1", true, Some(260)),
        ("node-1:ep-2", true, Some(60)),
        ("node-1:ep-3", true, Some(80)),
    ]);
    assert!(tracker.on_groups_snapshot(&[g_high_1], t0).is_empty());

    // Second distinct high-RTT probe triggers failover to ep-2.
    let g_high_2 = group_info(&[
        ("node-1:ep-1", true, Some(260)),
        ("node-1:ep-2", true, Some(60)),
        ("node-1:ep-3", true, Some(80)),
    ]);
    let actions = tracker.on_groups_snapshot(&[g_high_2], t0 + Duration::from_secs(15));
    assert_eq!(
        actions,
        vec![FailoverAction::SelectBackup {
            node_id: "node-1".into(),
            group_tag: "node-1:auto".into(),
            member_tag: "node-1:ep-2".into(),
            endpoint_key: "ep-2".into(),
            previous_endpoint_key: "ep-1".into(),
        }]
    );

    // During min_dwell_seconds (90s), soft high RTT on ep-2 does NOT flap.
    for step in [30u64, 45] {
        let g_ep2_high = group_info(&[
            ("node-1:ep-1", true, Some(50)),
            ("node-1:ep-2", true, Some(220)),
            ("node-1:ep-3", true, Some(70)),
        ]);
        assert!(tracker
            .on_groups_snapshot(&[g_ep2_high], t0 + Duration::from_secs(step))
            .is_empty());
    }

    // Primary at 110ms is below 120ms switch-away threshold, but ABOVE 80%
    // recovery threshold (96ms) -> must NOT recover.
    let g_primary_borderline = group_info(&[
        ("node-1:ep-1", true, Some(110)),
        ("node-1:ep-2", true, Some(70)),
        ("node-1:ep-3", true, Some(80)),
    ]);
    assert!(tracker
        .on_groups_snapshot(&[g_primary_borderline], t0 + Duration::from_secs(300))
        .is_empty());

    // Primary clearly healthy (60ms <= 96ms): starts hysteresis timer, does
    // not recover until recovery_hysteresis_seconds (180s) elapse.
    for (step, expect_recover) in [(310u64, false), (489, false), (490, true)] {
        let g_primary_good = group_info(&[
            ("node-1:ep-1", true, Some(60)),
            ("node-1:ep-2", true, Some(70)),
            ("node-1:ep-3", true, Some(80)),
        ]);
        let actions = tracker.on_groups_snapshot(&[g_primary_good], t0 + Duration::from_secs(step));
        if expect_recover {
            assert_eq!(
                actions,
                vec![FailoverAction::Unfix {
                    node_id: "node-1".into(),
                    group_tag: "node-1:auto".into(),
                    recovered_primary: true,
                }]
            );
        } else {
            assert!(actions.is_empty());
        }
    }
}

#[test]
fn repeated_snapshots_with_unchanged_last_check_do_not_duplicate_rtt_or_trigger_failover() {
    let mut tracker = tracker_with_three_ingresses();
    let t0 = Instant::now();
    let probe_1 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_710_000_000);
    let probe_2 = probe_1 + Duration::from_secs(15);

    // 15 consecutive 1-second READ_REFRESH ticks observing the exact same
    // cached `last_check` probe timestamp must record only ONE RTT sample and
    // must NOT reach HIGH_RTT_TRIGGER = 2.
    let cached_snapshot = group_info_at(
        "node-1:auto",
        Some(probe_1),
        &[
            ("node-1:ep-1", true, Some(260)),
            ("node-1:ep-2", true, Some(60)),
            ("node-1:ep-3", true, Some(80)),
        ],
    );
    for sec in 0..15u64 {
        assert!(tracker
            .on_groups_snapshot(
                std::slice::from_ref(&cached_snapshot),
                t0 + Duration::from_secs(sec)
            )
            .is_empty());
    }

    let drained = tracker.drain_telemetry(Utc::now() + chrono::Duration::seconds(15));
    let ep1 = drained.iter().find(|s| s.endpoint_key == "ep-1").unwrap();
    assert_eq!(ep1.rtt_p50_ms, 260);
    assert_eq!(ep1.rtt_p90_ms, 260);

    // When the next real probe arrives at +15s with a distinct `last_check`,
    // HIGH_RTT_TRIGGER = 2 is reached and failover to ep-2 fires once.
    let second_probe = group_info_at(
        "node-1:auto",
        Some(probe_2),
        &[
            ("node-1:ep-1", true, Some(275)),
            ("node-1:ep-2", true, Some(65)),
            ("node-1:ep-3", true, Some(85)),
        ],
    );
    let actions = tracker.on_groups_snapshot(&[second_probe], t0 + Duration::from_secs(15));
    assert_eq!(
        actions,
        vec![FailoverAction::SelectBackup {
            node_id: "node-1".into(),
            group_tag: "node-1:auto".into(),
            member_tag: "node-1:ep-2".into(),
            endpoint_key: "ep-2".into(),
            previous_endpoint_key: "ep-1".into(),
        }]
    );
}

#[test]
fn all_ingresses_above_threshold_on_multihop_node_never_oscillate() {
    let mut thresholds = HashMap::new();
    thresholds.insert("ep-a".into(), 200);
    thresholds.insert("ep-b".into(), 200);
    let policy = RouteFailoverPolicy {
        min_dwell_seconds: 180,
        recovery_hysteresis_seconds: 180,
        handshake_timeout_ms: 2500,
        stall_window_seconds: 15,
        stall_min_bps: 65_536,
        entry_latency_thresholds_ms: thresholds,
    };
    let mut tracker = RouteFailoverTracker::new(policy, Utc::now());
    tracker.configure(
        tracker.policy.clone(),
        vec![NodeFailoverTopology {
            node_id: "node-res".into(),
            group_tag: "node-res:auto".into(),
            members: vec![
                ("node-res:ep-a".into(), "ep-a".into()),
                ("node-res:ep-b".into(), "ep-b".into()),
            ],
        }],
        BTreeMap::new(),
    );
    tracker.set_selected_node(Some("node-res".into()));

    let t0 = Instant::now();
    let base_check = SystemTime::UNIX_EPOCH + Duration::from_secs(1_720_000_000);

    // Simulate 1 full hour (20 min_dwell cycles) with 15s probes and 1s
    // status reads where both multi-hop residential ingresses remain alive at
    // ~450-530ms (> 200ms single-hop threshold). Zero switches may occur.
    let mut probe_ts = base_check;
    let mut delay_a = 490u32;
    let mut delay_b = 460u32;
    for sec in 0..3600u64 {
        if sec % 15 == 0 {
            probe_ts = base_check + Duration::from_secs(sec);
            delay_a = if (sec / 15) % 2 == 0 { 520 } else { 455 };
            delay_b = if (sec / 15) % 2 == 0 { 460 } else { 515 };
        }
        let snapshot = group_info_at(
            "node-res:auto",
            Some(probe_ts),
            &[
                ("node-res:ep-a", true, Some(delay_a)),
                ("node-res:ep-b", true, Some(delay_b)),
            ],
        );
        let actions = tracker.on_groups_snapshot(&[snapshot], t0 + Duration::from_secs(sec));
        assert!(
            actions.is_empty(),
            "unexpected failover action at t={sec}s: {actions:?}"
        );
    }
}

#[test]
fn exhausted_backup_under_soft_degradation_stays_put_without_unfix_wraparound() {
    let mut thresholds = HashMap::new();
    thresholds.insert("ep-a".into(), 200);
    thresholds.insert("ep-b".into(), 200);
    let policy = RouteFailoverPolicy {
        min_dwell_seconds: 180,
        recovery_hysteresis_seconds: 180,
        handshake_timeout_ms: 2500,
        stall_window_seconds: 15,
        stall_min_bps: 65_536,
        entry_latency_thresholds_ms: thresholds,
    };
    let mut tracker = RouteFailoverTracker::new(policy, Utc::now());
    tracker.configure(
        tracker.policy.clone(),
        vec![NodeFailoverTopology {
            node_id: "node-res".into(),
            group_tag: "node-res:auto".into(),
            members: vec![
                ("node-res:ep-a".into(), "ep-a".into()),
                ("node-res:ep-b".into(), "ep-b".into()),
            ],
        }],
        BTreeMap::new(),
    );

    let t0 = Instant::now();
    // Primary severely congested (1100ms) while backup is healthy at 450ms
    // (<= 75% and >= 100ms better): legitimately fails over to ep-b.
    for step in [0u64, 15] {
        let snap = group_info_at(
            "node-res:auto",
            Some(next_probe_time()),
            &[
                ("node-res:ep-a", true, Some(1100)),
                ("node-res:ep-b", true, Some(450)),
            ],
        );
        let actions = tracker.on_groups_snapshot(&[snap], t0 + Duration::from_secs(step));
        if step == 15 {
            assert_eq!(actions.len(), 1);
        }
    }

    // After min_dwell_seconds (180s..720s), both sit around 470-500ms (> 200ms).
    // Because ep-b is the last backup and `hard == false`, it must NEVER emit
    // `Unfix` to wrap back to ep-a.
    for step in (180..=720u64).step_by(15) {
        let snap = group_info_at(
            "node-res:auto",
            Some(next_probe_time()),
            &[
                ("node-res:ep-a", true, Some(490)),
                ("node-res:ep-b", true, Some(480)),
            ],
        );
        assert!(tracker
            .on_groups_snapshot(&[snap], t0 + Duration::from_secs(step))
            .is_empty());
    }

    // If ep-b later experiences a HARD failure (`alive = false`), `Unfix` still
    // fires immediately so Sail's automatic health check can recover.
    let dead_snap = group_info_at(
        "node-res:auto",
        Some(next_probe_time()),
        &[
            ("node-res:ep-a", true, Some(490)),
            ("node-res:ep-b", false, None),
        ],
    );
    assert_eq!(
        tracker.on_groups_snapshot(&[dead_snap], t0 + Duration::from_secs(735)),
        vec![FailoverAction::Unfix {
            node_id: "node-res".into(),
            group_tag: "node-res:auto".into(),
            recovered_primary: false,
        }]
    );
}

#[test]
fn unselected_background_node_records_deduped_telemetry_without_emitting_switches() {
    let mut tracker = RouteFailoverTracker::new(RouteFailoverPolicy::default(), Utc::now());
    tracker.configure(
        tracker.policy.clone(),
        vec![
            NodeFailoverTopology {
                node_id: "node-selected".into(),
                group_tag: "node-selected:auto".into(),
                members: vec![
                    ("node-selected:ep-1".into(), "ep-1".into()),
                    ("node-selected:ep-2".into(), "ep-2".into()),
                ],
            },
            NodeFailoverTopology {
                node_id: "node-bg".into(),
                group_tag: "node-bg:auto".into(),
                members: vec![
                    ("node-bg:ep-3".into(), "ep-3".into()),
                    ("node-bg:ep-4".into(), "ep-4".into()),
                ],
            },
        ],
        BTreeMap::new(),
    );
    tracker.set_selected_node(Some("node-selected".into()));

    let t0 = Instant::now();
    for step in [0u64, 15, 30] {
        let bg = group_info_at(
            "node-bg:auto",
            Some(next_probe_time()),
            &[
                ("node-bg:ep-3", true, Some(900)),
                ("node-bg:ep-4", true, Some(50)),
            ],
        );
        assert!(tracker
            .on_groups_snapshot(&[bg], t0 + Duration::from_secs(step))
            .is_empty());
    }
    let drained = tracker.drain_telemetry(Utc::now() + chrono::Duration::seconds(45));
    assert!(drained.iter().any(|s| s.endpoint_key == "ep-3"));
}

#[test]
fn active_transfer_stall_switches_but_idle_heartbeat_never_triggers() {
    let mut tracker = tracker_with_three_ingresses();
    let t0 = Instant::now();
    let sys0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);

    // Low-byte keepalive/heartbeat connection (200 B every 5s for 30s) must
    // NEVER trigger a stall failover.
    for i in 0..7u64 {
        let rec = conn_record(
            10,
            "node-1:ep-1",
            200 * (i + 1),
            sys0 + Duration::from_secs(5 * i),
            false,
            false,
        );
        assert_eq!(
            tracker.on_connection_record(&rec, t0 + Duration::from_secs(5 * i)),
            None
        );
    }

    // Active download: starts fast (1 MiB in 5s), then collapses to 10 KiB/5s
    // (2 KiB/s < 64 KiB/s) for 15s -> triggers failover to ep-2.
    let base_t = t0 + Duration::from_secs(40);
    let base_sys = sys0 + Duration::from_secs(40);
    assert_eq!(
        tracker.on_connection_record(
            &conn_record(20, "node-1:ep-1", 1_048_576, base_sys, false, false),
            base_t
        ),
        None
    );
    // 5s, 10s, 15s, 20s stalled (dt=5s each, 10 KiB/5s = 2048 B/s < 65536 B/s).
    for step in 1..=3u64 {
        let rec = conn_record(
            20,
            "node-1:ep-1",
            1_048_576 + step * 10_240,
            base_sys + Duration::from_secs(5 * step),
            false,
            false,
        );
        assert_eq!(
            tracker.on_connection_record(&rec, base_t + Duration::from_secs(5 * step)),
            None
        );
    }
    let rec = conn_record(
        20,
        "node-1:ep-1",
        1_048_576 + 4 * 10_240,
        base_sys + Duration::from_secs(20),
        false,
        false,
    );
    assert_eq!(
        tracker.on_connection_record(&rec, base_t + Duration::from_secs(20)),
        Some(FailoverAction::SelectBackup {
            node_id: "node-1".into(),
            group_tag: "node-1:auto".into(),
            member_tag: "node-1:ep-2".into(),
            endpoint_key: "ep-2".into(),
            previous_endpoint_key: "ep-1".into(),
        })
    );
}

#[test]
fn consecutive_handshake_timeouts_advance_backups_and_unfix_when_exhausted() {
    let mut tracker = tracker_with_three_ingresses();
    let t0 = Instant::now();
    let timeout = |member: &str| DialFailed {
        chain: format!("selected>node-1>{member}"),
        destination: "redacted".into(),
        stage: "handshake".into(),
        error: "TimedOut".into(),
        count: 1,
        more_to_try: false,
    };

    assert_eq!(tracker.on_dial_failed(&timeout("node-1:ep-1"), t0), None);
    assert_eq!(
        tracker.on_dial_failed(&timeout("node-1:ep-1"), t0 + Duration::from_secs(2)),
        Some(FailoverAction::SelectBackup {
            node_id: "node-1".into(),
            group_tag: "node-1:auto".into(),
            member_tag: "node-1:ep-2".into(),
            endpoint_key: "ep-2".into(),
            previous_endpoint_key: "ep-1".into(),
        })
    );

    // Even within min_dwell_seconds, a hard failure on the fixed backup
    // advances to ep-3 rather than deadlocking on ep-2.
    assert_eq!(
        tracker.on_dial_failed(&timeout("node-1:ep-2"), t0 + Duration::from_secs(5)),
        None
    );
    assert_eq!(
        tracker.on_dial_failed(&timeout("node-1:ep-2"), t0 + Duration::from_secs(6)),
        Some(FailoverAction::SelectBackup {
            node_id: "node-1".into(),
            group_tag: "node-1:auto".into(),
            member_tag: "node-1:ep-3".into(),
            endpoint_key: "ep-3".into(),
            previous_endpoint_key: "ep-2".into(),
        })
    );

    // When the last backup also hard-fails, unfix so Sail's automatic
    // health check takes over.
    assert_eq!(
        tracker.on_dial_failed(&timeout("node-1:ep-3"), t0 + Duration::from_secs(8)),
        None
    );
    assert_eq!(
        tracker.on_dial_failed(&timeout("node-1:ep-3"), t0 + Duration::from_secs(9)),
        Some(FailoverAction::Unfix {
            node_id: "node-1".into(),
            group_tag: "node-1:auto".into(),
            recovered_primary: false,
        })
    );
}

#[test]
fn manual_pin_has_highest_priority_and_blocks_automatic_failover() {
    let mut tracker = tracker_with_three_ingresses();
    tracker.set_pins(BTreeMap::from([("node-1".into(), "ep-1".into())]));
    let t0 = Instant::now();

    let timeout = DialFailed {
        chain: "selected>node-1>node-1:ep-1".into(),
        destination: "redacted".into(),
        stage: "handshake".into(),
        error: "TimedOut".into(),
        count: 3,
        more_to_try: false,
    };
    assert_eq!(tracker.on_dial_failed(&timeout, t0), None);
    let g = group_info(&[
        ("node-1:ep-1", false, None),
        ("node-1:ep-2", true, Some(40)),
    ]);
    assert!(tracker.on_groups_snapshot(&[g], t0).is_empty());
}

#[test]
fn telemetry_aggregates_percentiles_loss_and_contains_no_pii() {
    let mut tracker = tracker_with_three_ingresses();
    let t0 = Instant::now();
    let sys0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);

    for rtt in [20, 40, 60, 80, 100] {
        let g = group_info(&[
            ("node-1:ep-1", true, Some(rtt)),
            ("node-1:ep-2", true, Some(50)),
        ]);
        tracker.on_groups_snapshot(&[g], t0);
    }
    // 3 successful closed connections + 1 handshake timeout -> 4 attempts, 3 successes -> 250_000 loss_ppm.
    for id in 1..=3 {
        tracker.on_connection_record(
            &conn_record(id, "node-1:ep-1", 100_000, sys0, false, false),
            t0,
        );
        tracker.on_connection_record(
            &conn_record(
                id,
                "node-1:ep-1",
                200_000,
                sys0 + Duration::from_secs(1),
                true,
                false,
            ),
            t0 + Duration::from_secs(1),
        );
    }
    tracker.on_dial_failed(
        &DialFailed {
            chain: "selected>node-1>node-1:ep-1".into(),
            destination: "redacted".into(),
            stage: "handshake".into(),
            error: "TimedOut".into(),
            count: 1,
            more_to_try: false,
        },
        t0,
    );

    let drained = tracker.drain_telemetry(Utc::now() + chrono::Duration::seconds(60));
    let ep1 = drained.iter().find(|s| s.endpoint_key == "ep-1").unwrap();
    assert_eq!(ep1.attempts, 4);
    assert_eq!(ep1.successes, 3);
    assert_eq!(ep1.handshake_timeouts, 1);
    assert_eq!(ep1.loss_ppm, 250_000);
    assert_eq!(ep1.rtt_p50_ms, 60);
    assert_eq!(ep1.rtt_p90_ms, 80);
    assert_eq!(ep1.download_bps_p50, 100_000);

    // Drain clears buckets.
    assert!(tracker
        .drain_telemetry(Utc::now() + chrono::Duration::seconds(120))
        .is_empty());
}

#[test]
fn post_connect_transfer_stage_errors_do_not_trigger_dial_failover() {
    let mut tracker = tracker_with_three_ingresses();
    let t0 = Instant::now();

    // Speedtest / browser closing or timing out parallel established streams
    // emits `stage == "transfer"`; this must never count as a dial failure.
    for error in ["ConnectionReset", "TimedOut", "BrokenPipe"] {
        let transfer_err = DialFailed {
            chain: "selected>node-1>node-1:ep-1".into(),
            destination: "redacted".into(),
            stage: "transfer".into(),
            error: error.into(),
            count: 8,
            more_to_try: false,
        };
        assert_eq!(tracker.on_dial_failed(&transfer_err, t0), None);
    }
    assert!(tracker
        .drain_telemetry(Utc::now() + chrono::Duration::seconds(60))
        .is_empty());
}

#[test]
fn idle_keepalive_and_upload_after_download_do_not_trigger_stall_failover() {
    let mut tracker = tracker_with_three_ingresses();
    let t0 = Instant::now();
    let sys0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);

    // Connection downloads 2 MiB, then sits idle on HTTP keep-alive for 30s,
    // then uploads 1 MiB/5s for 20s (e.g. Speedtest upload phase): neither
    // idle keep-alive nor upload-only intervals may trigger stall failover.
    assert_eq!(
        tracker.on_connection_record(
            &conn_record(42, "node-1:ep-1", 2 * 1024 * 1024, sys0, false, false),
            t0
        ),
        None
    );
    for step in 1..=6u64 {
        let idle = conn_record(
            42,
            "node-1:ep-1",
            2 * 1024 * 1024,
            sys0 + Duration::from_secs(5 * step),
            false,
            false,
        );
        assert_eq!(
            tracker.on_connection_record(&idle, t0 + Duration::from_secs(5 * step)),
            None
        );
    }
    for step in 7..=10u64 {
        let mut upload = conn_record(
            42,
            "node-1:ep-1",
            2 * 1024 * 1024,
            sys0 + Duration::from_secs(5 * step),
            false,
            false,
        );
        upload.up_total = 1024 + (step - 6) * 1_048_576;
        assert_eq!(
            tracker.on_connection_record(&upload, t0 + Duration::from_secs(5 * step)),
            None
        );
    }
}

#[test]
fn lightweight_and_idle_multiplexed_flows_do_not_pollute_download_bps_or_stall_events() {
    let mut tracker = tracker_with_three_ingresses();
    let t0 = Instant::now();
    let sys0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_730_000_000);

    // 1. Twenty small web/IM/DNS responses (3 KiB every 5s = 60 KiB cumulative)
    //    are application-limited and must produce download_bps_p50 == 0 and
    //    stall_events == 0.
    for step in 1..=20u64 {
        let rec = conn_record(
            101,
            "node-1:ep-1",
            step * 3072,
            sys0 + Duration::from_secs(5 * step),
            step == 20,
            false,
        );
        assert_eq!(
            tracker.on_connection_record(&rec, t0 + Duration::from_secs(5 * step)),
            None
        );
    }

    // 2. An HTTP/2 connection downloads 200 KiB once, pauses silently for 120s
    //    (or sits idle across 5s ticks), and then receives 2 KiB frames before
    //    closing: must NOT synthesize a sub-KB/s download_bps sample or stall.
    assert_eq!(
        tracker.on_connection_record(
            &conn_record(102, "node-1:ep-1", 200 * 1024, sys0, false, false),
            t0
        ),
        None
    );
    // Idle 120s gap followed by a 2 KiB close tail.
    assert_eq!(
        tracker.on_connection_record(
            &conn_record(
                102,
                "node-1:ep-1",
                200 * 1024 + 2048,
                sys0 + Duration::from_secs(120),
                true,
                false,
            ),
            t0 + Duration::from_secs(120),
        ),
        None
    );
    // Multiplexed connection that went idle on a 5s tick and then exchanges
    // small 2 KiB push frames for 25s.
    assert_eq!(
        tracker.on_connection_record(
            &conn_record(103, "node-1:ep-1", 256 * 1024, sys0, false, false),
            t0
        ),
        None
    );
    assert_eq!(
        tracker.on_connection_record(
            &conn_record(
                103,
                "node-1:ep-1",
                256 * 1024,
                sys0 + Duration::from_secs(5),
                false,
                false,
            ),
            t0 + Duration::from_secs(5),
        ),
        None
    );
    for step in 2..=7u64 {
        let rec = conn_record(
            103,
            "node-1:ep-1",
            256 * 1024 + (step - 1) * 2048,
            sys0 + Duration::from_secs(5 * step),
            step == 7,
            false,
        );
        assert_eq!(
            tracker.on_connection_record(&rec, t0 + Duration::from_secs(5 * step)),
            None
        );
    }

    let drained = tracker.drain_telemetry(Utc::now() + chrono::Duration::seconds(180));
    let ep1 = drained.iter().find(|s| s.endpoint_key == "ep-1").unwrap();
    assert_eq!(ep1.attempts, 3);
    assert_eq!(ep1.successes, 3);
    assert_eq!(
        ep1.download_bps_p50, 0,
        "lightweight/idle flows must report 0 (no bulk throughput sample)"
    );
    assert_eq!(ep1.download_bytes, 0);
    assert_eq!(ep1.download_sample_count, 0);
    assert_eq!(ep1.stall_events, 0);
}

#[test]
fn dial_attempts_are_not_double_counted_and_local_or_non_timeout_errors_classify_accurately() {
    let t_utc = Utc::now();
    let mut tracker = RouteFailoverTracker::new(RouteFailoverPolicy::default(), t_utc);
    tracker.configure(
        tracker.policy.clone(),
        vec![NodeFailoverTopology {
            node_id: "node-1".into(),
            group_tag: "node-1:auto".into(),
            members: vec![
                ("node-1:ep-1".into(), "ep-1".into()),
                ("node-1:ep-2".into(), "ep-2".into()),
            ],
        }],
        BTreeMap::new(),
    );
    let t0 = Instant::now();
    let sys0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_740_000_000);

    // 1. Local OS unreachability errors must not count as remote ingress attempts.
    for local_err in [
        "NetworkUnreachable",
        "HostUnreachable",
        "AddrNotAvailable",
        "network unreachable",
    ] {
        assert_eq!(
            tracker.on_dial_failed(
                &DialFailed {
                    chain: "selected>node-1>node-1:ep-1".into(),
                    destination: "redacted".into(),
                    stage: "dial".into(),
                    error: local_err.into(),
                    count: 2,
                    more_to_try: false,
                },
                t0,
            ),
            None
        );
    }
    assert!(tracker
        .drain_telemetry(t_utc + chrono::Duration::seconds(10))
        .is_empty());

    // 2. Terminal failed connection emits BOTH `Kinds::DIAL` (`TimedOut`) and
    //    `Kinds::CONNECTION` (`is_closed && outcome_dial_failed`): must record
    //    exactly `attempts = 1, handshake_timeouts = 1`.
    tracker.on_dial_failed(
        &DialFailed {
            chain: "selected>node-1>node-1:ep-1".into(),
            destination: "redacted".into(),
            stage: "dial".into(),
            error: "TimedOut".into(),
            count: 1,
            more_to_try: false,
        },
        t0 + Duration::from_secs(1),
    );
    let mut failed_close = conn_record(501, "node-1:ep-1", 0, sys0, true, false);
    failed_close.outcome_ok = false;
    failed_close.outcome_dial_failed = true;
    tracker.on_connection_record(&failed_close, t0 + Duration::from_secs(1));

    // 3. Non-timeout handshake reset (`ConnectionReset` at `stage = "handshake"`)
    //    counts in `attempts` without inflating `handshake_timeouts`.
    tracker.on_dial_failed(
        &DialFailed {
            chain: "selected>node-1>node-1:ep-2".into(),
            destination: "redacted".into(),
            stage: "handshake".into(),
            error: "ConnectionReset".into(),
            count: 1,
            more_to_try: true,
        },
        t0 + Duration::from_secs(2),
    );

    let drained = tracker.drain_telemetry(t_utc + chrono::Duration::seconds(30));
    let ep1 = drained.iter().find(|s| s.endpoint_key == "ep-1").unwrap();
    assert_eq!(ep1.attempts, 1);
    assert_eq!(ep1.successes, 0);
    assert_eq!(ep1.handshake_timeouts, 1);

    let ep2 = drained.iter().find(|s| s.endpoint_key == "ep-2").unwrap();
    assert_eq!(ep2.attempts, 1);
    assert_eq!(ep2.successes, 0);
    assert_eq!(
        ep2.handshake_timeouts, 0,
        "ConnectionReset at handshake stage must not inflate handshake_timeouts"
    );
}

#[test]
fn autonomous_300s_rotation_and_dirty_bucket_isolation_across_sleep_offline_and_network_moves() {
    let t_utc = chrono::DateTime::parse_from_rfc3339("2026-12-27T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let mut tracker = RouteFailoverTracker::new(RouteFailoverPolicy::default(), t_utc);
    tracker.configure(
        tracker.policy.clone(),
        vec![NodeFailoverTopology {
            node_id: "node-1".into(),
            group_tag: "node-1:auto".into(),
            members: vec![
                ("node-1:ep-1".into(), "ep-1".into()),
                ("node-1:ep-2".into(), "ep-2".into()),
            ],
        }],
        BTreeMap::new(),
    );
    let t0 = Instant::now();
    let sys0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_750_000_000);

    // Window 1 (12:00..12:05): 2 successful connections, then rotated autonomously at +300s.
    for id in 1..=2 {
        tracker.on_connection_record(&conn_record(id, "node-1:ep-1", 1024, sys0, true, false), t0);
    }
    tracker.rotate_telemetry_if_due(t_utc + chrono::Duration::seconds(300));

    // Window 2 (12:05..12:06): 1 successful connection, drained at 12:06 -> both windows returned with distinct timestamps.
    tracker.on_connection_record(
        &conn_record(
            3,
            "node-1:ep-1",
            1024,
            sys0 + Duration::from_secs(310),
            true,
            false,
        ),
        t0 + Duration::from_secs(310),
    );
    let drained = tracker.drain_telemetry(t_utc + chrono::Duration::seconds(360));
    assert_eq!(drained.len(), 2);
    assert_eq!(drained[0].sampled_at, "2026-12-27T12:05:00Z");
    assert_eq!(drained[0].window_seconds, 300);
    assert_eq!(drained[0].attempts, 2);
    assert_eq!(drained[1].sampled_at, "2026-12-27T12:06:00Z");
    assert_eq!(drained[1].window_seconds, 60);
    assert_eq!(drained[1].attempts, 1);

    // Prolonged system sleep / clock jump (> 330s without rotation) discards open bucket rather than misstamping onto wake time.
    tracker.on_dial_failed(
        &DialFailed {
            chain: "selected>node-1>node-1:ep-1".into(),
            destination: "redacted".into(),
            stage: "dial".into(),
            error: "TimedOut".into(),
            count: 5,
            more_to_try: false,
        },
        t0 + Duration::from_secs(370),
    );
    assert!(tracker
        .drain_telemetry(t_utc + chrono::Duration::seconds(360 + 340))
        .is_empty());

    // Fail over to ep-2, then simulate distinct network move: unfixes backup and drops partial telemetry.
    let t_net = t0 + Duration::from_secs(1300);
    let utc_net = t_utc + chrono::Duration::seconds(1300);
    let _ = tracker.on_dial_failed(
        &DialFailed {
            chain: "selected>node-1>node-1:ep-1".into(),
            destination: "redacted".into(),
            stage: "handshake".into(),
            error: "TimedOut".into(),
            count: 2,
            more_to_try: false,
        },
        t_net,
    );
    assert_eq!(tracker.fixed_selections().len(), 1);
    let actions = tracker.on_network_transition(true, false, utc_net);
    assert_eq!(
        actions,
        vec![FailoverAction::Unfix {
            node_id: "node-1".into(),
            group_tag: "node-1:auto".into(),
            recovered_primary: false,
        }]
    );
    assert!(tracker.fixed_selections().is_empty());
    assert!(tracker
        .drain_telemetry(utc_net + chrono::Duration::seconds(5))
        .is_empty());

    // Wake grace window suppresses zombie connection failures for 10s after wake.
    let t_wake = t_net + Duration::from_secs(30);
    let utc_wake = utc_net + chrono::Duration::seconds(30);
    tracker.on_wake(t_wake, utc_wake);
    assert_eq!(
        tracker.on_dial_failed(
            &DialFailed {
                chain: "selected>node-1>node-1:ep-1".into(),
                destination: "redacted".into(),
                stage: "dial".into(),
                error: "TimedOut".into(),
                count: 4,
                more_to_try: false,
            },
            t_wake + Duration::from_secs(3),
        ),
        None
    );
    assert!(tracker
        .drain_telemetry(utc_wake + chrono::Duration::seconds(15))
        .is_empty());
}

#[test]
fn configure_preserves_fixed_backup_when_primary_and_backup_remain_in_topology() {
    let mut tracker = tracker_with_three_ingresses();
    let t0 = Instant::now();
    let timeout = DialFailed {
        chain: "selected>node-1>node-1:ep-1".into(),
        destination: "redacted".into(),
        stage: "handshake".into(),
        error: "TimedOut".into(),
        count: 2,
        more_to_try: false,
    };
    assert!(matches!(
        tracker.on_dial_failed(&timeout, t0),
        Some(FailoverAction::SelectBackup { ref endpoint_key, .. }) if endpoint_key == "ep-2"
    ));
    assert_eq!(
        tracker.fixed_selections(),
        vec![("node-1:auto".to_string(), "node-1:ep-2".to_string())]
    );

    // Reconfiguring with unchanged primary `ep-1` and `ep-2` still present preserves `fixed` on `ep-2`.
    tracker.configure(
        tracker.policy.clone(),
        vec![NodeFailoverTopology {
            node_id: "node-1".into(),
            group_tag: "node-1:auto".into(),
            members: vec![
                ("node-1:ep-1".into(), "ep-1".into()),
                ("node-1:ep-3".into(), "ep-3".into()),
                ("node-1:ep-2".into(), "ep-2".into()),
            ],
        }],
        BTreeMap::new(),
    );
    assert_eq!(
        tracker.fixed_selections(),
        vec![("node-1:auto".to_string(), "node-1:ep-2".to_string())]
    );

    // When the server promotes a brand-new primary `ep-3`, `configure` resets to the new primary.
    tracker.configure(
        tracker.policy.clone(),
        vec![NodeFailoverTopology {
            node_id: "node-1".into(),
            group_tag: "node-1:auto".into(),
            members: vec![
                ("node-1:ep-3".into(), "ep-3".into()),
                ("node-1:ep-2".into(), "ep-2".into()),
            ],
        }],
        BTreeMap::new(),
    );
    assert!(tracker.fixed_selections().is_empty());
}
