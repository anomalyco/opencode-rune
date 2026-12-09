//! Steady-state idle pruning for offscreen, text-only `browser-rpc-attach` sessions.
//!
//! `comes_back::prune_offscreen` only runs on SSE disconnect/reconnect. During long active
//! sessions with multiple open tabs, idle text-only background tabs would otherwise retain one
//! `browser-rpc-attach` OS thread and held socket each indefinitely. This module runs a bounded
//! 60 s sweep via `browser_rpc::poll` and prunes text-only offscreen attachments once they have
//! remained unfocused and idle for at least 5 minutes, while strictly preserving:
//! - every session visible in this window or any sibling window (and its root),
//! - every running, busy, starting, or unsynced session (or one with a pending prompt start gate),
//! - every session owning a live or hibernated in-app browser tab (`has_live_browser_tab`),
//! - every session pinned by wire tabs, captures, previews, outbound results, or active RPC work
//!   (`has_attachment_pin`), and
//! - the active remote tunnel owner while that remote server has live remote browser tabs.
//!
//! Pruned tabs re-attach seamlessly on focus (`reconcile_sessions`) or background agent wake
//! (`comes_back::unopened`).

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use opencode_kit::servers::ServerKey;
use rune::Tracked;
use rune::time::Instant;

use super::comes_back::{
    dispose_keys, has_attachment_pin, has_live_browser_tab, subagent_busy_or_unsynced,
};
use super::reconcile::session_root_on;
use super::session::SessionAttachment;
use super::{BROWSER_RPC, BrowserRpcState};
use crate::App;

type Key = (ServerKey, String);

/// Interval between periodic steady-state idle sweeps.
const IDLE_SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// Continuous unfocused/idle duration before a text-only offscreen attachment is pruned.
const IDLE_PRUNE_AFTER: Duration = Duration::from_secs(5 * 60);

