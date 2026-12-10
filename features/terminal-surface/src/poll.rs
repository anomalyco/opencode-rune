//! Per-frame terminal polling: mount state machine syncing, worker event draining,
//! `?1004` focus reports, theme updates, visual bell timeout, phase-locked cursor blink,
//! explicit quiescence gating, and isolated `RetainedRegion` splice routing (`C5-Term`).

use std::cell::{Cell, RefCell};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use opencode_kit::client::Server;
use rune::time::Instant;
use rune::{RegionToken, Tx, WakeKey};
use rustc_hash::FxHasher;
use terminal::{SessionStatus, TerminalConfig, TerminalSession, VtEvent};

use crate::retained::{self, ImeSyncEvent, ImeSyncState};
use crate::{
    Bell, BellEffect, BellEvent, BlinkEffect, CursorBlink, FocusClaimEffect, FocusClaimEvent,
    PaintedTheme, StoryStage, TabBackend, TerminalSurfaceHost, TerminalTab, calls, grid,
    idle_detach, memory, mount, ops, persist, side_ops,
};

/// Allocates unique even [`WakeKey`]s in `0x0100_...` (disjoint from static ASCII keys and
/// `cold_pack`'s odd `| 1` keys) so multi-window and Storybook instances never collide.
static NEXT_WAKE_KEY: AtomicU64 = AtomicU64::new(0x0100_5445_524D_0000);

#[inline]
fn alloc_wake_key() -> WakeKey {
    WakeKey::new(NEXT_WAKE_KEY.fetch_add(2, Ordering::Relaxed))
}

/// Explicit keyed wake state machine for visual bell, cursor blink, and idle-detach deadlines.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum TerminalWakeState {
    #[default]
    Idle,
    Armed { key: WakeKey, due_clock: f64 },
}

#[derive(Clone, Copy, Debug)]
enum TerminalWakeEvent {
    Sync { now_clock: f64, want_due: Option<f64> },
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum TerminalWakeEffect {
    None,
    Arm { key: WakeKey, due_clock: f64 },
    Cancel(WakeKey),
}

impl TerminalWakeState {
    fn step(&mut self, TerminalWakeEvent::Sync { now_clock, want_due }: TerminalWakeEvent) -> TerminalWakeEffect {
        match (*self, want_due) {
            (Self::Idle, None) => TerminalWakeEffect::None,
            (Self::Armed { key, .. }, None) => { *self = Self::Idle; TerminalWakeEffect::Cancel(key) }
            (Self::Armed { due_clock: armed, .. }, Some(due_clock)) if now_clock < armed && (armed - due_clock).abs() <= 1e-3 => TerminalWakeEffect::None,
            (Self::Armed { key, .. }, Some(due_clock)) => { *self = Self::Armed { key, due_clock }; TerminalWakeEffect::Arm { key, due_clock } }
            (Self::Idle, Some(due_clock)) => { let key = alloc_wake_key(); *self = Self::Armed { key, due_clock }; TerminalWakeEffect::Arm { key, due_clock } }
        }
    }
}

/// Explicit quiescence state machine for per-frame `poll_terminal` passes.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum TerminalPollState {
    #[default]
    Active,
    Quiescent { stamp: u64, next_clock_due: Option<f64>, grid_trim_at: Option<Instant> },
}

