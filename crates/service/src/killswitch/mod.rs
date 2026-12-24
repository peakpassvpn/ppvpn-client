//! Session-scoped Kill Switch state machine for `ppvpn-service`.
//!
//! Maintained independently of any single `ppvpn-core` instance lifecycle:
//! - Armed atomically before `ppvpn-core` starts when `ConnectPayload.kill_switch`
//!   is `true`; updated with the active TUN interface once `/v1/start` succeeds.
//! - Kept armed (with `tun_interface = None`) across unexpected stops:
//!   `REPLACED`, `START_FAILED`, `EXITED`, `PROFILE_FAILED`, `LEASE_EXPIRED`,
//!   and `TAKEN_OVER` (the follow-up `Connect` then re-arms or disarms).
//! - Immediately disarmed on explicit user `Disconnect`, `SetKillSwitch(false)`,
//!   or `SERVICE_STOPPING` (even if no core is running).
//! - Strictly fail-closed: any firewall mount failure returns an explicit
//!   `KILL_SWITCH_ARM_FAILED` error and leaves no partial rules behind.

pub mod pf;
pub mod policy;
pub mod wfp;
#[cfg(windows)]
mod wfp_sys;

use crate::core::stop_reason;
use anyhow::{anyhow, Result};
use policy::{IngressEndpoint, KillSwitchPolicy};

/// Stable error code when the platform firewall refuses to arm Kill Switch.
pub const ERR_ARM_FAILED: &str = "KILL_SWITCH_ARM_FAILED";
/// Stable error code when disarming the platform firewall fails.
pub const ERR_DISARM_FAILED: &str = "KILL_SWITCH_DISARM_FAILED";
/// Stable error code when the service build has no Kill Switch backend.
#[cfg_attr(any(target_os = "macos", windows), allow(dead_code))]
pub const ERR_UNSUPPORTED: &str = "KILL_SWITCH_UNSUPPORTED";

/// Whether this platform's service supports Kill Switch.
pub const fn platform_supported() -> bool {
    cfg!(any(target_os = "macos", windows)) || cfg!(test)
}

/// Platform firewall backend controlled by [`KillSwitchManager`].
pub trait FirewallBackend: Send {
    /// Atomically installs or replaces the Kill Switch rules for `policy`.
    /// Must roll back any partial changes on error.
    fn apply(&mut self, policy: &KillSwitchPolicy) -> Result<()>;

    /// Atomically removes all Kill Switch rules. Idempotent.
    fn disarm(&mut self) -> Result<()>;
}

/// Fallback backend on unsupported platforms (always fails closed).
#[cfg(not(any(target_os = "macos", windows)))]
struct UnsupportedFirewall;

#[cfg(not(any(target_os = "macos", windows)))]
impl FirewallBackend for UnsupportedFirewall {
    fn apply(&mut self, _policy: &KillSwitchPolicy) -> Result<()> {
        Err(anyhow!("{ERR_UNSUPPORTED}: unsupported platform"))
    }

    fn disarm(&mut self) -> Result<()> {
        Ok(())
    }
}

pub fn default_backend() -> Box<dyn FirewallBackend> {
    #[cfg(target_os = "macos")]
    {
        Box::new(pf::PfFirewall::system())
    }
    #[cfg(windows)]
    {
        Box::new(wfp::WfpFirewall::new())
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        Box::new(UnsupportedFirewall)
    }
}

/// Idempotent cleanup of any leftover firewall state from a previous crashed
/// service process (called at service startup and uninstall).
#[cfg(target_os = "macos")]
pub fn cleanup_leftover_at_start(when: &str) {
    pf::cleanup_leftover(when);
}

