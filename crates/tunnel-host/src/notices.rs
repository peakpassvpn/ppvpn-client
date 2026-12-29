//! Background domain-block notice forwarding and persistence for mobile
//! tunnel extensions (`PacketTunnelProvider` on iOS, `TunnelService` on
//! Android).
//!
//! When the tunnel engine emits [`ppvpn_core::Event::DomainBlocked`]:
//! 1. Atomically writes `latest-block-notice.json` into the shared client
//!    `data_dir` (`socket.parent()`) so the main Flutter UI process can show
//!    the foreground notice banner even if it was suspended when the rejection
//!    occurred.
//! 2. Delivers a JSON payload to the optional repeatable [`NoticeCallback`] so
//!    the background extension can post an OS local notification while the
//!    user is in another app (e.g. a mobile browser).

use std::collections::BTreeMap;
use std::ffi::{c_char, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, ThreadId};

use ppvpn_core::{resolve_localized_text, BlockNoticeEvent, Event, EventItem, EventKind};
use serde_json::{json, Value};

use crate::host::Shared;

/// Shared file written atomically in `data_dir` (`socket.parent()`) when a
/// block notice fires inside the mobile tunnel process.
pub const LATEST_BLOCK_NOTICE_FILE: &str = "latest-block-notice.json";

const APP_SETTINGS_FILE: &str = "app-settings.json";

type Handler = Arc<dyn Fn(&CStr) + Send + Sync>;

/// Repeatable native callback drained on [`NoticeCallback::cancel_and_wait`]
/// before [`crate::ppvpn_tunnel_stop`] returns.
#[derive(Clone)]
pub struct NoticeCallback(Arc<Inner>);

struct Inner {
    state: Mutex<State>,
    finished: Condvar,
}

struct State {
    cancelled: bool,
    active_threads: Vec<ThreadId>,
    handler: Option<Handler>,
}

impl NoticeCallback {
    pub fn new(function: extern "C" fn(*mut c_void, *const c_char), context: *mut c_void) -> Self {
        let context = context as usize;
        Self::from_fn(move |payload| function(context as *mut c_void, payload.as_ptr()))
    }

    pub(crate) fn from_fn(function: impl Fn(&CStr) + Send + Sync + 'static) -> Self {
        Self(Arc::new(Inner {
            state: Mutex::new(State {
                cancelled: false,
                active_threads: Vec::new(),
                handler: Some(Arc::new(function)),
            }),
            finished: Condvar::new(),
        }))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn is_running(&self) -> bool {
        !self.lock().active_threads.is_empty()
    }

    pub(crate) fn notify(&self, json_payload: &str) {
        let Ok(cstr) = CString::new(json_payload) else {
            return;
        };
        let tid = thread::current().id();
        let handler = {
            let mut state = self.lock();
            if state.cancelled {
                return;
            }
            let Some(handler) = state.handler.clone() else {
                return;
            };
            state.active_threads.push(tid);
            handler
        };

        struct Guard<'a>(&'a NoticeCallback, ThreadId);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                let mut state = self.0.lock();
                if let Some(pos) = state.active_threads.iter().position(|id| *id == self.1) {
                    state.active_threads.swap_remove(pos);
                }
                if state.active_threads.is_empty() {
                    self.0 .0.finished.notify_all();
                }
            }
        }
        let _guard = Guard(self, tid);
        handler(&cstr);
    }

    pub(crate) fn cancel_and_wait(&self) {
        let current = thread::current().id();
        let mut state = self.lock();
        state.cancelled = true;
        let dropped_handler = state.handler.take();
        while state.active_threads.iter().any(|id| *id != current) {
            state = self
                .0
                .finished
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
        drop(state);
        drop(dropped_handler);
    }
}

pub(crate) async fn run(
    shared: Shared,
    data_dir: Option<PathBuf>,
    callback: Option<NoticeCallback>,
) {
    let mut events = shared.engine.subscribe(&[EventKind::DomainBlocked]);
    let mut shutdown = shared.shutdown.clone();
    loop {
        tokio::select! {
            item = events.recv() => match item {
                Some(EventItem::Event {
                    event: Event::DomainBlocked {
                        at,
                        domain,
                        title,
                        message,
                        help_url,
                    },
                }) => {
                    let event = BlockNoticeEvent {
                        at,
                        domain,
                        title,
                        message,
                        help_url,
                    };
                    if let Some(ref dir) = data_dir {
                        persist_latest_notice(dir, &event);
                    }
                    if let Some(cb) = callback.clone() {
                        let configured_lang = data_dir
                            .as_deref()
                            .and_then(read_saved_ui_language);
                        let payload = build_callback_payload(&event, configured_lang.as_deref());
                        let _ = tokio::task::spawn_blocking(move || {
                            cb.notify(&payload);
                        })
                        .await;
                    }
                }
                Some(_) => continue,
                None => return,
            },
            _ = shutdown.changed() => return,
        }
    }
}