#[derive(Clone, Copy, Debug)]
enum TerminalPollEvent {
    Probe { stamp: u64, host_now: f64, wants_reattach: bool },
    Settle { stamp: u64, next_clock_due: Option<f64>, grid_trim_at: Option<Instant> },
    Invalidate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TerminalPollEffect {
    Skip,
    RunFull,
}

impl TerminalPollState {
    fn step(&mut self, event: TerminalPollEvent) -> TerminalPollEffect {
        match event {
            TerminalPollEvent::Probe { stamp, host_now, wants_reattach }
                if matches!(
                    *self,
                    Self::Quiescent { stamp: saved, next_clock_due, grid_trim_at }
                        if !wants_reattach
                            && saved == stamp
                            && next_clock_due.is_none_or(|due| host_now < due)
                            && grid_trim_at.is_none_or(|at| Instant::now() < at)
                ) => TerminalPollEffect::Skip,
            TerminalPollEvent::Settle { stamp, next_clock_due, grid_trim_at } => {
                *self = Self::Quiescent { stamp, next_clock_due, grid_trim_at };
                TerminalPollEffect::RunFull
            }
            TerminalPollEvent::Probe { .. } | TerminalPollEvent::Invalidate => {
                *self = Self::Active;
                TerminalPollEffect::RunFull
            }
        }
    }
}

struct TerminalPollerEntry {
    dirty: Weak<AtomicBool>,
    wake: TerminalWakeState,
    poll: TerminalPollState,
}

thread_local! {
    static TERMINAL_POLLERS: RefCell<Vec<TerminalPollerEntry>> = const { RefCell::new(Vec::new()) };
}

fn with_poller<R>(dirty_flag: &Arc<AtomicBool>, create: bool, f: impl FnOnce(Option<&mut TerminalPollerEntry>) -> R) -> R {
    let ptr = Arc::as_ptr(dirty_flag);
    TERMINAL_POLLERS.with(|cell| {
        let mut entries = cell.borrow_mut();
        entries.retain(|e| e.dirty.strong_count() > 0);
        if entries.capacity() > 16 && entries.len() <= 4 {
            entries.shrink_to(8);
        }
        if let Some(entry) = entries.iter_mut().find(|e| std::ptr::eq(e.dirty.as_ptr(), ptr)) {
            f(Some(entry))
        } else if create {
            entries.push(TerminalPollerEntry { dirty: Arc::downgrade(dirty_flag), wake: TerminalWakeState::Idle, poll: TerminalPollState::Active });
            f(entries.last_mut())
        } else {
            f(None)
        }
    })
}

fn quiescent_timers_clear(dirty_flag: &Arc<AtomicBool>, host_now: f64) -> bool {
    let ptr = Arc::as_ptr(dirty_flag);
    TERMINAL_POLLERS.with_borrow(|entries| {
        entries.iter().find(|e| std::ptr::eq(e.dirty.as_ptr(), ptr)).is_some_and(|e| {
            matches!(
                e.poll,
                TerminalPollState::Quiescent { next_clock_due, grid_trim_at, .. }
                    if next_clock_due.is_none_or(|due| host_now < due) && grid_trim_at.is_none_or(|at| Instant::now() < at)
            )
        })
    })
}

fn step_poll_state(dirty_flag: &Arc<AtomicBool>, event: TerminalPollEvent) -> TerminalPollEffect {
    with_poller(dirty_flag, matches!(event, TerminalPollEvent::Settle { .. }), |e| {
        e.map_or(TerminalPollEffect::RunFull, |e| e.poll.step(event))
    })
}

fn sync_terminal_wake(dirty_flag: &Arc<AtomicBool>, host_now: f64, want_host_due: Option<f64>, tx: &mut Tx) {
    let now_clock = tx.clock();
    let want_due = want_host_due.filter(|d| d.is_finite()).map(|at| {
        let clock_at = if host_now.to_bits() == now_clock.to_bits() { at } else { now_clock + (at - host_now) };
        if clock_at > now_clock { clock_at } else { now_clock + 0.001 }
    });
    let effect = with_poller(dirty_flag, want_due.is_some(), |e| {
        e.map_or(TerminalWakeEffect::None, |e| e.wake.step(TerminalWakeEvent::Sync { now_clock, want_due }))
    });
    match effect {
        TerminalWakeEffect::None => {}
        TerminalWakeEffect::Arm { key, due_clock } => tx.wake_at_key(key, due_clock),
        TerminalWakeEffect::Cancel(key) => tx.cancel_wake(key),
    }
}

#[inline]
fn focus_tab_id(panel_key: &str) -> &str {
    panel_key.strip_prefix(side_ops::PLUGIN).and_then(|s| s.strip_prefix(':')).unwrap_or("")
}

/// Samples the focused side-pane `"terminal:{id}"` key without allocating `(ws_key, tab_id)`.
fn sample_side_focus(host: &dyn TerminalSurfaceHost) -> Option<String> {
    if host.is_window_blurred() || !host.is_side_focused() || host.is_composer_focused() {
        return None;
    }
    host.active_session_id()?;
    let key = host.focused_pane_shown_tab()?;
    key.strip_prefix(side_ops::PLUGIN)?.strip_prefix(':')?;
    Some(key)
}

#[inline]
fn focus_matches(host: &dyn TerminalSurfaceHost, focus: Option<&str>, wk: &str, tab_id: &str) -> bool {
    focus.is_some_and(|key| {
        focus_tab_id(key) == tab_id
            && host.active_session_id().is_some_and(|sid| wk.split_once('\0') == Some((ops::server_id_str(host), host.panel_root(sid))))
    })
}

fn active_workspace_key_untracked(host: &dyn TerminalSurfaceHost) -> Option<&str> {
    let pane = host.terminal_untracked();
    if host.is_story_stage() {
        return pane.workspaces.get_key_value(host.story_workspace_key()).map(|(k, _)| k.as_str());
    }
    let sid = host.active_session_id()?;
    let (srv, root) = (ops::server_id_str(host), host.panel_root(sid));
    pane.workspaces.keys().find(|k| k.split_once('\0') == Some((srv, root))).map(String::as_str)
}

#[inline]
fn min_opt_f64(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) { (Some(x), Some(y)) => Some(x.min(y)), (x, y) => x.or(y) }
}

