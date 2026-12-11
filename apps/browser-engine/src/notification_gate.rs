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

use cef::{
    Browser, CefString, CefStringUserfree, ImplBrowser, ImplFrame, ImplListValue,
    ImplProcessMessage, sys,
};

use crate::output::Output;
use crate::wire::EngineMsg;

const MAX_TRACKED: usize = 64;
pub(crate) const MAX_TITLE: usize = 256;
pub(crate) const MAX_BODY: usize = 1024;

/// Decodes at most `max_chars` Unicode scalar values directly from a `CefStringUserfree` without
/// copying the full underlying UTF-16 buffer (bounding IPC allocations before they happen).
pub(crate) fn decode_bounded_cef_string(raw: &CefStringUserfree, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let Some(raw_ref) = Option::<&sys::_cef_string_utf16_t>::from(raw) else {
        return String::new();
    };
    let borrowed = CefString::from(std::ptr::from_ref(raw_ref));
    let Some(units) = borrowed.as_slice() else {
        return String::new();
    };
    let prefix = &units[..units.len().min(max_chars.saturating_mul(2))];
    let mut out = String::with_capacity(prefix.len().min(max_chars));
    for ch in char::decode_utf16(prefix.iter().copied()).take(max_chars) {
        out.push(ch.unwrap_or(char::REPLACEMENT_CHARACTER));
    }
    out
}

/// Returns `true` when any policy in a `Content-Security-Policy` header value enforces a
/// `sandbox` directive without `allow-same-origin` (giving the document an opaque `"null"`
/// origin even when its URL is `https://...`).
pub(crate) fn csp_sandboxes_origin(header_value: &str) -> bool {
    for policy in header_value.split(',') {
        for directive in policy.split(';') {
            let mut tokens = directive.split_ascii_whitespace();
            let Some(name) = tokens.next() else { continue };
            if name.eq_ignore_ascii_case("sandbox") {
                if !tokens.any(|t| t.eq_ignore_ascii_case("allow-same-origin")) {
                    return true;
                }
                break;
            }
        }
    }
    false
}

fn normalize_doc_url(url: &str) -> &str {
    url.split('#').next().unwrap_or(url)
}

fn truncate_chars(mut s: String, max_chars: usize) -> String {
    if let Some((idx, _)) = s.char_indices().nth(max_chars) {
        s.truncate(idx);
    }
    s
}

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
    main_sandboxed: Vec<(String, bool)>,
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

    pub fn record_main_response_sandboxed(&self, url: &str, sandboxed: bool) {
        let key = normalize_doc_url(url);
        if key.is_empty() {
            return;
        }
        let mut state = self.state.lock().unwrap();
        if let Some(pos) = state.main_sandboxed.iter().position(|(u, _)| u == key) {
            state.main_sandboxed.remove(pos);
        } else if state.main_sandboxed.len() >= MAX_TRACKED {
            state.main_sandboxed.remove(0);
        }
        state.main_sandboxed.push((key.to_owned(), sandboxed));
    }

    pub fn is_main_sandboxed(&self, url: &str) -> bool {
        let key = normalize_doc_url(url);
        self.state
            .lock()
            .unwrap()
            .main_sandboxed
            .iter()
            .rev()
            .find(|(u, _)| u == key)
            .is_some_and(|(_, sandboxed)| *sandboxed)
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
        permission_granted: bool,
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
                if !permission_granted {
                    return;
                }
                let notif_id = (self.next_notif.fetch_add(1, Ordering::Relaxed) + 1).to_string();
                {
                    let mut state = self.state.lock().unwrap();
                    if state.shown.len() >= MAX_TRACKED {
                        state.shown.remove(0);
                    }
                    state.shown.push((notif_id.clone(), key));
                }
                let title = truncate_chars(title, MAX_TITLE);
                let body = truncate_chars(body, MAX_BODY);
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
