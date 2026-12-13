//! Sub-agent browser tab lifecycle: closes pages a sub-agent opened once its run and subtree
//! finish, preserving every page the person opened, used, is viewing, or still needs.
//!
//! Main (root) sessions are deliberately untouched because a single `tabs.open` call cannot
//! distinguish a page the person asked to keep from an ephemeral lookup.

use std::collections::BTreeSet;

use browser_pane::prompts::PermissionScope;
use browser_pane::{
    BrowserHost, BrowserTab, ContextKind, DownloadState, PermissionKind, SiteSetting, TabDriver,
    destination_origin,
};
use opencode_kit::servers::ServerKey;
use rune::{Tracked, Tx};
use rustc_hash::FxHashMap;

use super::session::SessionAttachment;
use super::{BROWSER_RPC, comes_back};
use crate::App;
use crate::panels::tabs::{close_session_tab, session_tab_pane};
use crate::panels::{SIDE, SessionPane, panel_key};
use crate::surfaces::browser::{PLUGIN, residency};

/// Per-window tracker of agent-opened browser tabs (`host_id -> baseline user_takeovers`) and
/// finished sub-agents temporarily deferred while an RPC command or profiler finishes on a tab.
#[derive(Default)]
pub(super) struct AgentTabTracker {
    opened: FxHashMap<u64, u64>,
    deferred_on_work: BTreeSet<(ServerKey, String)>,
}

impl AgentTabTracker {
    pub(super) fn note_opened(&mut self, host_id: u64, takeovers: u64) {
        self.opened.insert(host_id, takeovers);
    }

    pub(super) fn note_agent_nav_delta(&mut self, host_id: u64, delta: u64) {
        if let Some(base) = self.opened.get_mut(&host_id) {
            *base = base.wrapping_add(delta);
        }
    }

    #[inline]
    pub(super) fn is_tracked(&self, host_id: u64) -> bool {
        self.opened.contains_key(&host_id)
    }

    pub(super) fn untrack(&mut self, host_id: u64) -> bool {
        let removed = self.opened.remove(&host_id).is_some();
        if self.opened.is_empty() && self.opened.capacity() > 16 {
            self.opened.shrink_to_fit();
        }
        removed
    }

    #[inline]
    pub(super) fn has_deferred(&self) -> bool {
        !self.deferred_on_work.is_empty()
    }

    #[inline]
    pub(super) fn is_deferred(&self, key: &(ServerKey, String)) -> bool {
        self.deferred_on_work.contains(key)
    }

    pub(super) fn unmark_deferred(&mut self, key: &(ServerKey, String)) -> bool {
        self.deferred_on_work.remove(key)
    }