/// Computes the lock-free, allocation-free quiescence stamp across host focus, routing, theme,
/// timers, workspace/tab structure, and active-workspace tab visibility.
fn compute_poll_stamp(host: &dyn TerminalSurfaceHost, side_focus: Option<&str>) -> (u64, bool) {
    let pane = host.terminal_untracked();
    let story = host.is_story_stage();
    let dark = pane.painted_dark.get().unwrap_or_else(|| host.terminal_dark_default());
    let has_cached_rows = grid::has_cached_rows();
    let mut h = FxHasher::default();
    let flags = u16::from(story)
        | (u16::from(host.live_server().is_some()) << 1)
        | (u16::from(host.is_window_blurred()) << 2)
        | (u16::from(host.is_composer_focused()) << 3)
        | (u16::from(host.is_side_focused()) << 4)
        | (u16::from(pane.a11y_active.get()) << 5)
        | (u16::from(dark) << 6)
        | (u16::from(has_cached_rows) << 7)
        | (u16::from(pane.workspaces.is_empty()) << 8)
        | (u16::from(matches!(pane.grid_trim, memory::GridTrim::Waiting { .. })) << 9);
    let sid = host.active_session_id();
    let painted = PaintedTheme { dark, theme: opencode_ui::themes::active(), generation: opencode_ui::themes::generation() };
    let story_key = match pane.story {
        StoryStage::Inactive => (0u8, 0usize),
        StoryStage::Focused { variant } => (1u8, variant),
        StoryStage::Blurred { variant } => (2u8, variant),
    };
    let blink_key = match pane.blink.get() {
        CursorBlink::Lit { epoch } => (1u8, epoch.to_bits()),
        CursorBlink::Dim { epoch } => (2u8, epoch.to_bits()),
    };
    let detach_key = match &pane.idle_detach {
        idle_detach::IdleDetach::Idle => (0u8, 0u64, 0u64),
        idle_detach::IdleDetach::Waiting { due_at } => (1u8, due_at.to_bits(), 0u64),
        idle_detach::IdleDetach::Flushing { next_check, deadline, .. } => (2u8, next_check.to_bits(), deadline.to_bits()),
    };
    let active_wk = active_workspace_key_untracked(host);
    let hydrate_key = if active_wk.is_none() {
        let stored = !story && sid.is_some_and(|id| host.session_has_terminal_tabs(id));
        (false, stored, stored && sid.is_some_and(|id| ops::waits_for_folder(host, id)))
    } else {
        (true, false, false)
    };
    (
        flags, ops::server_id_str(host), sid, sid.map(|id| host.panel_root(id)),
        story.then(|| host.story_workspace_key()), side_focus.map(focus_tab_id),
        pane.last_theme == Some(painted), painted.theme, painted.generation,
    )
        .hash(&mut h);
    (
        pane.connections, story_key, blink_key, detach_key, hydrate_key,
        pane.lru_order.len(), pane.lru_order.back().map(String::as_str), pane.workspaces.len(),
    )
        .hash(&mut h);

    let (mut wants_reattach, mut ws_xor, mut ws_sum) = (false, 0u64, 0u64);
    for (wk, ws) in &pane.workspaces {
        let mut wh = FxHasher::default();
        let active_id = ws_active_id(ws);
        let is_active_ws = active_wk == Some(wk.as_str());
        (wk.as_str(), ws.tabs.len(), active_id, ws.call != calls::Call::Idle, ws.activity.hidden_since().is_some(), is_active_ws).hash(&mut wh);
        for tab in &ws.tabs {
            (tab.id.as_str(), tab.session.is_attached(), tab.focused.get(), tab.mount).hash(&mut wh);
            let live = matches!(tab.mount, mount::Mount::Live { .. });
            if matches!(tab.mount, mount::Mount::Unmounted) {
                wants_reattach |= tab.session.wants_reattach();
            }
            if is_active_ws || !live {
                idle_detach::with_panel_key(&tab.id, |k| host.side_tab_visible(k)).hash(&mut wh);
                if has_cached_rows && ((is_active_ws && active_id == Some(tab.id.as_str())) || !live) {
                    grid::is_tab_narrow_shown(&tab.id).hash(&mut wh);
                }
            }
        }
        let d = wh.finish();
        ws_xor ^= d;
        ws_sum = ws_sum.wrapping_add(d);
    }
    (ws_xor, ws_sum).hash(&mut h);
    (h.finish(), wants_reattach)
}

