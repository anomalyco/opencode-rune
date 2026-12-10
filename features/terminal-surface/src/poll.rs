//! Per-frame terminal polling: mount state machine syncing, worker event draining,
//! `?1004` focus reports, theme updates, visual bell timeout, phase-locked cursor blink,
//! and isolated `RetainedRegion` splice routing (`C5-Term`).

use std::cell::Cell;
use std::sync::atomic::Ordering;

use opencode_kit::client::Server;
use rune::{RegionToken, Tx};
use terminal::{SessionStatus, TerminalConfig, TerminalSession, VtEvent};

use crate::retained::{self, ImeSyncEvent, ImeSyncState};
use crate::{
    BellEffect, BellEvent, BlinkEffect, CursorBlink, FocusClaimEffect, FocusClaimEvent,
    PaintedTheme, TabBackend, TerminalSurfaceHost, TerminalTab, grid, idle_detach, mount, ops,
    persist, side_ops,
};

fn is_tab_shown(host: &dyn TerminalSurfaceHost, tab_id: &str) -> bool {
    idle_detach::with_panel_key(tab_id, |k| host.side_tab_visible(k))
        || grid::is_tab_narrow_shown(tab_id)
}

fn tab_needs_mount_sync(
    host: &dyn TerminalSurfaceHost,
    is_active_ws: bool,
    connection: u32,
    tab: &TerminalTab,
) -> bool {
    match tab.mount {
        mount::Mount::Live { .. } => matches!(tab.session.status(), SessionStatus::Failed(_)),
        mount::Mount::Failed { connection: was } => {
            connection > was || !is_active_ws || !is_tab_shown(host, &tab.id)
        }
        mount::Mount::Unmounted => {
            tab.session.wants_reattach() || (is_active_ws && is_tab_shown(host, &tab.id))
        }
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
    let active_wk = idle_detach::active_workspace_key_ref(host);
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
    let mut attach = Vec::new();
    let mut changed = false;
    let ids: Vec<(String, String)> = host
        .terminal_untracked()
        .workspaces
        .iter()
        .flat_map(|(wk, ws)| ws.tabs.iter().map(|t| (wk.clone(), t.id.clone())))
        .collect();
    for (wk, id) in ids {
        let visible = routed.as_deref() == Some(wk.as_str()) && is_tab_shown(host, &id);
        let Some(tab) = ops::terminal_tab_mut(host, &wk, &id) else { continue };
        let shown = visible
            || (matches!(tab.mount, mount::Mount::Unmounted) && tab.session.wants_reattach());
        let event = if matches!(tab.mount, mount::Mount::Live { .. })
            && matches!(tab.session.status(), SessionStatus::Failed(_))
        {
            mount::MountEvent::Failed { shown, connection }
        } else {
            mount::MountEvent::Sync { shown, connection }
        };
        let before = tab.mount;
        let mut queued_attach = false;
        for effect in tab.mount.step(event) {
            match effect {
                mount::MountEffect::Mount => {
                    attach.push((wk.clone(), id.clone()));
                    queued_attach = true;
                }
                mount::MountEffect::Detach => {
                    if matches!(tab.backend, TabBackend::PersistentPty) {
                        if tab.session.detach(theme.clone()) {
                            tab.fit.set(mount::Fit::Unmeasured);
                            grid::evict_tab_rows_if_hidden(&tab.id);
                        } else {
                            tab.session.clear_failure();
                        }
                    }
                }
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
fn attach_terminal(
    host: &mut dyn TerminalSurfaceHost,
    srv: Server,
    wk: &str,
    id: &str,
    observer: bool,
    connection: u32,
) -> bool {
    let now = host.clock();
    let theme = host.terminal_theme(ops::terminal_dark(host));
    let waker = ops::terminal_waker(host);
    host.fetch_terminal_fonts_if_wasm();
    let Some(ws) = host.terminal_mut().workspaces.get_mut(wk) else { return false };
    let Some(tab) = ws.tabs.iter_mut().find(|t| t.id == id) else { return false };
    let (cols, rows) = tab.session.grid_size();
    let config = TerminalConfig {
        cols,
        rows,
        theme,
        ..TerminalConfig::default()
    };
    match TerminalSession::spawn_persistent_pty(srv, id.to_owned(), config, observer, waker) {
        Ok(session) => {
            tab.session.reattach(session);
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

/// Routes pure live PTY output and 2 Hz cursor blink updates directly into each mounted tab's
/// `RetainedRegion` handles (`screen` + `scrollbar`) via `Tx::invalidate_region`.
///
/// Returns `true` when every visible dirty tab was spliced through its mounted `RetainedRegion`
/// with zero outer structural changes (so `poll_terminal` returns `false` and Rune skips root
/// `App::view()` via `CommitKind::Retained`), or `false` when a full rebuild is required.
fn try_route_retained_updates(
    host: &dyn TerminalSurfaceHost,
    tx: &mut Tx,
    now: f64,
    blink_flipped: bool,
) -> bool {
    let pane = host.terminal_untracked();
    let story = host.is_story_stage();
    let focus = if story || host.is_window_blurred() {
        None
    } else {
        side_ops::terminal_focus(host)
    };
    let mut tokens: Vec<RegionToken> = Vec::new();

    for (wk, ws) in &pane.workspaces {
        let story_active = story.then(|| {
            ws.active
                .as_deref()
                .or_else(|| ws.tabs.first().map(|t| t.id.as_str()))
        });
        for tab in &ws.tabs {
            let cur_gen = tab.session.generation();
            let gen_changed = cur_gen != tab.retained.last_gen.get();
            let tab_focused = if story {
                pane.story.is_focused() && story_active.flatten() == Some(tab.id.as_str())
            } else {
                focus.as_ref().is_some_and(|(fw, fid)| fw == wk && *fid == tab.id)
            };
            if !gen_changed && !(blink_flipped && tab_focused) {
                continue;
            }
            let mounted = tab.retained.both_mounted();
            let shown = mounted
                || is_tab_shown(host, &tab.id)
                || (story && story_active.flatten() == Some(tab.id.as_str()));
            if !shown {
                tab.retained.last_gen.set(cur_gen);
                continue;
            }
            if !mounted {
                return false;
            }
            if gen_changed {
                let snap = tab.session.peek();
                let rendered_ime = tab.retained.rendered_ime_pos();
                let outer = retained::compute_outer_stamp(tab, &snap, rendered_ime);
                if tab.retained.last_outer.get() != Some(outer) {
                    return false;
                }
                if tab_focused && !snap.cursor.password_input {
                    let pos = retained::cursor_ime_cell(&snap);
                    let effects = tab.retained.step_ime(ImeSyncEvent::Observed { pos, now });
                    if retained::apply_ime_effects(effects, tx) {
                        return false;
                    }
                } else {
                    let effects = tab.retained.step_ime(ImeSyncEvent::Hidden);
                    let _ = retained::apply_ime_effects(effects, tx);
                }
                tokens.push(tab.retained.screen.token());
                if snap.scrollbar != tab.retained.last_scrollbar.get() {
                    tab.retained.last_scrollbar.set(snap.scrollbar);
                    tokens.push(tab.retained.scrollbar.token());
                }
                tab.retained.last_gen.set(cur_gen);
            } else {
                tokens.push(tab.retained.screen.token());
            }
        }
    }

    for token in tokens {
        tx.invalidate_region(token);
    }
    true
}

/// Drains worker updates, visual bell flashes, exited/recovered PTYs, and phase-locked cursor blink edges.
///
/// Pure PTY output ticks and 2 Hz cursor blink edges touch zero `Tracked<TerminalPane>` mutations,
/// route through mounted `RetainedRegion` handles via `Tx::invalidate_region`, and return `false`
/// so Rune splices only the terminal islands without running root `App::view()`.
pub fn poll_terminal(host: &mut dyn TerminalSurfaceHost, tx: &mut Tx) -> bool {
    if host.terminal_untracked().focus_claim.is_pending() {
        for effect in host.terminal_mut().focus_claim.step(FocusClaimEvent::Poll) {
            match effect {
                FocusClaimEffect::FocusScreen => {
                    if tx.focused() != Some(grid::SCREEN_KEY) {
                        tx.focus(grid::SCREEN_KEY, tx.focus_visible());
                    }
                }
            }
        }
    }
    if host.poll_story_variant() {
        return true;
    }

    // A session whose strip holds terminal tabs loads its terminals, so the tabs can show.
    let stored_tabs = !host.is_story_stage()
        && match host.active_session_id() {
            Some(id) => host.session_has_terminal_tabs(id),
            None => false,
        };
    if stored_tabs
        && let Some(wk) = ops::active_terminal_workspace_key(host)
        && !host.terminal_untracked().workspaces.contains_key(&wk)
        && !host.active_session_id().is_some_and(|id| ops::waits_for_folder(host, id))
    {
        persist::ensure_terminal_workspace_hydrated(host, &wk);
        return true;
    }

    if !host.terminal_untracked().workspaces.is_empty() {
        let dark = ops::terminal_dark(host);
        let painted = Some(PaintedTheme {
            dark,
            theme: opencode_ui::themes::active(),
            generation: opencode_ui::themes::generation(),
        });
        if host.terminal_untracked().last_theme != painted {
            let theme = host.terminal_theme(dark);
            let pane = host.terminal_mut();
            pane.last_theme = painted;
            for ws in pane.workspaces.values_mut() {
                for tab in &mut ws.tabs {
                    tab.session.set_theme(theme.clone());
                }
            }
        }
    }

    let now = host.clock();
    let pty_dirty = host.terminal_untracked().dirty_flag.swap(false, Ordering::AcqRel);
    let mut needs_root_rebuild = false;

    if pty_dirty {
        let story = host.is_story_stage();
        let mut bell = false;
        let mut title_updates: Vec<(String, String, String)> = Vec::new();
        let mut to_remove: Vec<String> = Vec::new();

        // Drain worker events through an untracked shared reference so pure PTY output never
        // bumps `Tracked<TerminalPane>`.
        for (wk, ws) in &host.terminal_untracked().workspaces {
            for tab in &ws.tabs {
                for ev in tab.session.drain_events() {
                    match ev {
                        VtEvent::Bell => bell = true,
                        VtEvent::TitleChanged(new_title)
                            if !tab.custom_title
                                && !new_title.is_empty()
                                && tab.title != new_title =>
                        {
                            title_updates.push((wk.clone(), tab.id.clone(), new_title));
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
                if let Some(tab) = pane
                    .workspaces
                    .get_mut(&wk)
                    .and_then(|ws| ws.tabs.iter_mut().find(|t| t.id == tid))
                {
                    tab.title = new_title;
                }
            }
            persist::queue_terminal_title_save(host);
            needs_root_rebuild = true;
        }
        if !to_remove.is_empty() {
            for tid in to_remove {
                let _ = side_ops::remove_exited_pty(host, &tid);
            }
            needs_root_rebuild = true;
        }
        if bell {
            needs_root_rebuild = true;
            for effect in host.terminal_mut().bell.step(BellEvent::Rang { now }) {
                match effect {
                    BellEffect::Wake(after) => tx.wake_after(after),
                    BellEffect::Expired => needs_root_rebuild = true,
                }
            }
        }
    }

    needs_root_rebuild |= sync_terminal_mounts(host);

    // Focus reports (`?1004`): the program hears its terminal gain and lose the keyboard, the
    // window's included (vim's FocusGained reloads a file the agent changed).
    let mut focus_gained = false;
    let mut focus_lost = false;
    if !host.terminal_untracked().workspaces.is_empty() {
        let focus = if host.is_window_blurred() { None } else { side_ops::terminal_focus(host) };
        for (wk, ws) in &host.terminal_untracked().workspaces {
            for tab in &ws.tabs {
                let has = focus.as_ref().is_some_and(|(fw, fid)| fw == wk && *fid == tab.id);
                if tab.focused.replace(has) != has {
                    focus_gained |= has;
                    focus_lost |= !has;
                    if tab.session.peek().focus_reporting {
                        tab.session
                            .write_bytes(if has { b"\x1b[I".to_vec() } else { b"\x1b[O".to_vec() });
                    }
                    if !has {
                        let effects = tab.retained.step_ime(ImeSyncEvent::Hidden);
                        let _ = retained::apply_ime_effects(effects, tx);
                    }
                }
            }
        }
    }
    if focus_gained
        || (focus_lost && !matches!(host.terminal_untracked().blink_state(), CursorBlink::Lit { .. }))
    {
        host.terminal_untracked().reset_blink_untracked(now);
        needs_root_rebuild = true;
    }

    if host.terminal_untracked().bell.expired(now) {
        for effect in host.terminal_mut().bell.step(BellEvent::Tick { now }) {
            match effect {
                BellEffect::Wake(after) => tx.wake_after(after),
                BellEffect::Expired => needs_root_rebuild = true,
            }
        }
    }

    // Check resting `terminal-ime` settle deadlines for mounted tabs.
    if !needs_root_rebuild {
        for ws in host.terminal_untracked().workspaces.values() {
            for tab in &ws.tabs {
                if matches!(tab.retained.ime_sync.get(), ImeSyncState::Pending { .. }) {
                    let effects = tab.retained.step_ime(ImeSyncEvent::Tick { now });
                    if retained::apply_ime_effects(effects, tx) {
                        needs_root_rebuild = true;
                    }
                }
            }
        }
    }

    let visible_and_focused = if host.terminal_untracked().workspaces.is_empty() {
        false
    } else if host.is_story_stage() {
        host.terminal_untracked().story.is_focused()
    } else {
        !host.is_window_blurred() && side_ops::terminal_focus(host).is_some()
    };

    let mut blink_flipped = false;
    if visible_and_focused {
        let focused_tab = if host.is_story_stage() {
            ops::active_terminal_workspace_key(host).and_then(|k| {
                let ws = host.terminal_untracked().workspaces.get(&k)?;
                let id = ws
                    .active
                    .as_deref()
                    .or_else(|| ws.tabs.first().map(|t| t.id.as_str()))?;
                Some((k, id.to_owned()))
            })
        } else {
            side_ops::terminal_focus(host)
        };
        let blinks = focused_tab
            .as_ref()
            .and_then(|(k, id)| {
                let ws = host.terminal_untracked().workspaces.get(k)?;
                let tab = ws.tabs.iter().find(|t| t.id == *id)?;
                let c = tab.session.peek().cursor;
                Some(c.visible && c.in_viewport && c.blinking)
            })
            .unwrap_or(false);

        if blinks {
            let blink = host.terminal_untracked().blink_state();
            if blink.flips_at(now) {
                for effect in host.terminal_untracked().step_blink_untracked(now) {
                    match effect {
                        BlinkEffect::Redraw => blink_flipped = true,
                        BlinkEffect::Wake(after) => tx.wake_after(after),
                    }
                }
            } else if !blink.is_resting(now) {
                tx.wake_after(blink.next_edge(now));
            }
        }
    }

    crate::memory::poll_hidden_grid_trim(host, tx);
    needs_root_rebuild |= idle_detach::poll_idle_detach(host, tx);

    if needs_root_rebuild {
        return true;
    }
    if pty_dirty || blink_flipped {
        return !try_route_retained_updates(host, tx, now, blink_flipped);
    }
    false
}