/// Explicit per-attachment idle residency state machine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum IdleResidency {
    /// Visible in a window, busy/running, or pinned by browser tabs/captures/work.
    #[default]
    Active,
    /// Offscreen, idle, and text-only since `since`.
    OffscreenIdle { since: Instant },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IdleEvent {
    KeepActive,
    ObserveOffscreenIdle { now: Instant, last_activity: Instant },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IdleEffect {
    Keep { due: Option<Instant> },
    Prune,
}

fn step_idle(state: &mut IdleResidency, event: IdleEvent) -> IdleEffect {
    match (*state, event) {
        (_, IdleEvent::KeepActive) => {
            *state = IdleResidency::Active;
            IdleEffect::Keep { due: None }
        }
        (IdleResidency::Active, IdleEvent::ObserveOffscreenIdle { now, last_activity }) => {
            let since = now.max(last_activity);
            *state = IdleResidency::OffscreenIdle { since };
            IdleEffect::Keep { due: Some(since + IDLE_PRUNE_AFTER) }
        }
        (IdleResidency::OffscreenIdle { since }, IdleEvent::ObserveOffscreenIdle { now, last_activity }) => {
            let effective_since = since.max(last_activity);
            if now.saturating_duration_since(effective_since) >= IDLE_PRUNE_AFTER {
                IdleEffect::Prune
            } else {
                *state = IdleResidency::OffscreenIdle { since: effective_since };
                IdleEffect::Keep { due: Some(effective_since + IDLE_PRUNE_AFTER) }
            }
        }
    }
}

/// Explicit cadence state machine for periodic idle-attachment sweeps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum IdleSweepState {
    #[default]
    Idle,
    /// Next periodic sweep at `next_at`; `wake_at` is `Some(due)` only while at least one
    /// offscreen text-only attachment is waiting to cross `IDLE_PRUNE_AFTER`.
    Armed { next_at: Instant, wake_at: Option<Instant> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SweepEvent {
    Poll { now: Instant, has_sessions: bool },
    Observed { now: Instant, has_sessions: bool, wake_at: Option<Instant> },
    Reset,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SweepEffect {
    None,
    Sweep,
}

fn step_sweep(state: &mut IdleSweepState, event: SweepEvent) -> SweepEffect {
    match (*state, event) {
        (_, SweepEvent::Reset)
        | (_, SweepEvent::Poll { has_sessions: false, .. })
        | (_, SweepEvent::Observed { has_sessions: false, .. }) => {
            *state = IdleSweepState::Idle;
            SweepEffect::None
        }
        (IdleSweepState::Idle, SweepEvent::Poll { now, has_sessions: true }) => {
            *state = IdleSweepState::Armed { next_at: now + IDLE_SWEEP_INTERVAL, wake_at: None };
            SweepEffect::None
        }
        (IdleSweepState::Armed { next_at, wake_at }, SweepEvent::Poll { now, has_sessions: true })
            if now >= next_at || wake_at.is_some_and(|w| now >= w) =>
        {
            *state = IdleSweepState::Armed { next_at: now + IDLE_SWEEP_INTERVAL, wake_at: None };
            SweepEffect::Sweep
        }
        (IdleSweepState::Armed { .. }, SweepEvent::Poll { has_sessions: true, .. }) => {
            SweepEffect::None
        }
        (prev, SweepEvent::Observed { now, has_sessions: true, wake_at }) => {
            let next_at = match prev {
                IdleSweepState::Armed { next_at, .. } if next_at > now => next_at,
                _ => now + IDLE_SWEEP_INTERVAL,
            };
            *state = IdleSweepState::Armed { next_at, wake_at };
            SweepEffect::None
        }
    }
}

/// Resets the sweep cadence when all attachments are disposed.
pub(super) fn reset(st: &BrowserRpcState) {
    let mut sweep = st.idle_sweep.get();
    let _ = step_sweep(&mut sweep, SweepEvent::Reset);
    st.idle_sweep.set(sweep);
}

/// Earliest one-shot prune wake for an already-`OffscreenIdle` attachment, or `None` when no
/// eligible offscreen text-only attachment is pending.
pub(super) fn next_wake(st: &BrowserRpcState) -> Option<Instant> {
    match st.idle_sweep.get() {
        IdleSweepState::Idle => None,
        IdleSweepState::Armed { wake_at, .. } => wake_at,
    }
}

fn collect_visible_by_server(app: &App, st: &BrowserRpcState) -> HashMap<ServerKey, HashSet<String>> {
    let mut visible: HashMap<ServerKey, HashSet<String>> = HashMap::new();
    for (srv, _) in st.sessions.keys() {
        visible.entry(srv.clone()).or_insert_with(|| {
            let mut set = HashSet::new();
            for sid in crate::windows::other_windows_shown(&app.window.id, srv) {
                let root = session_root_on(app, srv, &sid);
                set.insert(sid);
                set.insert(root);
            }
            set
        });
    }
    if let crate::Route::Session { server, id } = Tracked::untracked(&app.route)
        && let Some(set) = visible.get_mut(server)
    {
        set.insert(id.clone());
        set.insert(session_root_on(app, server, id));
    }
    visible
}

fn collect_remote_servers_with_tabs(app: &App) -> HashSet<String> {
    let browser = Tracked::untracked(&app.workspace_panes.browser);
    let mut set = HashSet::new();
    for t in browser.host.tabs() {
        if let browser_pane::ContextKind::RemoteServer { server_id, .. } = &t.context {
            set.insert(server_id.clone());
        }
    }
    set
}

#[allow(clippy::too_many_arguments)]
fn is_idle_prune_eligible(
    app: &App,
    st: &BrowserRpcState,
    key: &Key,
    att: &SessionAttachment,
    active_srv: &ServerKey,
    active_synced: bool,
    visible_by_server: &HashMap<ServerKey, HashSet<String>>,
    remote_servers_with_tabs: &HashSet<String>,
) -> bool {
    let (srv, sid) = (&key.0, key.1.as_str());
    let root = session_root_on(app, srv, sid);
    if visible_by_server
        .get(srv)
        .is_some_and(|vis| vis.contains(sid) || vis.contains(&root))
    {
        return false;
    }
    if subagent_busy_or_unsynced(app, st, key, active_srv, active_synced) {
        return false;
    }
    if srv == active_srv && (app.session_busy(sid) || app.subtree_busy(sid)) {
        return false;
    }
    if st.start_waiters.iter().any(|w| w.matches(srv, sid)) {
        return false;
    }
    if has_live_browser_tab(app, sid) {
        return false;
    }
    if has_attachment_pin(att) {
        return false;
    }
    if remote_servers_with_tabs.contains(srv.as_str())
        && st.tunnels.owns_connection(srv, att.attach.connection_id())
    {
        return false;
    }
    true
}

/// Observes current offscreen/idle state on structural reconcile changes (tab switch, agent
/// finish, browser tab close) without disposing or mutating `Tracked` state, so leaving a tab
/// starts its 5-minute clock immediately.
pub(super) fn sync_on_reconcile(app: &App, now: Instant) {
    let st = app.kernel.slots.untracked(&BROWSER_RPC);
    if st.sessions.is_empty() {
        reset(st);
        return;
    }
    let active_srv = crate::servers::runtime::active(app);
    let active_synced = Tracked::untracked(&app.stops).active_sync.synced();
    let visible_by_server = collect_visible_by_server(app, st);
    let remote_servers_with_tabs = collect_remote_servers_with_tabs(app);
    let mut earliest_wake: Option<Instant> = None;

    for (key, att) in &st.sessions {
        let mut res = att.idle.get();
        let eligible = is_idle_prune_eligible(
            app,
            st,
            key,
            att,
            active_srv,
            active_synced,
            &visible_by_server,
            &remote_servers_with_tabs,
        );
        let ev = if eligible {
            IdleEvent::ObserveOffscreenIdle { now, last_activity: att.last_activity }
        } else {
            IdleEvent::KeepActive
        };
        let due = match step_idle(&mut res, ev) {
            IdleEffect::Keep { due } => due,
            IdleEffect::Prune => Some(now),
        };
        att.idle.set(res);
        if let Some(d) = due {
            earliest_wake = Some(earliest_wake.map_or(d, |cur| cur.min(d)));
        }
    }

    let mut sweep = st.idle_sweep.get();
    let _ = step_sweep(
        &mut sweep,
        SweepEvent::Observed { now, has_sessions: true, wake_at: earliest_wake },
    );
    st.idle_sweep.set(sweep);
}

/// Runs the O(1) cadence check on every `browser_rpc::poll` and, once due, sweeps and prunes
/// text-only offscreen attachments that have remained idle for at least [`IDLE_PRUNE_AFTER`].
pub(super) fn poll(app: &mut App, now: Instant) -> bool {
    if !app.live() || app.browser_unsupported() {
        return false;
    }
    {
        let st = app.kernel.slots.untracked(&BROWSER_RPC);
        let mut sweep = st.idle_sweep.get();
        let eff = step_sweep(&mut sweep, SweepEvent::Poll { now, has_sessions: !st.sessions.is_empty() });
        st.idle_sweep.set(sweep);
        if eff == SweepEffect::None {
            return false;
        }
    }

    let (drop_keys, earliest_wake) = {
        let st = app.kernel.slots.untracked(&BROWSER_RPC);
        let active_srv = crate::servers::runtime::active(app);
        let active_synced = Tracked::untracked(&app.stops).active_sync.synced();
        let visible_by_server = collect_visible_by_server(app, st);
        let remote_servers_with_tabs = collect_remote_servers_with_tabs(app);
        let mut drop_keys = Vec::new();
        let mut earliest_wake: Option<Instant> = None;

        for (key, att) in &st.sessions {
            let mut res = att.idle.get();
            let eligible = is_idle_prune_eligible(
                app,
                st,
                key,
                att,
                active_srv,
                active_synced,
                &visible_by_server,
                &remote_servers_with_tabs,
            );
            let ev = if eligible {
                IdleEvent::ObserveOffscreenIdle { now, last_activity: att.last_activity }
            } else {
                IdleEvent::KeepActive
            };
            match step_idle(&mut res, ev) {
                IdleEffect::Prune => drop_keys.push(key.clone()),
                IdleEffect::Keep { due } => {
                    if let Some(d) = due {
                        earliest_wake = Some(earliest_wake.map_or(d, |cur| cur.min(d)));
                    }
                }
            }
            att.idle.set(res);
        }
        (drop_keys, earliest_wake)
    };

    let pruned = !drop_keys.is_empty();
    if pruned {
        dispose_keys(app, drop_keys);
    }

    let st = app.kernel.slots.untracked(&BROWSER_RPC);
    let mut sweep = st.idle_sweep.get();
    let _ = step_sweep(
        &mut sweep,
        SweepEvent::Observed { now, has_sessions: !st.sessions.is_empty(), wake_at: earliest_wake },
    );
    st.idle_sweep.set(sweep);
    pruned
}