fn is_tab_shown(host: &dyn TerminalSurfaceHost, tab_id: &str) -> bool {
    idle_detach::with_panel_key(tab_id, |k| host.side_tab_visible(k)) || grid::is_tab_narrow_shown(tab_id)
}

fn tab_needs_mount_sync(host: &dyn TerminalSurfaceHost, is_active_ws: bool, connection: u32, tab: &TerminalTab) -> bool {
    match tab.mount {
        mount::Mount::Live { .. } => matches!(tab.session.status(), SessionStatus::Failed(_)),
        mount::Mount::Failed { connection: was } => connection > was || !is_active_ws || !is_tab_shown(host, &tab.id),
        mount::Mount::Unmounted => tab.session.wants_reattach() || (is_active_ws && is_tab_shown(host, &tab.id)),
    }
}

/// Steps each session terminal's [`mount::Mount`]: a failed one leaves once it doesn't show,
/// and showing an unmounted terminal again, writing to it, or the server reconnecting attaches it
/// anew. Quiet (and free of allocations) even when cold background workspaces hold unmounted tabs.
fn sync_terminal_mounts(host: &mut dyn TerminalSurfaceHost) -> bool {
    if host.is_story_stage() || host.live_server().is_none() {
        return false;
    }
    let connection = host.terminal_untracked().connections;
    let active_wk = active_workspace_key_untracked(host);
    let needs_sync = host.terminal_untracked().workspaces.iter().any(|(wk, ws)| {
        let is_active = active_wk == Some(wk.as_str());
        ws.tabs.iter().any(|t| tab_needs_mount_sync(host, is_active, connection, t))
    });
    if !needs_sync {
        return false;
    }
    let Some((srv, observer)) = ops::live_terminals(host) else { return false };
    let routed = ops::active_terminal_workspace_key(host);
    let theme = host.terminal_theme(ops::terminal_dark(host));
    let (mut attach, mut changed) = (Vec::new(), false);
    let ids: Vec<(String, String)> = host
        .terminal_untracked()
        .workspaces
        .iter()
        .flat_map(|(wk, ws)| ws.tabs.iter().map(|t| (wk.clone(), t.id.clone())))
        .collect();
    for (wk, id) in ids {
        let visible = routed.as_deref() == Some(wk.as_str()) && is_tab_shown(host, &id);
        let Some(tab) = ops::terminal_tab_mut(host, &wk, &id) else { continue };
        let shown = visible || (matches!(tab.mount, mount::Mount::Unmounted) && tab.session.wants_reattach());
        let event = if matches!(tab.mount, mount::Mount::Live { .. }) && matches!(tab.session.status(), SessionStatus::Failed(_)) {
            mount::MountEvent::Failed { shown, connection }
        } else {
            mount::MountEvent::Sync { shown, connection }
        };
        let (before, mut queued_attach) = (tab.mount, false);
        for effect in tab.mount.step(event) {
            match effect {
                mount::MountEffect::Mount => { attach.push((wk.clone(), id.clone())); queued_attach = true; }
                mount::MountEffect::Detach if matches!(tab.backend, TabBackend::PersistentPty) => {
                    if tab.session.detach(theme.clone()) {
                        tab.fit.set(mount::Fit::Unmeasured);
                        grid::evict_tab_rows_if_hidden(&tab.id);
                    } else {
                        tab.session.clear_failure();
                    }
                }
                mount::MountEffect::Detach => {}
            }
        }
        if !queued_attach {
            changed |= tab.mount != before;
        }
    }
    for (wk, id) in attach {
        changed |= attach_terminal(host, srv.clone(), &wk, &id, observer, connection);
    }
    changed
}

