use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use super::super::lifecycle_tests::{drain, running};
use super::super::tun::HostIpv6;
use super::*;
use crate::config::{EngineConfig, Platform, Role};
use crate::event::{Event, EventKind};
use crate::runtime::fake::{Call, FakeRuntime};
use crate::status::{DegradedReason, EngineState};
use crate::Engine;

fn instance(role: Role) -> (Engine, Arc<FakeRuntime>, Arc<AtomicUsize>) {
    let fake = Arc::new(FakeRuntime::default());
    let engine = Engine::with_runtime(
        EngineConfig::new(role, Platform::Linux, "/nonexistent"),
        fake.clone(),
    );
    let asked = Arc::new(AtomicUsize::new(0));
    let counter = asked.clone();
    engine.inner.set_host_ipv6_probe(move || {
        counter.fetch_add(1, Ordering::SeqCst);
        HostIpv6 {
            available: true,
            route: Ok(true),
        }
    });
    (engine, fake, asked)
}

fn wifi() -> NetworkSnapshot {
    NetworkSnapshot {
        interface: Some("wlan0".into()),
        index: Some(3),
        kind: Some(crate::NetworkKind::Wifi),
        addresses: vec!["192.168.50.22/24".into()],
        ..NetworkSnapshot::default()
    }
}

fn wired() -> NetworkSnapshot {
    NetworkSnapshot {
        interface: Some("eth0".into()),
        index: Some(2),
        kind: Some(crate::NetworkKind::Ethernet),
        addresses: vec!["192.168.60.5/24".into()],
        ..NetworkSnapshot::default()
    }
}

fn offline() -> NetworkSnapshot {
    NetworkSnapshot {
        offline: true,
        ..NetworkSnapshot::default()
    }
}

/// The network events seen: Some((name, index)) or None for offline.
fn changes(events: &[Event]) -> Vec<Option<(String, u32)>> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::NetworkChanged {
                has_default_interface,
                interface_name,
                interface_index,
                ..
            } => Some(has_default_interface.then(|| (interface_name.clone(), *interface_index))),
            _ => None,
        })
        .collect()
}

/// Lets the watcher take what the fake published.
async fn settle() {
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    tokio::time::sleep(Duration::from_millis(10)).await;
}

fn no_default_interface(engine: &Engine) -> bool {
    matches!(
        engine.status().state,
        EngineState::Degraded { ref reasons } if reasons.contains(&DegradedReason::NoDefaultInterface)
    )
}

// Go: TestDefaultInterfaceChangeEmitsNetworkChanged.
#[tokio::test]
async fn every_change_of_the_running_engine_is_network_changed() {
    let (engine, fake, _) = instance(Role::Standard);
    running(&engine).await;
    let mut rx = engine.subscribe(&[EventKind::NetworkChanged]);
    fake.change_network(wifi(), "default_interface");
    settle().await;
    fake.change_network(offline(), "state");
    settle().await;
    assert!(no_default_interface(&engine), "offline is degraded");
    fake.change_network(wired(), "default_interface");
    settle().await;
    assert!(!no_default_interface(&engine), "back online");
    assert_eq!(
        changes(&drain(&mut rx)),
        vec![Some(("wlan0".into(), 3)), None, Some(("eth0".into(), 2))]
    );
    assert_eq!(engine.network_kind(), Some(crate::NetworkKind::Ethernet));
}

#[tokio::test]
async fn network_kind_tracks_initial_snapshot_changes_offline_and_stop() {
    let (engine, fake, _) = instance(Role::Standard);
    fake.set_network(wifi());
    assert_eq!(engine.network_kind(), None, "not running yet");
    running(&engine).await;
    assert_eq!(engine.network_kind(), Some(crate::NetworkKind::Wifi));

    let mut rx = engine.subscribe(&[EventKind::NetworkChanged]);
    fake.change_network(wired(), "default_interface");
    settle().await;
    assert_eq!(engine.network_kind(), Some(crate::NetworkKind::Ethernet));
    match drain(&mut rx).as_slice() {
        [Event::NetworkChanged { network_kind, .. }] => {
            assert_eq!(*network_kind, Some(crate::NetworkKind::Ethernet));
        }
        other => panic!("{other:?}"),
    }

    fake.change_network(offline(), "state");
    settle().await;
    assert_eq!(engine.network_kind(), None);
    match drain(&mut rx).as_slice() {
        [Event::NetworkChanged { network_kind, .. }] => {
            assert_eq!(*network_kind, None);
        }
        other => panic!("{other:?}"),
    }

    fake.change_network(wifi(), "default_interface");
    settle().await;
    assert_eq!(engine.network_kind(), Some(crate::NetworkKind::Wifi));
    engine.stop().await.unwrap();
    assert_eq!(engine.network_kind(), None);
}

