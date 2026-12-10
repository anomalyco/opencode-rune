//! Bounded server-event wake routing and empty-goal session cache for dormant bundled plugins
//! (`goal` and `usage`). Keeps `goal` asleep on sessions confirmed to have no `/goal` and keeps
//! `usage` asleep while the Model Picker is closed, waking either immediately on matching SSE
//! events so live `/goal` pills and `opencode#66845` low-credit warnings stay 100% current.

use std::collections::VecDeque;

use crate::App;
use crate::plugin_host::services;

/// Maximum `(server_id, session_id)` pairs remembered as confirmed no-goal sessions.
const MAX_GOAL_EMPTY_ENTRIES: usize = 64;
/// Minimum capacity retained after shrink hysteresis.
const GOAL_EMPTY_MIN_CAP: usize = 16;

/// Bounded FIFO cache of `(server_id, session_id)` pairs where `goal` ran on a connected live
/// server, settled with no visible composer pill, and slept cleanly.
#[derive(Default)]
pub(super) struct GoalEmptyCache {
    entries: VecDeque<(String, String)>,
}

impl GoalEmptyCache {
    pub(super) fn contains(&self, server_id: &str, session_id: &str) -> bool {
        self.entries.iter().any(|(srv, sid)| srv == server_id && sid == session_id)
    }

    pub(super) fn note_empty(&mut self, server_id: &str, session_id: &str) {
        if let Some(pos) = self.entries.iter().position(|(srv, sid)| srv == server_id && sid == session_id) {
            if pos + 1 == self.entries.len() {
                return;
            }
            if let Some(pair) = self.entries.remove(pos) {
                self.entries.push_back(pair);
                return;
            }
        }
        if self.entries.len() >= MAX_GOAL_EMPTY_ENTRIES {
            self.entries.pop_front();
        }
        self.entries.push_back((server_id.to_owned(), session_id.to_owned()));
    }

    pub(super) fn invalidate_session(&mut self, server_id: &str, session_id: &str) {
        self.entries.retain(|(srv, sid)| !(srv == server_id && sid == session_id));
        self.shrink_if_sparse();
    }

    pub(super) fn invalidate_server(&mut self, server_id: &str) {
        self.entries.retain(|(srv, _)| srv != server_id);
        self.shrink_if_sparse();
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.entries.shrink_to(0);
    }

    fn shrink_if_sparse(&mut self) {
        if self.entries.capacity() > MAX_GOAL_EMPTY_ENTRIES && self.entries.len().saturating_mul(4) <= self.entries.capacity() {
            self.entries.shrink_to(self.entries.len().max(GOAL_EMPTY_MIN_CAP));
        }
    }

    pub(super) fn estimated_bytes(&self) -> usize {
        let mut total = self.entries.capacity().saturating_mul(std::mem::size_of::<(String, String)>());
        for (srv, sid) in &self.entries {
            total = total.saturating_add(srv.capacity()).saturating_add(sid.capacity());
        }
        total
    }
}

/// Whether dormant bundled `goal` needs to wake to probe `session` on the active server.
/// Offline/fixture windows (`!app.live()`) and sessions already confirmed to have no goal stay
/// asleep until an SSE `rpc.opencode.goal.changed` event or reconnect invalidates them.
pub(crate) fn goal_needs_wake(app: &App, session: &str) -> bool {
    if !app.live() {
        return false;
    }
    let srv = services::session::server_id(crate::servers::runtime::active(app));
    !rune::Tracked::untracked(&app.plugins)
        .dormant
        .active
        .goal_empty
        .borrow()
        .contains(&srv, session)
}

/// Records the active session as confirmed no-goal when `goal` sleeps after sitting idle on a
/// live, connected session with an evaluated `None` pill answer.
pub(super) fn note_goal_slept(app: &App) {
    if !app.live() || crate::reconnect::down(app) {
        return;
    }
    let crate::Route::Session { id: session, .. } = rune::Tracked::untracked(&app.route) else {
        return;
    };
    let srv = services::session::server_id(crate::servers::runtime::active(app));
    rune::Tracked::untracked(&app.plugins)
        .dormant
        .active
        .goal_empty
        .borrow_mut()
        .note_empty(&srv, session);
}