/// A new attachment for terminal `id`, at the size its screen had. Returns `true` on success; on
/// spawn error transitions to `Mount::Failed` with the error text so the pane renders it without
/// spinning retries until the next server reconnect.
fn attach_terminal(host: &mut dyn TerminalSurfaceHost, srv: Server, wk: &str, id: &str, observer: bool, connection: u32) -> bool {
    let now = host.clock();
    let theme = host.terminal_theme(ops::terminal_dark(host));
    let waker = ops::terminal_waker(host);
    host.fetch_terminal_fonts_if_wasm();
    let Some(ws) = host.terminal_mut().workspaces.get_mut(wk) else { return false };
    let Some(tab) = ws.tabs.iter_mut().find(|t| t.id == id) else { return false };
    let (cols, rows) = tab.session.grid_size();
    let config = TerminalConfig { cols, rows, theme, ..TerminalConfig::default() };
    match TerminalSession::spawn_persistent_pty(srv, id.to_owned(), config, observer, waker) {
        Ok(session) => {
            tab.session.reattach(session);
            grid::evict_tab_rows(id);
            tab.retained.reset_for_reattach();
            tab.fit = Cell::new(mount::Fit::Unmeasured);
            tab.drag = mount::TextDrag::Idle;
            tab.edge_scroll = None;
            ws.activity.step(idle_detach::ActivityEvent::RefreshedHidden { now });
            true
        }
        Err(err) => {
            tab.mount = mount::Mount::Failed { connection };
            tab.session.set_failure(err);
            false
        }
    }
}

#[inline]
fn ws_active_id(ws: &crate::TerminalWorkspace) -> Option<&str> {
    ws.active.as_deref().or_else(|| ws.tabs.first().map(|t| t.id.as_str()))
}

/// Unified focus predicate matching `render_terminal_pane` across wide side/split/bottom panes,
/// narrow mobile view, and Storybook stages.
fn tab_is_focused(
    host: &dyn TerminalSurfaceHost,
    wk: &str,
    ws: &crate::TerminalWorkspace,
    tab: &TerminalTab,
    side_focus: Option<&str>,
    has_cached_rows: bool,
) -> bool {
    if host.is_story_stage() {
        return host.terminal_untracked().story.is_focused() && ws_active_id(ws) == Some(tab.id.as_str());
    }
    if host.is_window_blurred() {
        return false;
    }
    if has_cached_rows && grid::is_tab_narrow_shown(&tab.id) {
        return !host.is_composer_focused() && ws_active_id(ws) == Some(tab.id.as_str());
    }
    focus_matches(host, side_focus, wk, &tab.id)
}

#[derive(Clone, Copy)]
enum PendingImeWake {
    None,
    At(f64),
    Cancel,
}

enum TabCommit<'a> {
    Hidden { tab: &'a TerminalTab, snap_gen: u64 },
    Blink(RegionToken),
    Content {
        tab: &'a TerminalTab,
        snap_gen: u64,
        scrollbar: Option<terminal::ScrollbarSnapshot>,
        ime: (ImeSyncState, PendingImeWake),
        screen: RegionToken,
        scrollbar_token: Option<RegionToken>,
    },
}