/// The watch keeps the latest change only: offline and back between two
/// reads shows as both steps, from the change's `old`.
#[tokio::test]
async fn a_missed_step_is_replayed_from_the_changes_old() {
    let (engine, _fake, _) = instance(Role::Standard);
    running(&engine).await;
    let mut rx = engine.subscribe(&[EventKind::NetworkChanged]);
    engine.inner.on_network_change(NetworkChange {
        generation: 1,
        change: "interface_changed".into(),
        reason: "default_interface".into(),
        old: NetworkSnapshot::default(),
        new: wifi(),
    });
    // Generation 2 (wifi → offline) was not seen; 3 is offline → wired.
    engine.inner.on_network_change(NetworkChange {
        generation: 3,
        change: "restored".into(),
        reason: "default_interface".into(),
        old: offline(),
        new: wired(),
    });
    assert_eq!(
        changes(&drain(&mut rx)),
        vec![Some(("wlan0".into(), 3)), None, Some(("eth0".into(), 2))]
    );
    // A jump whose `old` is what was last seen replays nothing.
    engine.inner.on_network_change(NetworkChange {
        generation: 7,
        change: "interface_changed".into(),
        reason: "state".into(),
        old: wired(),
        new: wifi(),
    });
    assert_eq!(changes(&drain(&mut rx)), vec![Some(("wlan0".into(), 3))]);
}

#[tokio::test]
async fn a_start_reads_the_network_without_reporting_a_change() {
    let (engine, fake, _) = instance(Role::Standard);
    fake.change_network(offline(), "state");
    let mut rx = engine.subscribe(&[EventKind::NetworkChanged]);
    running(&engine).await;
    settle().await;
    assert!(no_default_interface(&engine), "started offline");
    assert!(changes(&drain(&mut rx)).is_empty());
}

// Go: TestReprobeDebouncesBursts.
#[tokio::test(start_paused = true)]
async fn a_burst_of_changes_reprobes_once_after_the_delay() {
    let (engine, fake, asked) = instance(Role::Tun);
    running(&engine).await;
    let before = asked.load(Ordering::SeqCst);
    for snapshot in [wifi(), wired(), wifi()] {
        fake.change_network(snapshot, "default_interface");
        settle().await;
    }
    assert_eq!(asked.load(Ordering::SeqCst), before, "not before the delay");
    tokio::time::sleep(REPROBE_DELAY + Duration::from_millis(100)).await;
    settle().await;
    assert_eq!(
        asked.load(Ordering::SeqCst),
        before + 1,
        "once for the burst"
    );
}

// Go: TestStopCancelsPendingReprobe.
#[tokio::test(start_paused = true)]
async fn stop_cancels_a_pending_reprobe() {
    let (engine, fake, asked) = instance(Role::Tun);
    running(&engine).await;
    let before = asked.load(Ordering::SeqCst);
    fake.change_network(wifi(), "default_interface");
    settle().await;
    engine.stop().await.unwrap();
    tokio::time::sleep(REPROBE_DELAY * 2).await;
    settle().await;
    assert_eq!(asked.load(Ordering::SeqCst), before);
}

#[tokio::test(start_paused = true)]
async fn a_standard_instance_never_reprobes() {
    let (engine, fake, asked) = instance(Role::Standard);
    running(&engine).await;
    fake.change_network(wifi(), "default_interface");
    tokio::time::sleep(REPROBE_DELAY * 2).await;
    settle().await;
    assert_eq!(asked.load(Ordering::SeqCst), 0);
}

