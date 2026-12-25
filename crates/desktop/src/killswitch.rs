//! Desktop Enhanced Mode Kill Switch state helpers.
//!
//! Keeps Kill Switch configuration, error code constants, and slow-backoff
//! eligibility isolated from `enhanced.rs`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::errors::{ClientErrorInfo, ErrorCode};
use crate::ConnectionPhase;

/// Reason detail when the user enabled Kill Switch but the installed
/// privileged service predates Kill Switch support (strict Fail-Closed).
pub(crate) const KILL_SWITCH_UNSUPPORTED: &str = "KILL_SWITCH_UNSUPPORTED";
/// Reason detail when the service failed to arm platform firewall rules.
pub(crate) const KILL_SWITCH_ARM_FAILED: &str = "KILL_SWITCH_ARM_FAILED";
/// Reason detail when launch-time `Enhanced::restore` detects Kill Switch is
/// still armed on the service after an unexpected UI crash (`LEASE_EXPIRED`).
pub(crate) const KILL_SWITCH_RESTORED_BLOCKED: &str = "KILL_SWITCH_RESTORED_BLOCKED";

/// Interval between background auto-reconnect attempts after fast backoff
/// exhausts while Kill Switch is holding traffic blocked (60 s in production).
pub(crate) const SLOW_BACKOFF_INTERVAL: Duration = if cfg!(test) {
    Duration::from_millis(80)
} else {
    Duration::from_secs(60)
};

/// Shared Kill Switch preference (persisted in `client-settings.json`,
/// off by default). Read by `Enhanced` on connect / recovery and mutated by
/// `Client::set_kill_switch`.
#[derive(Clone, Debug, Default)]
pub(crate) struct KillSwitchCell {
    enabled: Arc<AtomicBool>,
}

impl KillSwitchCell {
    pub(crate) fn new(enabled: bool) -> Self {
        Self {
            enabled: Arc::new(AtomicBool::new(enabled)),
        }
    }

    pub(crate) fn get(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }

    pub(crate) fn set(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::SeqCst);
    }
}

/// Whether `Enhanced` should run the 60 s slow-backoff background auto-reconnect
/// loop while Kill Switch is armed and blocking direct traffic.
///
/// Product decision (#665):
/// - Runs in blocked `Error` state when `desired_on == true`.
/// - Never preempts `ServiceBusy` / `ServiceOwnedByAnotherUser`.
/// - Never fights external VPN route takeover (`Contended` / `TUN_ROUTING_TAKEN_OVER`).
/// - Never loops on fatal capability, signature, install-cancel, or profile errors.
pub(crate) fn should_slow_reconnect(
    phase: ConnectionPhase,
    reason: Option<&ClientErrorInfo>,
) -> bool {
    if phase != ConnectionPhase::Error {
        return false;
    }
    let Some(info) = reason else {
        return true;
    };
    if matches!(
        info.code,
        ErrorCode::ServiceBusy
            | ErrorCode::ServiceOwnedByAnotherUser
            | ErrorCode::NetworkPathContended
            | ErrorCode::ServiceIncompatible
            | ErrorCode::ServiceClientRejected
            | ErrorCode::ServiceInstallCancelled
            | ErrorCode::ServiceInstallFailed
            | ErrorCode::ProfileInvalid
            | ErrorCode::ProfileExpired
            | ErrorCode::NoSubscription
            | ErrorCode::SubscriptionExpired
            | ErrorCode::TeamDisabled
    ) {
        return false;
    }
    if info.detail.starts_with("DISCONNECT_UNCONFIRMED")
        || info.detail.starts_with(KILL_SWITCH_UNSUPPORTED)
        || info.detail.starts_with(KILL_SWITCH_ARM_FAILED)
        || info.detail.contains("SERVICE_NOT_INSTALLED")
    {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_reconnect_policy_matches_product_decisions() {
        assert!(should_slow_reconnect(
            ConnectionPhase::Error,
            Some(&ClientErrorInfo::new(
                ErrorCode::ConnectFailed,
                "HEALTH_ENTRANCE_FAILED"
            ))
        ));
        assert!(should_slow_reconnect(
            ConnectionPhase::Error,
            Some(&ClientErrorInfo::new(
                ErrorCode::ServiceUnavailable,
                "SERVICE_WATCH_LOST: eof"
            ))
        ));
        assert!(should_slow_reconnect(
            ConnectionPhase::Error,
            Some(&ClientErrorInfo::new(
                ErrorCode::ConnectFailed,
                KILL_SWITCH_RESTORED_BLOCKED
            ))
        ));

        // Never preempt another session/user or external VPN route contention.
        for code in [
            ErrorCode::ServiceBusy,
            ErrorCode::ServiceOwnedByAnotherUser,
            ErrorCode::ServiceIncompatible,
            ErrorCode::ServiceClientRejected,
            ErrorCode::ServiceInstallCancelled,
            ErrorCode::ProfileInvalid,
            ErrorCode::ProfileExpired,
        ] {
            assert!(
                !should_slow_reconnect(
                    ConnectionPhase::Error,
                    Some(&ClientErrorInfo::new(code, "x"))
                ),
                "{code:?} must not slow-reconnect"
            );
        }
        assert!(!should_slow_reconnect(
            ConnectionPhase::Contended,
            Some(&ClientErrorInfo::new(
                ErrorCode::NetworkPathContended,
                "TUN_ROUTING_TAKEN_OVER"
            ))
        ));
        assert!(!should_slow_reconnect(
            ConnectionPhase::Error,
            Some(&ClientErrorInfo::new(
                ErrorCode::ConnectFailed,
                "KILL_SWITCH_ARM_FAILED: pfctl error"
            ))
        ));
    }
}