fn persist_latest_notice(data_dir: &Path, event: &BlockNoticeEvent) {
    let Ok(bytes) = serde_json::to_vec(event) else {
        return;
    };
    let tmp = data_dir.join(format!("{LATEST_BLOCK_NOTICE_FILE}.tmp"));
    let dst = data_dir.join(LATEST_BLOCK_NOTICE_FILE);
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, &dst);
    }
}

fn read_saved_ui_language(data_dir: &Path) -> Option<String> {
    let bytes = std::fs::read(data_dir.join(APP_SETTINGS_FILE)).ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    let raw = value
        .get("Language")
        .or_else(|| value.get("language"))
        .and_then(Value::as_str)?
        .trim();
    match raw.to_ascii_lowercase().as_str() {
        "zh" | "zh-cn" => Some("zh-CN".to_owned()),
        "zh-hant" | "zh-tw" | "zh-hk" => Some("zh-Hant".to_owned()),
        "en" => Some("en".to_owned()),
        _ => None,
    }
}

fn build_callback_payload(event: &BlockNoticeEvent, explicit_locale: Option<&str>) -> String {
    let resolved = |map: &BTreeMap<String, String>, fallback_locale: &str| {
        resolve_localized_text(map, explicit_locale.unwrap_or(fallback_locale)).unwrap_or_default()
    };
    json!({
        "domain": event.domain,
        "at": event.at,
        "explicit_locale": explicit_locale,
        "title": explicit_locale.map(|loc| resolved(&event.title, loc)),
        "message": explicit_locale.map(|loc| resolved(&event.message, loc)),
        "title_zh_cn": resolve_localized_text(&event.title, "zh-CN").unwrap_or_default(),
        "title_zh_hant": resolve_localized_text(&event.title, "zh-Hant").unwrap_or_default(),
        "title_en": resolve_localized_text(&event.title, "en").unwrap_or_default(),
        "message_zh_cn": resolve_localized_text(&event.message, "zh-CN").unwrap_or_default(),
        "message_zh_hant": resolve_localized_text(&event.message, "zh-Hant").unwrap_or_default(),
        "message_en": resolve_localized_text(&event.message, "en").unwrap_or_default(),
        "help_url": event.help_url,
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use chrono::TimeZone;

    use super::*;

    extern "C" fn bump(ctx: *mut c_void, _: *const c_char) {
        let counter = unsafe { &*(ctx as *const AtomicUsize) };
        counter.fetch_add(1, Ordering::SeqCst);
    }

    #[test]
    fn repeatable_notice_callback_fires_multiple_times_and_stops_cleanly() {
        let counter = AtomicUsize::new(0);
        let cb = NoticeCallback::new(bump, std::ptr::from_ref(&counter).cast_mut().cast());
        cb.notify(r#"{"domain":"a.example"}"#);
        cb.notify(r#"{"domain":"b.example"}"#);
        assert_eq!(counter.load(Ordering::SeqCst), 2);
        cb.cancel_and_wait();
        cb.notify(r#"{"domain":"c.example"}"#);
        assert_eq!(counter.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn callback_payload_carries_all_locale_variants_and_honors_explicit_language() {
        let event = BlockNoticeEvent {
            at: chrono::Utc.with_ymd_and_hms(2026, 12, 29, 6, 0, 0).unwrap(),
            domain: "example.com".into(),
            title: BTreeMap::from([
                ("zh-CN".into(), "简体标题".into()),
                ("zh-Hant".into(), "繁體標題".into()),
                ("en".into(), "English title".into()),
            ]),
            message: BTreeMap::from([
                ("zh-CN".into(), "简体说明".into()),
                ("en".into(), "English body".into()),
            ]),
            help_url: Some("https://www.example.test/guides/policy".into()),
        };

        let auto_json: Value = serde_json::from_str(&build_callback_payload(&event, None)).unwrap();
        assert!(auto_json["title"].is_null());
        assert_eq!(auto_json["title_zh_cn"], "简体标题");
        assert_eq!(auto_json["title_zh_hant"], "繁體標題");
        assert_eq!(auto_json["title_en"], "English title");
        assert_eq!(auto_json["message_zh_hant"], "简体说明");

        let explicit_en: Value =
            serde_json::from_str(&build_callback_payload(&event, Some("en"))).unwrap();
        assert_eq!(explicit_en["title"], "English title");
        assert_eq!(explicit_en["message"], "English body");
    }
}
