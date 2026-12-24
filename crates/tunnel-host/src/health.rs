//! Event-driven engine supervisor in the mobile tunnel process
//! (`docs/host-integration.md` Sections 5 & 9).
//!
//! - **`Degraded` self-heals in place:** transient default-interface loss
//!   (`NoDefaultInterface`), upstream ingress unavailability
//!   (`IngressUnavailable`), and pinned-line outages (`PinnedLineDown`) are
//!   repaired inside `ppvpn-core` / `sail` (`fallback` + `AutoInterface`)
//!   without periodic bare-TCP `probe_entrances` timers or engine `stop/start`
//!   restarts.
//! - **`Fatal` exits cleanly:** when the engine enters `EngineState::Fatal`
//!   (it cannot heal, and the profile lives in the UI process), the native
//!   tunnel extension / `VpnService` is notified via `on_exit` so device
//!   traffic is never left behind a dead tunnel.

use ppvpn_core::{EngineState, EventItem, EventKind};
use serde_json::json;

use crate::host::{ExitCallback, Shared};

pub(crate) async fn run(shared: Shared, mut exit: Option<ExitCallback>) {
    let mut shutdown = shared.shutdown.clone();
    let mut states = shared.engine.subscribe(&[EventKind::StateChanged]);
    let mut last_published: Option<&'static str> = None;

    if matches!(
        shared.engine.status().state,
        EngineState::Running | EngineState::Degraded { .. }
    ) {
        publish(&shared, "healthy", None);
        last_published = Some("healthy");
    }

    loop {
        tokio::select! {
            item = states.recv() => {
                let state = match item {
                    Some(EventItem::Event { .. } | EventItem::Lagged { .. }) => {
                        shared.engine.status().state
                    }
                    Some(_) => continue,
                    None => return,
                };
                match state {
                    EngineState::Fatal { reason } => {
                        let reason = serde_json::to_string(&reason).unwrap_or_default();
                        give_up(&shared, &mut exit, "TUNNEL_ENGINE_FATAL", &reason);
                        return;
                    }
                    EngineState::Running | EngineState::Degraded { .. } => {
                        if last_published != Some("healthy") {
                            publish(&shared, "healthy", None);
                            last_published = Some("healthy");
                        }
                    }
                    _ => {
                        last_published = None;
                    }
                }
            }
            _ = shutdown.changed() => return,
        }
    }
}

fn publish(shared: &Shared, state: &str, detail: Option<&str>) {
    let mut frame = json!({ "kind": "health", "state": state });
    if let Some(detail) = detail {
        frame["detail"] = json!(detail);
    }
    let _ = shared.health.send(frame);
}

fn give_up(shared: &Shared, exit: &mut Option<ExitCallback>, code: &str, detail: &str) {
    shared.log.line(&format!("giving up: {code}: {detail}"));
    publish(shared, "failed", Some(format!("{code}: {detail}").as_str()));
    if let Some(exit) = exit.take() {
        exit.notify(code, detail);
    }
}