/// Drops any cached empty-goal entry for the routed session when `goal` starts so it must confirm
/// an empty answer fresh before sleeping again.
pub(super) fn note_goal_woke(app: &App) {
    let Some(session) = app.active_session_id() else {
        return;
    };
    let srv = services::session::server_id(crate::servers::runtime::active(app));
    rune::Tracked::untracked(&app.plugins)
        .dormant
        .active
        .goal_empty
        .borrow_mut()
        .invalidate_session(&srv, session);
}

/// Clears cached no-goal entries for `server` after an SSE open/reconnect so any goal created
/// while disconnected is discovered immediately if a session on `server` is active.
pub(crate) fn invalidate_goal_server(app: &App, server: &opencode_kit::servers::ServerKey) {
    let srv = services::session::server_id(server);
    let plugins = rune::Tracked::untracked(&app.plugins);
    plugins.dormant.active.goal_empty.borrow_mut().invalidate_server(&srv);
    if plugins.dormant.asleep.contains_key("goal")
        && app.live()
        && app.active_session_id().is_some()
        && server == crate::servers::runtime::active(app)
    {
        super::dormant::want_now(app, "goal");
    }
}

fn event_payload(data: &serde_json::Value) -> &serde_json::Value {
    if data.is_object()
        && data.get("sessionID").is_none()
        && let Some(inner) = data.get("data").filter(|v| v.is_object())
    {
        return inner;
    }
    data
}

/// Whether plugin `i`'s composer pills keep it awake on `session`. Bundled `goal` stays pinned
/// until `pill_views` evaluates `session` under the live VM and while any pill is visible, then
/// sleeps once evaluated `None` (re-waking on `rpc.opencode.goal.changed` or an unchecked session).
pub(super) fn has_visible_composer_pill(
    app: &App,
    i: usize,
    id: &str,
    session: &str,
    record: &opencode_plugin_runtime::dormant::Record,
) -> bool {
    if !record.window.get("composer_pills").is_some_and(|es| !es.is_empty()) {
        return false;
    }
    if id != "goal" {
        return true;
    }
    let plugins = rune::Tracked::untracked(&app.plugins);
    let p = &plugins.list[i];
    let c = p.half.contribs.borrow();
    if c.composer_pills.is_empty() {
        return false;
    }
    let vm = p.half.adopted_vm.get();
    let answers = plugins.pill_answers.borrow();
    c.composer_pills.iter().any(|pill| {
        answers
            .iter()
            .find(|((k, sid), e)| *k == pill.key && sid == session && e.vm == vm)
            .is_none_or(|(_, e)| e.value.is_some())
    })
}

/// Handles dormant wake triggers for `rpc.opencode.goal.changed` and `session.execution.succeeded`.
pub(crate) fn on_server_event(app: &App, srv: &str, ty: &str, data: &serde_json::Value) {
    match ty {
        "rpc.opencode.goal.changed" => {
            let payload = event_payload(data);
            let sid = payload.get("sessionID").and_then(serde_json::Value::as_str);
            let plugins = rune::Tracked::untracked(&app.plugins);
            let mut empty = plugins.dormant.active.goal_empty.borrow_mut();
            match sid {
                Some(s) => empty.invalidate_session(srv, s),
                None => empty.invalidate_server(srv),
            }
            drop(empty);
            if !plugins.dormant.asleep.contains_key("goal") {
                return;
            }
            let window_srv = services::session::server_id(&crate::servers::runtime::desired(app));
            let on_routed = srv == window_srv && sid.is_none_or(|s| app.active_session_id() == Some(s));
            let has_goal = !matches!(payload.get("goal"), Some(serde_json::Value::Null));
            if on_routed && has_goal {
                super::dormant::want_now(app, "goal");
            }
        }
        "session.execution.succeeded" => {
            let plugins = rune::Tracked::untracked(&app.plugins);
            if !plugins.dormant.asleep.contains_key("usage") {
                return;
            }
            let has_console_budget = plugins
                .model_badges
                .get("usage")
                .is_some_and(|(_, m)| m.values().any(|(_, _, left)| left.is_some()));
            if !has_console_budget {
                return;
            }
            let window_srv = services::session::server_id(&crate::servers::runtime::desired(app));
            if srv != window_srv {
                return;
            }
            let payload = event_payload(data);
            let sid = payload.get("sessionID").and_then(serde_json::Value::as_str);
            if sid.is_some() && sid == app.active_session_id() {
                super::dormant::want_now(app, "usage");
            }
        }
        _ => {}
    }
}