/// A timer that fired leaves the cancellable slot: a change after it can
/// no longer abort a re-probe under way (its reload, say), only queue one.
#[tokio::test(start_paused = true)]
async fn a_fired_reprobe_is_not_cancelled_by_the_next_change() {
    let (engine, fake, asked) = instance(Role::Tun);
    running(&engine).await;
    let before = asked.load(Ordering::SeqCst);
    fake.change_network(wifi(), "default_interface");
    settle().await;
    assert!(engine.inner.network.track().timer.is_some(), "armed");
    tokio::time::sleep(REPROBE_DELAY + Duration::from_millis(100)).await;
    settle().await;
    assert!(
        engine.inner.network.track().timer.is_none(),
        "fired, left the slot"
    );
    fake.change_network(wired(), "default_interface");
    settle().await;
    tokio::time::sleep(REPROBE_DELAY + Duration::from_millis(100)).await;
    settle().await;
    assert_eq!(asked.load(Ordering::SeqCst), before + 2, "both ran");
}

/// Offline is sail's report while it runs: after a stop the network is
/// unknown, not offline.
#[tokio::test]
async fn stop_forgets_offline() {
    let (engine, fake, _) = instance(Role::Standard);
    running(&engine).await;
    fake.change_network(offline(), "state");
    settle().await;
    assert!(no_default_interface(&engine));
    engine.stop().await.unwrap();
    assert!(!engine.inner.live().offline);
    // A change from the stopped run that arrives late changes nothing.
    engine.inner.on_network_change(NetworkChange {
        generation: 9,
        change: "offline".into(),
        reason: "state".into(),
        old: wifi(),
        new: offline(),
    });
    assert!(!engine.inner.live().offline);
}

/// A start whose snapshot knows neither an interface nor offline (sail no
/// longer starts so) changes nothing: not offline.
#[tokio::test]
async fn a_start_that_knows_no_network_changes_nothing() {
    let (engine, fake, _) = instance(Role::Tun);
    fake.set_network(NetworkSnapshot::default());
    running(&engine).await;
    assert!(!no_default_interface(&engine));
}

/// The calls that gave sail the host's network, in order.
fn host_networks(fake: &FakeRuntime) -> Vec<String> {
    fake.calls()
        .into_iter()
        .filter_map(|call| match call {
            Call::NetworkState(json) => Some(json),
            _ => None,
        })
        .collect()
}

fn mobile() -> (Engine, Arc<FakeRuntime>) {
    let fake = Arc::new(FakeRuntime::default());
    let engine = Engine::with_runtime(
        EngineConfig::new(Role::Tun, Platform::Android, "/nonexistent"),
        fake.clone(),
    );
    (engine, fake)
}

/// A mobile host's network is kept, given to sail at each start, and given
/// at once while it runs.
#[tokio::test]
async fn the_hosts_network_goes_to_each_run() {
    let (engine, fake) = mobile();
    let wlan = crate::NetworkState::new("wlan0", crate::NetworkKind::Wifi);
    engine.set_network_state(wlan.clone()).unwrap();
    assert!(host_networks(&fake).is_empty(), "nothing runs yet");
    running(&engine).await;
    let wlan_json = serde_json::to_string(&wlan).unwrap();
    assert_eq!(host_networks(&fake), std::slice::from_ref(&wlan_json));
    let start = fake
        .calls()
        .iter()
        .position(|c| matches!(c, Call::Start(_)))
        .unwrap();
    let given = fake
        .calls()
        .iter()
        .position(|c| matches!(c, Call::NetworkState(_)))
        .unwrap();
    assert!(start < given, "given to the run that started");

    engine
        .set_network_state(crate::NetworkState::offline())
        .unwrap();
    let offline_json = serde_json::to_string(&crate::NetworkState::offline()).unwrap();
    assert_eq!(
        host_networks(&fake),
        [wlan_json.clone(), offline_json.clone()]
    );

    // The next run starts from the last.
    engine.stop().await.unwrap();
    engine.start().await.unwrap();
    assert_eq!(
        host_networks(&fake),
        [wlan_json, offline_json.clone(), offline_json]
    );
}

#[tokio::test]
async fn desktop_hosts_do_not_push_the_network() {
    let (engine, fake, _) = instance(Role::Tun);
    running(&engine).await;
    let err = engine
        .set_network_state(crate::NetworkState::offline())
        .unwrap_err();
    assert_eq!(err.code, crate::codes::CORE_OPERATION_FAILED);
    assert!(host_networks(&fake).is_empty());
}
