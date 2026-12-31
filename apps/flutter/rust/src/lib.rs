//! The Flutter desktop prototype's bridge (#387): flutter_rust_bridge
//! generates the Dart side from [`api`]. ci.yml runs the codegen, which adds
//! `mod frb_generated;` here; nothing generated is committed.

#[cfg(target_os = "android")]
mod android;
pub mod api;
mod aumid;
mod autostart;
mod bridge;
#[cfg(target_os = "macos")]
mod cf;
mod credentials;
mod dirs;
mod hooks;
mod instance;
mod local_notify;
mod messages;
mod settings;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod silent;
#[cfg(any(target_os = "android", target_os = "ios"))]
mod silent {
    use crate::api::{UiSilentPrepared, UiSilentUpdate};

    pub(crate) fn auto_update() -> Option<bool> {
        None
    }

    pub(crate) fn set_auto_update(_enabled: bool) -> bool {
        false
    }

    pub(crate) fn start_hidden() -> bool {
        false
    }

    pub(crate) fn take_update_relaunch() -> bool {
        false
    }

    pub(crate) fn mark_user_quit() {}

    pub(crate) fn quit_after_relaunch() -> bool {
        false
    }

    pub(crate) fn clear_start_hidden() {}

    pub(crate) async fn state() -> UiSilentUpdate {
        UiSilentUpdate {
            available: false,
            installing: false,
            updated_to: None,
        }
    }

    pub(crate) async fn prepare() -> UiSilentPrepared {
        UiSilentPrepared::Prompt
    }

    pub(crate) fn launch_install_pending() -> bool {
        false
    }

    pub(crate) async fn install_at_launch(_hidden: bool) -> bool {
        false
    }

    pub(crate) async fn install(_relaunch: bool) -> bool {
        false
    }
}
mod update;
mod wns;