/// Routes pure live PTY output and 2 Hz cursor blink updates atomically into each mounted tab's
/// `RetainedRegion` handles (`screen` + `scrollbar`) via `Tx::invalidate_region`.
///
/// Validates EVERY dirty tab before mutating any `Cell` or `Tx` wake, returning `true` only when
/// every visible dirty tab was spliced through its mounted `RetainedRegion` with zero outer
/// structural changes (so `poll_terminal` returns `false` and Rune skips root `App::view()`).
fn try_route_retained_updates(
    host: &dyn TerminalSurfaceHost,
    tx: &mut Tx,
    now: f64,
    blink_flipped: bool,
    side_focus: Option<&str>,
    has_cached_rows: bool,
) -> bool {
    let pane = host.terminal_untracked();
    if pane.a11y_active.get() {
        return false;
    }
    let story = host.is_story_stage();
    let mut commits: Vec<TabCommit<'_>> = Vec::new();
    for (wk, ws) in &pane.workspaces {
        let active_id = ws_active_id(ws);
        for tab in &ws.tabs {
            let cur_gen = tab.session.generation();
            let gen_changed = cur_gen != tab.retained.last_gen.get();
            let tab_focused = tab_is_focused(host, wk, ws, tab, side_focus, has_cached_rows);
            if !gen_changed && !(blink_flipped && tab_focused) {
                continue;
            }
            let mounted = tab.retained.both_mounted();
            let shown = mounted || is_tab_shown(host, &tab.id) || (story && active_id == Some(tab.id.as_str()));
            if !shown {
                commits.push(TabCommit::Hidden { tab, snap_gen: cur_gen });
                continue;
            }
            if !mounted {
                return false;
            }
            if gen_changed {
                let snap = tab.session.peek();
                let outer = retained::compute_outer_stamp(tab, &snap, tab.retained.rendered_ime_pos());
                if tab.retained.last_outer.get() != Some(outer) {
                    return false;
                }
                let mut next_ime = tab.retained.ime_sync.get();
                let ime_effects = if tab_focused && !snap.cursor.password_input {
                    next_ime.step(ImeSyncEvent::Observed { pos: retained::cursor_ime_cell(&snap), now })
                } else {
                    next_ime.step(ImeSyncEvent::Hidden)
                };
                let mut ime_wake = PendingImeWake::None;
                for effect in ime_effects {
                    match effect {
                        retained::ImeSyncEffect::SyncFullRebuild => return false,
                        retained::ImeSyncEffect::WakeAt(due) => ime_wake = PendingImeWake::At(due),
                        retained::ImeSyncEffect::CancelWake => ime_wake = PendingImeWake::Cancel,
                    }
                }
                let sb_changed = snap.scrollbar != tab.retained.last_scrollbar.get();
                commits.push(TabCommit::Content {
                    tab,
                    snap_gen: cur_gen,
                    scrollbar: sb_changed.then_some(snap.scrollbar),
                    ime: (next_ime, ime_wake),
                    screen: tab.retained.screen.token(),
                    scrollbar_token: sb_changed.then(|| tab.retained.scrollbar.token()),
                });
            } else {
                commits.push(TabCommit::Blink(tab.retained.screen.token()));
            }
        }
    }

    for commit in commits {
        match commit {
            TabCommit::Hidden { tab, snap_gen } => tab.retained.last_gen.set(snap_gen),
            TabCommit::Blink(screen) => tx.invalidate_region(screen),
            TabCommit::Content { tab, snap_gen, scrollbar, ime: (next_ime, wake), screen, scrollbar_token } => {
                tab.retained.ime_sync.set(next_ime);
                match wake {
                    PendingImeWake::None => {}
                    PendingImeWake::At(due) => tx.wake_at_key(retained::IME_SYNC_WAKE_KEY, due),
                    PendingImeWake::Cancel => tx.cancel_wake(retained::IME_SYNC_WAKE_KEY),
                }
                if let Some(sb) = scrollbar { tab.retained.last_scrollbar.set(sb); }
                tab.retained.last_gen.set(snap_gen);
                tx.invalidate_region(screen);
                if let Some(token) = scrollbar_token { tx.invalidate_region(token); }
            }
        }
    }
    true
}