#[cfg(not(target_os = "macos"))]
#[allow(dead_code)]
pub fn cleanup_leftover_at_start(_when: &str) {}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ArmedState {
    owner_user: Option<String>,
    policy: KillSwitchPolicy,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum State {
    #[default]
    Disarmed,
    Armed(ArmedState),
}

/// Manages Kill Switch arming, live updates, and disarming inside `CoreManager`.
pub struct KillSwitchManager {
    backend: Box<dyn FirewallBackend>,
    state: State,
}

impl Default for KillSwitchManager {
    fn default() -> Self {
        Self::with_backend(default_backend())
    }
}

impl KillSwitchManager {
    pub fn with_backend(backend: Box<dyn FirewallBackend>) -> Self {
        Self {
            backend,
            state: State::Disarmed,
        }
    }

    pub fn is_armed(&self) -> bool {
        matches!(self.state, State::Armed(_))
    }

    pub fn owner_user(&self) -> Option<&str> {
        match &self.state {
            State::Armed(armed) => armed.owner_user.as_deref(),
            State::Disarmed => None,
        }
    }

    pub fn is_armed_for_user(&self, caller_user: Option<&str>) -> bool {
        match &self.state {
            State::Armed(armed) => matches!(
                (armed.owner_user.as_deref(), caller_user),
                (Some(owner), Some(caller)) if owner == caller
            ),
            State::Disarmed => false,
        }
    }

    /// Atomically arms (or updates) Kill Switch with `policy`.
    /// On failure, returns `KILL_SWITCH_ARM_FAILED: ...` without transitioning
    /// from `Disarmed` to `Armed`.
    pub fn arm(&mut self, owner_user: Option<String>, policy: KillSwitchPolicy) -> Result<()> {
        if let Err(err) = self.backend.apply(&policy) {
            return Err(anyhow!("{ERR_ARM_FAILED}: {err:#}"));
        }
        log::info!(
            "kill switch armed (tun={:?}, ingresses={})",
            policy.tun_interface,
            policy.ingresses.len()
        );
        self.state = State::Armed(ArmedState { owner_user, policy });
        Ok(())
    }

    /// Updates the active TUN interface while armed (no-op while disarmed).
    pub fn set_tun_interface(&mut self, tun_interface: Option<String>) -> Result<()> {
        let State::Armed(armed) = &mut self.state else {
            return Ok(());
        };
        if armed.policy.tun_interface == tun_interface {
            return Ok(());
        }
        let mut next = armed.policy.clone();
        next.tun_interface = tun_interface;
        if let Err(err) = self.backend.apply(&next) {
            return Err(anyhow!("{ERR_ARM_FAILED}: {err:#}"));
        }
        log::info!("kill switch updated (tun={:?})", next.tun_interface);
        armed.policy = next;
        Ok(())
    }

    /// Updates the candidate ingress endpoint allowlist while armed (no-op
    /// while disarmed).
    pub fn update_ingresses(&mut self, ingresses: Vec<IngressEndpoint>) -> Result<()> {
        let State::Armed(armed) = &mut self.state else {
            return Ok(());
        };
        if armed.policy.ingresses == ingresses {
            return Ok(());
        }
        let mut next = armed.policy.clone();
        next.ingresses = ingresses;
        if let Err(err) = self.backend.apply(&next) {
            return Err(anyhow!("{ERR_ARM_FAILED}: {err:#}"));
        }
        log::info!("kill switch updated (ingresses={})", next.ingresses.len());
        armed.policy = next;
        Ok(())
    }

    /// Immediately disarms Kill Switch and clears armed state. Idempotent.
    pub fn disarm(&mut self) -> Result<()> {
        if matches!(self.state, State::Disarmed) {
            return Ok(());
        }
        let result = self
            .backend
            .disarm()
            .map_err(|err| anyhow!("{ERR_DISARM_FAILED}: {err:#}"));
        if result.is_ok() {
            log::info!("kill switch disarmed");
            self.state = State::Disarmed;
        }
        result
    }

    /// Applies the session-scoped lifecycle invariant when `ppvpn-core` stops.
    ///
    /// - `DISCONNECTED` and `SERVICE_STOPPING` disarm immediately.
    /// - All abnormal/transitional stops (`REPLACED`, `START_FAILED`,
    ///   `EXITED`, `PROFILE_FAILED`, `LEASE_EXPIRED`, `TAKEN_OVER`) keep Kill
    ///   Switch armed and remove the stopped TUN interface from the allowlist.
    pub fn on_core_stopped(&mut self, reason: &str, keep_on_disconnect: bool) -> Result<()> {
        if !self.is_armed() {
            return Ok(());
        }
        let should_disarm = match reason {
            stop_reason::SERVICE_STOPPING => true,
            stop_reason::DISCONNECTED => !keep_on_disconnect,
            _ => false,
        };
        if should_disarm {
            self.disarm()
        } else {
            if let Err(err) = self.set_tun_interface(None) {
                log::error!(
                    "kill switch failed to clear stopped TUN interface ({reason}): {err:#}"
                );
            }
            Ok(())
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    pub(crate) struct FakeFirewallState {
        pub(crate) applied: Vec<KillSwitchPolicy>,
        pub(crate) disarms: usize,
        pub(crate) fail_apply: bool,
        pub(crate) fail_disarm: bool,
        pub(crate) currently_armed: bool,
    }

    pub(crate) struct FakeFirewall {
        pub(crate) state: Arc<Mutex<FakeFirewallState>>,
    }

    impl FakeFirewall {
        pub(crate) fn new() -> (Self, Arc<Mutex<FakeFirewallState>>) {
            let state = Arc::new(Mutex::new(FakeFirewallState::default()));
            (
                Self {
                    state: state.clone(),
                },
                state,
            )
        }
    }

    impl FirewallBackend for FakeFirewall {
        fn apply(&mut self, policy: &KillSwitchPolicy) -> Result<()> {
            let mut s = self.state.lock().unwrap();
            if s.fail_apply {
                return Err(anyhow!("injected firewall failure"));
            }
            s.currently_armed = true;
            s.applied.push(policy.clone());
            Ok(())
        }

        fn disarm(&mut self) -> Result<()> {
            let mut s = self.state.lock().unwrap();
            if s.fail_disarm {
                return Err(anyhow!("injected disarm failure"));
            }
            s.currently_armed = false;
            s.disarms += 1;
            Ok(())
        }
    }

    #[test]
    fn state_transitions_and_stop_reason_invariants() {
        let (fw, state) = FakeFirewall::new();
        let mut mgr = KillSwitchManager::with_backend(Box::new(fw));
        assert!(!mgr.is_armed());

        // Arm before start (no TUN yet).
        let policy = KillSwitchPolicy {
            tun_interface: None,
            ingresses: vec![IngressEndpoint {
                ip: "203.0.113.10".parse().unwrap(),
                port: 443,
            }],
        };
        mgr.arm(Some("501".into()), policy.clone()).unwrap();
        assert!(mgr.is_armed());
        assert!(mgr.is_armed_for_user(Some("501")));
        assert!(!mgr.is_armed_for_user(Some("502")));

        // Attach active TUN once core started.
        mgr.set_tun_interface(Some("utun5".into())).unwrap();
        assert_eq!(
            state
                .lock()
                .unwrap()
                .applied
                .last()
                .unwrap()
                .tun_interface
                .as_deref(),
            Some("utun5")
        );

        // Abnormal / transitional stops keep Kill Switch armed and clear TUN interface.
        for reason in [
            stop_reason::REPLACED,
            stop_reason::START_FAILED,
            stop_reason::EXITED,
            stop_reason::PROFILE_FAILED,
            stop_reason::LEASE_EXPIRED,
            stop_reason::TAKEN_OVER,
        ] {
            mgr.set_tun_interface(Some("utun5".into())).unwrap();
            mgr.on_core_stopped(reason, false).unwrap();
            assert!(mgr.is_armed(), "{reason} must keep kill switch armed");
            assert!(state.lock().unwrap().currently_armed);
            assert_eq!(
                state.lock().unwrap().applied.last().unwrap().tun_interface,
                None,
                "{reason} must remove stopped TUN interface"
            );
        }

        // Disconnect with keep_on_disconnect=true keeps armed (recover gap).
        mgr.set_tun_interface(Some("utun6".into())).unwrap();
        mgr.on_core_stopped(stop_reason::DISCONNECTED, true)
            .unwrap();
        assert!(mgr.is_armed());
        assert_eq!(
            state.lock().unwrap().applied.last().unwrap().tun_interface,
            None
        );

        // Explicit Disconnect (keep_on_disconnect=false) disarms immediately.
        mgr.on_core_stopped(stop_reason::DISCONNECTED, false)
            .unwrap();
        assert!(!mgr.is_armed());
        assert!(!state.lock().unwrap().currently_armed);
        assert_eq!(state.lock().unwrap().disarms, 1);

        // SERVICE_STOPPING always disarms even if keep_on_disconnect were true.
        mgr.arm(Some("501".into()), policy).unwrap();
        mgr.on_core_stopped(stop_reason::SERVICE_STOPPING, true)
            .unwrap();
        assert!(!mgr.is_armed());
        assert!(!state.lock().unwrap().currently_armed);
        assert_eq!(state.lock().unwrap().disarms, 2);
    }

    #[test]
    fn arm_failure_stays_disarmed_and_returns_stable_code() {
        let (fw, state) = FakeFirewall::new();
        state.lock().unwrap().fail_apply = true;
        let mut mgr = KillSwitchManager::with_backend(Box::new(fw));
        let err = mgr
            .arm(Some("501".into()), KillSwitchPolicy::default())
            .unwrap_err();
        assert!(err.to_string().starts_with(ERR_ARM_FAILED));
        assert!(!mgr.is_armed());
    }
}