    pub(super) fn clear(&mut self) {
        self.opened.clear();
        self.opened.shrink_to_fit();
        self.deferred_on_work.clear();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TabDisposition {
    Close,
    DeferWork,
    Keep,
}

/// Records `host_id` as an agent-opened web page so it can be closed when a sub-agent finishes.
/// Previews and private pages are never enrolled.
pub fn note_agent_opened_tab(app: &mut App, host_id: u64) {
    let takeovers = {
        let browser = Tracked::untracked(&app.workspace_panes.browser);
        let Some(t) = browser.host.tab(host_id) else {
            return;
        };
        if t.preview.is_some()
            || t.preview_spec.is_some()
            || matches!(
                t.context,
                ContextKind::Preview { .. } | ContextKind::Artifact { .. } | ContextKind::Private
            )
        {
            return;
        }
        t.prompts.user_takeovers
    };
    app.kernel
        .slots
        .get_mut(&BROWSER_RPC)
        .agent_tabs
        .note_opened(host_id, takeovers);
}

#[inline]
pub(super) fn tab_user_takeovers(app: &App, host_id: u64) -> u64 {
    Tracked::untracked(&app.workspace_panes.browser)
        .host
        .tab(host_id)
        .map_or(0, |t| t.prompts.user_takeovers)
}

/// Advances the recorded `user_takeovers` baseline after an agent-initiated `back`, `forward`, or
/// `reload` (which share `BrowserHost::send_user_nav`), so the agent's own navigation is never
/// misclassified as a person taking over the tab.
pub(super) fn note_agent_nav(app: &mut App, host_id: u64, before: u64) {
    let delta = tab_user_takeovers(app, host_id).wrapping_sub(before);
    if delta == 0
        || !app
            .kernel
            .slots
            .untracked(&BROWSER_RPC)
            .agent_tabs
            .is_tracked(host_id)
    {
        return;
    }
    app.kernel
        .slots
        .get_mut(&BROWSER_RPC)
        .agent_tabs
        .note_agent_nav_delta(host_id, delta);
}

/// Marks `host_id` as claimed by the person (selected from the side strip or focused directly),
/// removing it from automatic sub-agent cleanup.
pub fn on_user_selected_tab(app: &mut App, host_id: u64) {
    if !app
        .kernel
        .slots
        .untracked(&BROWSER_RPC)
        .agent_tabs
        .is_tracked(host_id)
    {
        return;
    }
    app.kernel
        .slots
        .get_mut(&BROWSER_RPC)
        .agent_tabs
        .untrack(host_id);
}

/// Clears any work-deferred cleanup marker when a sub-agent begins a new execution.
pub fn on_execution_started(app: &mut App, server_key: &ServerKey, sid: &str) {
    if !app
        .kernel
        .slots
        .untracked(&BROWSER_RPC)
        .agent_tabs
        .has_deferred()
    {
        return;
    }
    let key = (server_key.clone(), sid.to_owned());
    if app
        .kernel
        .slots
        .untracked(&BROWSER_RPC)
        .agent_tabs
        .is_deferred(&key)
    {
        app.kernel
            .slots
            .get_mut(&BROWSER_RPC)
            .agent_tabs
            .unmark_deferred(&key);
    }
}

/// Triggered on `session.execution.{succeeded,failed,interrupted}` (non-shutdown). Closes eligible
/// agent-opened pages for `sid` and any finished sub-agent ancestors whose entire subtree is now
/// idle. Main (root) sessions are never touched.
pub fn on_execution_ended(
    app: &mut App,
    server_key: &ServerKey,
    sid: &str,
    tx: Option<&mut Tx>,
) -> bool {
    let chain = collect_subagent_chain_here(app, sid);
    if chain.is_empty() {
        return false;
    }
    reap_subagent_chain(app, server_key, &chain, tx)
}

/// Triggered on `session.deleted` when a deleted child had a surviving sub-agent parent: if that
/// parent (or a higher sub-agent ancestor) already finished and was waiting on the deleted child,
/// closes its eligible agent-opened pages now that its subtree is idle.
pub fn on_descendant_removed(
    app: &mut App,
    server_key: &ServerKey,
    surviving_parent: &str,
    tx: Option<&mut Tx>,
) -> bool {
    let chain = collect_subagent_chain_here(app, surviving_parent);
    if chain.is_empty() {
        return false;
    }
    reap_subagent_chain(app, server_key, &chain, tx)
}

/// Event-driven drain called from `browser_rpc::poll` only while `deferred_on_work` is non-empty
/// (a finished sub-agent had an in-flight RPC command or active profiler at `execution.ended`).
pub(super) fn drain_deferred(app: &mut App, tx: &mut Tx) -> bool {
    let pending: Vec<(ServerKey, String)> = app
        .kernel
        .slots
        .untracked(&BROWSER_RPC)
        .agent_tabs
        .deferred_on_work
        .iter()
        .cloned()
        .collect();
    if pending.is_empty() {
        return false;
    }
    let active_srv = crate::servers::runtime::active(app).clone();
    let mut changed = false;
    for (srv, sid) in pending {
        let ready = if srv == active_srv {
            is_subagent_here(app, &sid) && !subtree_active_here(app, &sid)
        } else {
            is_subagent_parked(app, &srv, &sid) && !subtree_active_parked(app, &srv, &sid)
        };
        if !ready {
            app.kernel
                .slots
                .get_mut(&BROWSER_RPC)
                .agent_tabs
                .unmark_deferred(&(srv, sid));
            continue;
        }
        changed |= reap_session_tabs(app, &srv, &sid, Some(&mut *tx));
    }
    changed
}

fn is_subagent_here(app: &App, sid: &str) -> bool {
    let parent = match app.session_untracked(sid) {
        Some(info) => info.parent.as_deref(),
        None => crate::session_state::known_parent_here(app, sid),
    };
    parent.is_some_and(|p| !p.is_empty() && p != sid)
}

fn collect_subagent_chain_here(app: &App, start_sid: &str) -> Vec<String> {
    let mut chain = Vec::new();
    for cur in app.ancestors(start_sid) {
        if !is_subagent_here(app, cur) {
            break;
        }
        chain.push(cur.to_owned());
    }
    chain
}

fn subtree_active_here(app: &App, sid: &str) -> bool {
    if Tracked::untracked(&app.queue.starts).has(sid) {
        return true;
    }
    let in_subtree = |x: &str| x == sid || app.descends(x, sid);
    Tracked::untracked(&app.running).iter().any(|x| in_subtree(x))
        || Tracked::untracked(&app.inboxes)
            .iter()
            .any(|(x, inbox)| comes_back::inbox_has_work(inbox) && in_subtree(x))
        || Tracked::untracked(&app.pending)
            .iter()
            .any(|p| in_subtree(p.session()))
        || Tracked::untracked(&app.requests)
            .iter()
            .any(|(x, _)| in_subtree(x))
}

fn is_subagent_parked(app: &App, server_key: &ServerKey, sid: &str) -> bool {
    let from_sessions = crate::servers::runtime::with_parked_session_data(app, server_key, |sessions, _| {
        sessions
            .iter()
            .find(|s| s.id == sid)
            .map(|s| s.parent.as_deref().is_some_and(|p| !p.is_empty() && p != sid))
    })
    .flatten();
    from_sessions.unwrap_or_else(|| {
        Tracked::untracked(&app.services.session_states)
            .parent(server_key.as_str(), sid)
            .is_some_and(|p| !p.is_empty() && p != sid)
    })
}

fn subtree_active_parked(app: &App, server_key: &ServerKey, sid: &str) -> bool {
    if Tracked::untracked(&app.queue.starts).has(sid) {
        return true;
    }
    let active_ids: Option<Vec<String>> = crate::servers::runtime::with_parked_browser_rpc_data(
        app,
        server_key,
        |synced, running, inboxes, pending, requests| {
            if !synced {
                return None;
            }
            let mut ids = Vec::new();
            for x in running {
                ids.push(x.clone());
            }
            for (x, inbox) in inboxes {
                if comes_back::inbox_has_work(inbox) {
                    ids.push(x.clone());
                }
            }
            for p in pending {
                ids.push(p.session().to_owned());
            }
            for (x, _) in requests {
                ids.push(x.clone());
            }
            Some(ids)
        },
    )
    .flatten();
    let Some(active_ids) = active_ids else {
        return true;
    };
    if active_ids.is_empty() {
        return false;
    }
    if active_ids.iter().any(|x| x == sid) {
        return true;
    }
    let states = Tracked::untracked(&app.services.session_states);
    crate::servers::runtime::with_parked_session_data(app, server_key, |sessions, _| {
        active_ids.iter().any(|start| {
            let mut cur = start.as_str();
            for _ in 0..32 {
                let parent = match sessions.iter().find(|s| s.id == cur) {
                    Some(info) => info.parent.as_deref(),
                    None => states.parent(server_key.as_str(), cur),
                };
                let Some(p) = parent.filter(|p| !p.is_empty() && *p != cur) else {
                    return false;
                };
                if p == sid {
                    return true;
                }
                cur = p;
            }
            false
        })
    })
    .unwrap_or(true)
}

fn reap_subagent_chain(
    app: &mut App,
    server_key: &ServerKey,
    chain: &[String],
    mut tx: Option<&mut Tx>,
) -> bool {
    let mut changed = false;
    for candidate in chain {
        if subtree_active_here(app, candidate) {
            continue;
        }
        changed |= reap_session_tabs(app, server_key, candidate, tx.as_deref_mut());
    }
    changed
}

fn reap_session_tabs(
    app: &mut App,
    server_key: &ServerKey,
    sid: &str,
    mut tx: Option<&mut Tx>,
) -> bool {
    let tab_ids: Vec<u64> = Tracked::untracked(&app.workspace_panes.browser)
        .session_tabs
        .get(sid)
        .cloned()
        .unwrap_or_default();
    let key = (server_key.clone(), sid.to_owned());
    if tab_ids.is_empty() {
        if app
            .kernel
            .slots
            .untracked(&BROWSER_RPC)
            .agent_tabs
            .is_deferred(&key)
        {
            app.kernel
                .slots
                .get_mut(&BROWSER_RPC)
                .agent_tabs
                .unmark_deferred(&key);
        }
        return false;
    }

    let mut closed = 0usize;
    let mut saw_active_work = false;
    for tab_id in tab_ids {
        match classify_tab(app, tab_id) {
            TabDisposition::Close => {
                close_silent_agent_tab(app, sid, tab_id, tx.as_deref_mut());
                closed += 1;
            }
            TabDisposition::DeferWork => {
                saw_active_work = true;
            }
            TabDisposition::Keep => {}
        }
    }

    let was_deferred = app
        .kernel
        .slots
        .untracked(&BROWSER_RPC)
        .agent_tabs
        .is_deferred(&key);
    if saw_active_work && !was_deferred {
        app.kernel
            .slots
            .get_mut(&BROWSER_RPC)
            .agent_tabs
            .deferred_on_work
            .insert(key.clone());
    } else if !saw_active_work && was_deferred {
        app.kernel
            .slots
            .get_mut(&BROWSER_RPC)
            .agent_tabs
            .unmark_deferred(&key);
    }

    if closed > 0 {
        eprintln!("agent pages closed: {closed} page(s) after the agent finished");
        let wake = {
            let st = app.kernel.slots.get_mut(&BROWSER_RPC);
            if st.sessions.contains_key(&key) {
                st.router.mark_sync_dirty(key);
            }
            st.reconcile_stamp.set(None);
            st.waker.clone()
        };
        if let Some(w) = wake {
            w();
        }
        true
    } else {
        false
    }
}

fn tab_has_media_grant(host: &BrowserHost, t: &BrowserTab) -> bool {
    let visit_allowed = t.prompts.visit_permissions.iter().any(|((_, kind), setting)| {
        *setting == SiteSetting::Allow && matches!(kind, PermissionKind::Camera | PermissionKind::Microphone)
    });
    if visit_allowed {
        return true;
    }
    let perms = host.site_permissions();
    let any_cam = perms.has_any_allowed(PermissionKind::Camera);
    let any_mic = perms.has_any_allowed(PermissionKind::Microphone);
    if !any_cam && !any_mic {
        return false;
    }
    let Some(origin) = destination_origin(&t.url) else {
        return false;
    };
    let scope = PermissionScope::from_context(&t.context);
    (any_cam && perms.get_scoped(&scope, &origin, PermissionKind::Camera) == Some(SiteSetting::Allow))
        || (any_mic && perms.get_scoped(&scope, &origin, PermissionKind::Microphone) == Some(SiteSetting::Allow))
}

fn tab_has_active_rpc_work(att: &SessionAttachment, tab_id: u64) -> bool {
    att.active_commands.iter().any(|c| c.target_host_tab() == tab_id)
        || att
            .trace_recording
            .as_ref()
            .is_some_and(|r| r.host_id == tab_id && r.auto_stopped.is_none())
        || att
            .cpu_started
            .get(&tab_id)
            .is_some_and(|r| r.auto_stopped.is_none())
        || att.heap_chunks.contains_key(&tab_id)
}

fn classify_tab(app: &App, tab_id: u64) -> TabDisposition {
    let st = app.kernel.slots.untracked(&BROWSER_RPC);
    let Some(&opened_takeovers) = st.agent_tabs.opened.get(&tab_id) else {
        return TabDisposition::Keep;
    };
    let browser = Tracked::untracked(&app.workspace_panes.browser);
    let host = &browser.host;
    let Some(t) = host.tab(tab_id) else {
        return TabDisposition::Keep;
    };

    // Keep any page the person took over, used, or is currently viewing.
    if t.prompts.driver != Some(TabDriver::Agent)
        || t.prompts.user_takeovers != opened_takeovers
        || host.visible_tabs().contains(&tab_id)
        || browser.visibility.occluded_pane_tabs.contains(&tab_id)
        || residency::is_selected_in_open_pane(app, browser, tab_id)
        || app.side_tab_visible(&panel_key(PLUGIN, &tab_id.to_string()))
        || browser.overlay.active_for(tab_id)
        || t.inspecting
        || t.audible
    {
        return TabDisposition::Keep;
    }

    // Keep previews, embeds, and private pages.
    if t.preview.is_some()
        || t.preview_spec.is_some()
        || matches!(
            t.context,
            ContextKind::Preview { .. } | ContextKind::Artifact { .. } | ContextKind::Private
        )
        || crate::plugin_host::native::embeds::is_embed_tab(app, tab_id)
    {
        return TabDisposition::Keep;
    }

    // Keep pages waiting on the person (dialog, sign-in, permission, download, save dialog, review, popup).
    if t.prompts.waiting_on_user()
        || t.prompts.agent_auth_required.is_some()
        || t.files.iter().any(|f| f.state == DownloadState::Pending)
        || browser.save_dialog_open
        || host.has_download_save_requests()
        || browser.active_app_reviews.borrow().contains_key(&tab_id)
        || host.has_extension_popup_for(tab_id)
    {
        return TabDisposition::Keep;
    }

    // Keep sites holding notification, camera, or microphone permissions.
    if host.tab_has_notification_grant(tab_id) || tab_has_media_grant(host, t) {
        return TabDisposition::Keep;
    }

    // Keep the last live page of a remote server so its remote session context/cookies survive.
    if let ContextKind::RemoteServer { server_id, .. } = &t.context
        && t.has_engine_tab()
        && !t.residency().is_hibernated()
    {
        let has_other_live = host.tabs().iter().any(|other| {
            other.id != tab_id
                && other.has_engine_tab()
                && !other.residency().is_hibernated()
                && matches!(&other.context, ContextKind::RemoteServer { server_id: oid, .. } if oid == server_id)
        });
        if !has_other_live {
            return TabDisposition::Keep;
        }
    }

    // Defer if an agent command, profiler, or DevTools call is still working on this tab.
    if st.active_trace_host == Some(tab_id)
        || browser.devtools.values().any(|p| p.tab_id == tab_id)
        || st.sessions.values().any(|att| tab_has_active_rpc_work(att, tab_id))
    {
        return TabDisposition::DeferWork;
    }

    TabDisposition::Close
}

struct StripClose<'a> {
    shared: bool,
    active_panel: Option<&'a str>,
    key: &'a str,
}

fn remove_tab_from_strip(
    strip_sid: &str,
    st: &mut crate::panels::SessionSideState,
    adding: &[crate::panels::NewTabEntry],
    shared_open: &mut Option<bool>,
    ctx: &StripClose<'_>,
) -> bool {
    if !st.tab_state.tabs.all.iter().any(|k| k == ctx.key) {
        return false;
    }
    let was_pane = session_tab_pane(&st.tab_state.tabs, ctx.key);
    st.tab_state = close_session_tab(&st.tab_state, ctx.key);
    if was_pane == SessionPane::Bottom
        && st
            .tab_state
            .tabs
            .all
            .iter()
            .all(|k| session_tab_pane(&st.tab_state.tabs, k) != SessionPane::Bottom)
    {
        st.bottom_open = false;
    }
    if st.tab_state.tabs.all.is_empty() {
        let side_new = adding
            .iter()
            .any(|n| n.session_id == strip_sid && n.pane != SessionPane::Bottom);
        if !side_new {
            if ctx.shared && ctx.active_panel == Some(strip_sid) {
                *shared_open = Some(false);
            } else {
                st.visibility.step(false);
            }
        }
    }
    true
}

/// Closes `tab_id` from its strip and browser host without recording a Recently Closed (`⇧⌘T`)
/// entry and without moving keyboard focus.
fn close_silent_agent_tab(app: &mut App, sid: &str, tab_id: u64, tx: Option<&mut Tx>) {
    let composer_focused = app.composer.focused;
    let (side_focus, active_pane_focus) = {
        let side = app.kernel.slots.untracked(&SIDE);
        (side.focus.mode(), side.active_pane_focus)
    };
    let shared = app.settings.shared_side_panel;
    let active_panel = app.panel_session_id().map(str::to_owned);
    let root = app.panel_root(sid).to_owned();
    let key = panel_key(PLUGIN, &tab_id.to_string());
    let ctx = StripClose { shared, active_panel: active_panel.as_deref(), key: &key };

    let mut cleared_strips = Vec::new();
    {
        let side = app.kernel.slots.get_mut(&SIDE);
        let mut pruned = false;
        if let Some(st) = side.sessions.get_mut(&root)
            && remove_tab_from_strip(&root, st, &side.adding, &mut side.shared_open, &ctx)
        {
            cleared_strips.push(root.clone());
            pruned = true;
        }
        if !pruned {
            for (strip_sid, st) in &mut side.sessions {
                if remove_tab_from_strip(strip_sid, st, &side.adding, &mut side.shared_open, &ctx) {
                    cleared_strips.push(strip_sid.clone());
                }
            }
        }
    }
    for strip in &cleared_strips {
        crate::panels::width::clear_panel_compact(app, strip, &key);
    }

    app.forget_browser_tab(tab_id);
    if app
        .workspace_panes
        .browser
        .session_tabs
        .get(sid)
        .is_some_and(Vec::is_empty)
    {
        app.workspace_panes.browser.session_tabs.remove(sid);
    }

    app.composer.focused = composer_focused;
    let panels_closed = !app.side_open() && !app.bottom_open();
    let side = app.kernel.slots.get_mut(&SIDE);
    if panels_closed && side_focus.is_focused() {
        side.focus.blur();
    } else {
        side.focus.restore(side_focus);
        side.active_pane_focus = active_pane_focus;
    }

    if app.panel_shows(sid) {
        app.sync_visible_browser_tabs();
        if let Some(tx) = tx {
            tx.request_cold_trim();
        }
    }
}