/// Drains worker updates, visual bell flashes, exited/recovered PTYs, and phase-locked cursor blink edges.
///
/// Quiet idle frames short-circuit in [`TerminalPollState::Quiescent`] with zero workspace scans,
/// zero `session.peek()`/`status()` mutex locks, and zero `(ws_key, tab_id)` allocations. Pure PTY
/// output ticks and 2 Hz cursor blink edges touch zero `Tracked<TerminalPane>` mutations, route
/// through mounted `RetainedRegion` handles via `Tx::invalidate_region`, and return `false` so
/// Rune splices only the terminal islands without running root `App::view()`.
pub fn poll_terminal(host: &mut dyn TerminalSurfaceHost, tx: &mut Tx) -> bool {
    let mut claim_ran = false;
    if host.terminal_untracked().focus_claim.is_pending() {
        claim_ran = true;
        for effect in host.terminal_mut().focus_claim.step(FocusClaimEvent::Poll) {
            if matches!(effect, FocusClaimEffect::FocusScreen)
                && tx.focused() != Some(grid::SCREEN_KEY)
                && (host.is_story_stage() || (!host.is_composer_focused() && host.is_side_focused()))
            {
                tx.focus_when_shown(grid::SCREEN_KEY, tx.focus_visible());
            }
        }
    }
    if host.poll_story_variant() {
        step_poll_state(&host.terminal_untracked().dirty_flag, TerminalPollEvent::Invalidate);
        return true;
    }

    let now = host.clock();
    let mut sampled_focus: Option<Option<String>> = None;
    let pty_peek = host.terminal_untracked().dirty_flag.load(Ordering::Acquire);
    let bell_ringing = !matches!(host.terminal_untracked().bell, Bell::Quiet);
    if !claim_ran && !pty_peek && !bell_ringing && quiescent_timers_clear(&host.terminal_untracked().dirty_flag, now) {
        let focus = if !host.terminal_untracked().workspaces.is_empty() { sample_side_focus(host) } else { None };
        let (stamp, wants_reattach) = compute_poll_stamp(host, focus.as_deref());
        if step_poll_state(&host.terminal_untracked().dirty_flag, TerminalPollEvent::Probe { stamp, host_now: now, wants_reattach })
            == TerminalPollEffect::Skip
        {
            return false;
        }
        sampled_focus = Some(focus);
    }

    // A session whose strip holds terminal tabs loads its terminals, so the tabs can show.
    if active_workspace_key_untracked(host).is_none()
        && !host.is_story_stage()
        && let Some(id) = host.active_session_id()
        && host.session_has_terminal_tabs(id)
        && !ops::waits_for_folder(host, id)
        && let Some(wk) = ops::active_terminal_workspace_key(host)
        && (persist::ensure_terminal_workspace_hydrated(host, &wk) || host.terminal_untracked().workspaces.contains_key(&wk))
    {
        step_poll_state(&host.terminal_untracked().dirty_flag, TerminalPollEvent::Invalidate);
        return true;
    }

    if !host.terminal_untracked().workspaces.is_empty() {
        let dark = host.terminal_untracked().painted_dark.get().unwrap_or_else(|| host.terminal_dark_default());
        let painted = Some(PaintedTheme { dark, theme: opencode_ui::themes::active(), generation: opencode_ui::themes::generation() });
        if host.terminal_untracked().last_theme != painted {
            let theme = host.terminal_theme(dark);
            let pane = host.terminal_mut();
            pane.last_theme = painted;
            for tab in pane.workspaces.values_mut().flat_map(|ws| &mut ws.tabs) {
                tab.session.set_theme(theme.clone());
            }
        }
    }

    let pty_dirty = (pty_peek || host.terminal_untracked().dirty_flag.load(Ordering::Acquire))
        && host.terminal_untracked().dirty_flag.swap(false, Ordering::AcqRel);
    let mut needs_root_rebuild = false;

    if pty_dirty {
        let story = host.is_story_stage();
        let (mut bell, mut title_updates, mut to_remove) = (false, Vec::new(), Vec::new());
        // Drain worker events through an untracked shared reference so pure PTY output never
        // bumps `Tracked<TerminalPane>`.
        for (wk, ws) in &host.terminal_untracked().workspaces {
            for tab in &ws.tabs {
                for ev in tab.session.drain_events() {
                    match ev {
                        VtEvent::Bell => bell = true,
                        VtEvent::TitleChanged(t) if !tab.custom_title && !t.is_empty() && tab.title != t => {
                            title_updates.push((wk.clone(), tab.id.clone(), t));
                        }
                        _ => {}
                    }
                }
                if matches!(tab.session.status(), SessionStatus::Exited { .. }) && !story {
                    to_remove.push(tab.id.clone());
                }
            }
        }
        if !title_updates.is_empty() {
            let pane = host.terminal_mut();
            for (wk, tid, new_title) in title_updates {
                if let Some(tab) = pane.workspaces.get_mut(&wk).and_then(|ws| ws.tabs.iter_mut().find(|t| t.id == tid)) {
                    tab.title = new_title;
                }
            }
            persist::queue_terminal_title_save(host);
            needs_root_rebuild = true;
        }
        if !to_remove.is_empty() {
            for tid in to_remove { let _ = side_ops::remove_exited_pty(host, &tid); }
            needs_root_rebuild = true;
        }
        if bell {
            needs_root_rebuild = true;
            drop(host.terminal_mut().bell.step(BellEvent::Rang { now }));
        }
    }

    needs_root_rebuild |= sync_terminal_mounts(host);

    // Sample focused side-pane terminal once per poll pass without `(ws_key, tab_id)` allocation.
    let has_workspaces = !host.terminal_untracked().workspaces.is_empty();
    let terminal_focus = if has_workspaces { sampled_focus.unwrap_or_else(|| sample_side_focus(host)) } else { None };

    // Focus reports (`?1004`): the program hears its terminal gain and lose the keyboard, the
    // window's included (vim's FocusGained reloads a file the agent changed).
    let (mut focus_gained, mut focus_lost) = (false, false);
    if has_workspaces {
        for (wk, ws) in &host.terminal_untracked().workspaces {
            for tab in &ws.tabs {
                let has = focus_matches(host, terminal_focus.as_deref(), wk, &tab.id);
                if tab.focused.replace(has) != has {
                    focus_gained |= has;
                    focus_lost |= !has;
                    if tab.session.peek().focus_reporting {
                        tab.session.write_bytes(if has { b"\x1b[I".to_vec() } else { b"\x1b[O".to_vec() });
                    }
                    if !has {
                        let _ = retained::apply_ime_effects(tab.retained.step_ime(ImeSyncEvent::Hidden), tx);
                    }
                }
            }
        }
    }
    if focus_gained || (focus_lost && !matches!(host.terminal_untracked().blink_state(), CursorBlink::Lit { .. })) {
        host.terminal_untracked().reset_blink_untracked(now);
        needs_root_rebuild = true;
    }

    if host.terminal_untracked().bell.expired(now) {
        for effect in host.terminal_mut().bell.step(BellEvent::Tick { now }) {
            if matches!(effect, BellEffect::Expired) { needs_root_rebuild = true; }
        }
    }

    // Always step resting `terminal-ime` settle deadlines so expired `Pending` states never strand
    // behind a concurrent `needs_root_rebuild` event.
    let mut ime_due = None;
    for tab in host.terminal_untracked().workspaces.values().flat_map(|ws| &ws.tabs) {
        if matches!(tab.retained.ime_sync.get(), ImeSyncState::Pending { .. }) {
            if retained::apply_ime_effects(tab.retained.step_ime(ImeSyncEvent::Tick { now }), tx) {
                needs_root_rebuild = true;
            }
            if let ImeSyncState::Pending { settle_at, .. } = tab.retained.ime_sync.get() {
                ime_due = min_opt_f64(ime_due, Some(settle_at));
            }
        }
    }

    let side_focus = if host.is_story_stage() { None } else { terminal_focus.as_deref() };
    let has_cached_rows = grid::has_cached_rows();
    let (mut blink_flipped, mut blink_due) = (false, None);
    if has_workspaces {
        let blinks = host.terminal_untracked().workspaces.iter().any(|(wk, ws)| {
            ws.tabs.iter().any(|tab| {
                tab_is_focused(host, wk, ws, tab, side_focus, has_cached_rows)
                    && { let c = tab.session.peek().cursor; c.visible && c.in_viewport && c.blinking }
            })
        });
        if blinks {
            if host.terminal_untracked().blink_state().flips_at(now) {
                for effect in host.terminal_untracked().step_blink_untracked(now) {
                    if matches!(effect, BlinkEffect::Redraw) { blink_flipped = true; }
                }
            }
            let blink = host.terminal_untracked().blink_state();
            if !blink.is_resting(now) {
                let dt = (now - blink.epoch()).max(0.0);
                blink_due = Some(blink.epoch() + ((dt * 2.0).floor() + 1.0) * 0.5);
            }
        }
    }

    memory::poll_hidden_grid_trim(host, tx);
    needs_root_rebuild |= idle_detach::poll_idle_detach(host, tx);

    let bell_due = match host.terminal_untracked().bell {
        Bell::Quiet => None,
        Bell::Ringing { until } => {
            let story = host.is_story_stage();
            let any_visible = host.terminal_untracked().workspaces.values().any(|ws| {
                let active_id = ws_active_id(ws);
                ws.tabs.iter().any(|tab| tab.retained.both_mounted() || is_tab_shown(host, &tab.id) || (story && active_id == Some(tab.id.as_str())))
            });
            any_visible.then_some(until + 0.005)
        }
    };
    let idle_detach_due = match &host.terminal_untracked().idle_detach {
        idle_detach::IdleDetach::Idle => None,
        idle_detach::IdleDetach::Waiting { due_at } => Some(*due_at),
        idle_detach::IdleDetach::Flushing { next_check, deadline, .. } => Some((*next_check).min(*deadline)),
    };
    let want_due = min_opt_f64(min_opt_f64(bell_due, blink_due), idle_detach_due);
    sync_terminal_wake(&host.terminal_untracked().dirty_flag, now, want_due, tx);

    let rebuild = if needs_root_rebuild {
        true
    } else if pty_dirty || blink_flipped {
        !try_route_retained_updates(host, tx, now, blink_flipped, side_focus, grid::has_cached_rows())
    } else {
        false
    };

    let event = if !rebuild && !pty_dirty && matches!(host.terminal_untracked().bell, Bell::Quiet) {
        let settle_focus = if !host.terminal_untracked().workspaces.is_empty() { terminal_focus.as_deref() } else { None };
        let (stamp, wants_reattach) = compute_poll_stamp(host, settle_focus);
        if wants_reattach {
            TerminalPollEvent::Invalidate
        } else {
            let next_clock_due = min_opt_f64(min_opt_f64(blink_due, ime_due), idle_detach_due);
            let grid_trim_at = match host.terminal_untracked().grid_trim {
                memory::GridTrim::Clean => None,
                memory::GridTrim::Waiting { trim_at } => Some(trim_at),
            };
            TerminalPollEvent::Settle { stamp, next_clock_due, grid_trim_at }
        }
    } else {
        TerminalPollEvent::Invalidate
    };
    step_poll_state(&host.terminal_untracked().dirty_flag, event);
    rebuild
}
