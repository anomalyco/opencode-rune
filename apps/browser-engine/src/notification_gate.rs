//! A page's notifications reach the person through the app's own system notifications, as
//! official's Electron shows them (its `Notification` is the system's, under the app's name).
//!
//! The engine's own Chromium shows nothing a person sees: it has no Start-menu identity on
//! Windows and no notification rights on macOS, so `new Notification()` fired `show` and vanished.
//! The page's `Notification` and `ServiceWorkerRegistration.showNotification` therefore go through
//! CEF's native renderer V8 bridge (`helper.rs` + `SidecarTabClient::on_process_message_received`)
//! once Chromium's own permission for the site is `granted`; the engine sends them to the app as
//! extension-style toasts under `page:<tab id>`, and a toast's click or close comes back via a
//! targeted `CefProcessMessage` to the originating frame.
//!
//! Using CEF's native renderer bridge instead of CDP keeps ordinary human tabs free of always-on
//! `Runtime.enable`, `Target.setAutoAttach`, and `globalThis` bindings (#2430).

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use cef::{Browser, CefString, ImplBrowser, ImplFrame, ImplListValue, ImplProcessMessage, sys};

use crate::output::Output;
use crate::wire::EngineMsg;

const MAX_TRACKED: usize = 64;
pub(crate) const MAX_TITLE: usize = 256;
pub(crate) const MAX_BODY: usize = 1024;

pub(crate) const MSG_NOTIF: &str = "opencode.notif";
pub(crate) const MSG_NOTIF_EVENT: &str = "opencode.notif_event";

#[derive(Clone, PartialEq, Eq)]
struct PageNotifKey {
    frame_id: String,
    ctx_gen: i32,
    page_id: i32,
}

#[derive(Default)]
struct State {
    shown: Vec<(String, PageNotifKey)>,
}

pub struct TabNotificationGate {
    next_notif: AtomicU64,
    state: Mutex<State>,
}

impl TabNotificationGate {
    pub fn new() -> Self {
        Self {
            next_notif: AtomicU64::new(0),
            state: Mutex::new(State::default()),
        }
    }

    pub fn on_frame_destroyed(&self, frame_id: &str) {
        self.state.lock().unwrap().shown.retain(|(_, k)| k.frame_id != frame_id);
    }

    pub fn send_event(&self, browser: &Browser, notif_id: &str, clicked: bool) -> bool {
        let key = {
            let mut state = self.state.lock().unwrap();
            let Some(at) = state.shown.iter().position(|(id, _)| id == notif_id) else {
                return false;
            };
            if clicked { state.shown[at].1.clone() } else { state.shown.remove(at).1 }
        };
        let Some(frame) = browser.frame_by_identifier(Some(&CefString::from(key.frame_id.as_str()))) else {
            return false;
        };
        let Some(mut msg) = cef::process_message_create(Some(&MSG_NOTIF_EVENT.into())) else {
            return false;
        };
        let Some(args) = msg.argument_list() else {
            return false;
        };
        args.set_int(0, key.ctx_gen);
        args.set_int(1, key.page_id);
        args.set_bool(2, i32::from(clicked));
        frame.send_process_message(sys::cef_process_id_t::PID_RENDERER.into(), Some(&mut msg));
        true
    }

    #[allow(clippy::too_many_arguments)]
    pub fn handle_renderer_msg(
        &self,
        tab_id: u64,
        frame_id: String,
        origin: String,
        op: &str,
        ctx_gen: i32,
        page_id: i32,
        title: String,
        body: String,
        out_tx: &Output,
    ) {
        if page_id <= 0 || ctx_gen <= 0 || frame_id.is_empty() {
            return;
        }
        let key = PageNotifKey { frame_id, ctx_gen, page_id };
        match op {
            "show" => {
                let notif_id = (self.next_notif.fetch_add(1, Ordering::Relaxed) + 1).to_string();
                {
                    let mut state = self.state.lock().unwrap();
                    if state.shown.len() >= MAX_TRACKED {
                        state.shown.remove(0);
                    }
                    state.shown.push((notif_id.clone(), key));
                }
                let title: String = title.chars().take(MAX_TITLE).collect();
                let body: String = body.chars().take(MAX_BODY).collect();
                // `page:<tab>` keeps them apart from extensions' own; the origin goes under the
                // page's text, so a page can't pass for the app or another site.
                let host = url::Url::parse(&origin)
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_owned))
                    .unwrap_or(origin);
                let _ = out_tx.send(EngineMsg::ExtensionNotificationShow {
                    ext_id: format!("page:{tab_id}"),
                    ext_name: title,
                    notif_id,
                    body: if body.is_empty() { host } else { format!("{body}\n{host}") },
                });
            }
            "close" => {
                let removed = {
                    let mut state = self.state.lock().unwrap();
                    state.shown.iter().position(|(_, k)| *k == key).map(|at| state.shown.remove(at).0)
                };
                if let Some(notif_id) = removed {
                    let _ = out_tx.send(EngineMsg::ExtensionNotificationClear {
                        ext_id: format!("page:{tab_id}"),
                        notif_id,
                    });
                }
            }
            _ => {}
        }
    }
}
