//! Explicit LRU idle-detachment for server-backed [`TabBackend::PersistentPty`] sessions.
//!
//! Keeps the active workspace plus the [`MAX_MOUNTED_BG_WORKSPACES`] most recently used
//! background workspaces mounted for instant 0 ms switching. Older hidden background workspaces
//! whose tabs are server-backed [`TabBackend::PersistentPty`]s release their local
//! `TerminalSession` (worker thread, WebSocket, Ghostty `VtCore`, and `TerminalSnapshot`) and
//! hidden `GRID_ROWS` after [`IDLE_DETACH_SECS`], transitioning cleanly back to
//! [`mount::Mount::Unmounted`] while retaining full tab metadata so returning to the workspace
//! re-attaches and replays scrollback seamlessly from the server.

use std::sync::Arc;
use std::time::Duration;

use rune::Tx;
use rune::machine::Effects;
use terminal::{
    KeyInput, MouseInput, ScrollOp, SelectionOp, SessionPersistHandle, SessionStatus,
    TerminalSession, TerminalSnapshot, TerminalTheme, VtEvent,
};

use crate::{
    HoverLink, TabBackend, TerminalPane, TerminalSurfaceHost, TerminalTab, calls, grid, mount, ops,
    panel_key, persist, side_ops,
};

/// Most recently used background workspaces kept mounted alongside the active workspace so
/// switching among recent workspaces stays 0 ms instant.
pub const MAX_MOUNTED_BG_WORKSPACES: usize = 4;

/// Seconds a cold background workspace (beyond [`MAX_MOUNTED_BG_WORKSPACES`]) must remain hidden
/// before its server-backed [`TabBackend::PersistentPty`] tabs detach locally.
pub const IDLE_DETACH_SECS: f64 = 300.0;

/// Upper bound waiting for an async metadata save (`persist::queue_terminal_save`) before
/// detaching anyway when storage is slow or unavailable.
const FLUSH_TIMEOUT_SECS: f64 = 5.0;

/// Poll cadence while waiting for an in-flight metadata save to land in `persist::CACHE`.
const FLUSH_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Saved geometry and lightweight counters for a detached server-backed
/// [`TabBackend::PersistentPty`] tab: holds zero worker threads, zero Ghostty VT pages, and zero
/// `TerminalSnapshot` row allocations while hidden.
#[derive(Clone, Debug)]
pub struct DetachedSession {
    pub cols: u16,
    pub rows: u16,
    pub generation: u64,
    pub cursor_offset: i64,
    pub theme: TerminalTheme,
}

/// Explicit local attachment storage for a [`TerminalTab`].
pub enum TabSession {
    /// Live local `TerminalSession` + worker thread + Ghostty `VtCore` + `TerminalSnapshot`.
    Attached(TerminalSession),
    /// Detached server-backed persistent PTY: local worker thread and VT emulator dropped;
    /// re-attaching restores the screen and scrollback from the server.
    Detached(DetachedSession),
}

impl TabSession {
    pub fn attached(session: TerminalSession) -> Self {
        Self::Attached(session)
    }

    pub fn is_attached(&self) -> bool {
        matches!(self, Self::Attached(_))
    }

    /// Releases the local `TerminalSession` (shutting down its worker thread and dropping its
    /// Ghostty `VtCore` + `TerminalSnapshot`), preserving its last grid size and theme.
    pub fn detach(&mut self, theme: TerminalTheme) -> bool {
        let Self::Attached(session) = self else {
            return false;
        };
        let snap = session.peek();
        let meta = DetachedSession {
            cols: snap.cols.max(1),
            rows: snap.rows.max(1),
            generation: session.generation().wrapping_add(1),
            cursor_offset: session.cursor_offset(),
            theme,
        };
        *self = Self::Detached(meta);
        true
    }

    /// Replaces the slot with a freshly spawned `TerminalSession`.
    pub fn reattach(&mut self, session: TerminalSession) {
        *self = Self::Attached(session);
    }

    /// Last known `(cols, rows)` for re-attaching a tab at its previous grid size.
    pub fn grid_size(&self) -> (u16, u16) {
        match self {
            Self::Attached(s) => {
                let snap = s.peek();
                (snap.cols.max(1), snap.rows.max(1))
            }
            Self::Detached(d) => (d.cols.max(1), d.rows.max(1)),
        }
    }

    /// Saved `(cols, rows)` only when detached (`None` while attached), avoiding a snapshot lock
    /// on live tabs during save-queue collection.
    pub(crate) fn detached_grid_size(&self) -> Option<(u16, u16)> {
        match self {
            Self::Attached(_) => None,
            Self::Detached(d) => Some((d.cols.max(1), d.rows.max(1))),
        }
    }

    pub fn snapshot(&self) -> Arc<TerminalSnapshot> {
        match self {
            Self::Attached(s) => s.snapshot(),
            Self::Detached(d) => Arc::new(TerminalSnapshot::blank(d.cols.max(1), d.rows.max(1), &d.theme)),
        }
    }

    pub fn peek(&self) -> Arc<TerminalSnapshot> {
        match self {
            Self::Attached(s) => s.peek(),
            Self::Detached(d) => Arc::new(TerminalSnapshot::blank(d.cols.max(1), d.rows.max(1), &d.theme)),
        }
    }

    pub fn generation(&self) -> u64 {
        match self {
            Self::Attached(s) => s.generation(),
            Self::Detached(d) => d.generation,
        }
    }

    pub fn status(&self) -> SessionStatus {
        match self {
            Self::Attached(s) => s.status(),
            Self::Detached(_) => SessionStatus::Connecting,
        }
    }

    pub fn revealed(&self) -> bool {
        match self {
            Self::Attached(s) => s.revealed(),
            Self::Detached(_) => false,
        }
    }

    pub fn cursor_offset(&self) -> i64 {
        match self {
            Self::Attached(s) => s.cursor_offset(),
            Self::Detached(d) => d.cursor_offset,
        }
    }

    pub fn selected_text(&self) -> Option<String> {
        match self {
            Self::Attached(s) => s.selected_text(),
            Self::Detached(_) => None,
        }
    }

    pub fn drain_events(&self) -> Vec<VtEvent> {
        match self {
            Self::Attached(s) => s.drain_events(),
            Self::Detached(_) => Vec::new(),
        }
    }

    pub fn write_bytes(&self, bytes: impl Into<Vec<u8>>) {
        if let Self::Attached(s) = self {
            s.write_bytes(bytes);
        }
    }

    pub fn send_key(&self, key: KeyInput) {
        if let Self::Attached(s) = self {
            s.send_key(key);
        }
    }

    pub fn send_mouse(&self, mouse: MouseInput) {
        if let Self::Attached(s) = self {
            s.send_mouse(mouse);
        }
    }

    pub fn paste(&self, text: impl Into<String>) {
        if let Self::Attached(s) = self {
            s.paste(text);
        }
    }

    pub fn scroll(&self, op: ScrollOp) {
        if let Self::Attached(s) = self {
            s.scroll(op);
        }
    }

    pub fn resize(&self, cols: u16, rows: u16, cell_w_px: u32, cell_h_px: u32) {
        if let Self::Attached(s) = self {
            s.resize(cols, rows, cell_w_px, cell_h_px);
        }
    }

    pub fn select(&self, op: SelectionOp) {
        if let Self::Attached(s) = self {
            s.select(op);
        }
    }

    pub fn interact(&self) {
        if let Self::Attached(s) = self {
            s.interact();
        }
    }

    pub fn send_break(&self) {
        if let Self::Attached(s) = self {
            s.send_break();
        }
    }

    pub fn find(&self, needle: Option<String>) {
        if let Self::Attached(s) = self {
            s.find(needle);
        }
    }

    pub fn find_step(&self, older: bool) {
        if let Self::Attached(s) = self {
            s.find_step(older);
        }
    }

    pub fn hyperlink_at(&self, col: u16, row: u16) -> Option<String> {
        match self {
            Self::Attached(s) => s.hyperlink_at(col, row),
            Self::Detached(_) => None,
        }
    }

    pub fn clear_scrollback(&self) {
        if let Self::Attached(s) = self {
            s.clear_scrollback();
        }
    }

    pub fn selected_html(&self) -> Option<String> {
        match self {
            Self::Attached(s) => s.selected_html(),
            Self::Detached(_) => None,
        }
    }

    pub fn set_theme(&mut self, theme: TerminalTheme) {
        match self {
            Self::Attached(s) => s.set_theme(theme),
            Self::Detached(d) => d.theme = theme,
        }
    }

    pub fn persist_handle(&self) -> Option<SessionPersistHandle> {
        match self {
            Self::Attached(s) => Some(s.persist_handle()),
            Self::Detached(_) => None,
        }
    }

    pub fn estimated_bytes(&self) -> usize {
        match self {
            Self::Attached(s) => s.estimated_bytes(),
            Self::Detached(_) => 0,
        }
    }
}

/// Explicit active/hidden residency of a [`crate::TerminalWorkspace`] on `host.clock()` (`f64`
/// seconds, `wasm32`-safe).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum WorkspaceActivity {
    #[default]
    Active,
    Hidden { since: f64 },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ActivityEvent {
    Activated,
    HiddenAt { now: f64 },
}

impl WorkspaceActivity {
    pub fn step(&mut self, event: ActivityEvent) -> bool {
        let next = match (*self, event) {
            (Self::Active, ActivityEvent::Activated) => return false,
            (Self::Hidden { .. }, ActivityEvent::Activated) => Self::Active,
            (Self::Active, ActivityEvent::HiddenAt { now }) => Self::Hidden { since: now },
            (Self::Hidden { .. }, ActivityEvent::HiddenAt { .. }) => return false,
        };
        *self = next;
        true
    }

    pub fn hidden_since(self) -> Option<f64> {
        match self {
            Self::Active => None,
            Self::Hidden { since } => Some(since),
        }
    }
}

/// A cold background workspace eligible to detach now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadyDetach {
    pub ws_key: String,
    pub needs_persist: bool,
}

/// Explicit idle-detach scheduler state machine for cold background `PersistentPty` workspaces.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum IdleDetach {
    /// No cold background workspaces beyond [`MAX_MOUNTED_BG_WORKSPACES`] hold detachable tabs.
    #[default]
    Idle,
    /// At least one cold background workspace holds attached `PersistentPty` tabs; earliest
    /// eligibility deadline on `host.clock()` is `due_at`.
    Waiting { due_at: f64 },
    /// A cold workspace reached [`IDLE_DETACH_SECS`] with unsaved metadata in `persist::CACHE`;
    /// queued an async save while its sessions remain attached and waits until synced or `deadline`.
    Flushing { ws_key: String, deadline: f64 },
}

#[derive(Clone, Debug, PartialEq)]
pub enum IdleDetachEvent {
    Clear,
    Tick {
        now: f64,
        ready: Option<ReadyDetach>,
        more_ready: bool,
        next_due: Option<f64>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IdleDetachEffect {
    QueueSave,
    Detach { ws_key: String },
    Wake(Duration),
}

fn wake_delay(due_at: f64, now: f64) -> Duration {
    let secs = due_at - now;
    let clamped = if secs.is_finite() { secs.clamp(0.05, IDLE_DETACH_SECS) } else { IDLE_DETACH_SECS };
    Duration::from_secs_f64(clamped)
}

impl IdleDetach {
    pub fn estimated_bytes(&self) -> usize {
        match self {
            Self::Idle | Self::Waiting { .. } => 0,
            Self::Flushing { ws_key, .. } => ws_key.capacity(),
        }
    }

    pub fn step(&mut self, event: IdleDetachEvent) -> Effects<IdleDetachEffect> {
        let prev = std::mem::take(self);
        match (prev, event) {
            (_, IdleDetachEvent::Clear)
            | (_, IdleDetachEvent::Tick { ready: None, next_due: None, .. }) => {
                *self = Self::Idle;
                Effects::none()
            }
            (prev, IdleDetachEvent::Tick { now, ready: None, next_due: Some(due_at), .. }) => {
                let next = Self::Waiting { due_at };
                let same = prev == next;
                *self = next;
                if same { Effects::none() } else { Effects::one(IdleDetachEffect::Wake(wake_delay(due_at, now))) }
            }
            (
                Self::Flushing { ws_key: flushing, deadline },
                IdleDetachEvent::Tick { now, ready: Some(ready), more_ready, next_due },
            ) => {
                if ready.ws_key == flushing && ready.needs_persist && now < deadline {
                    *self = Self::Flushing { ws_key: flushing, deadline };
                    let wait = FLUSH_POLL_INTERVAL.min(wake_delay(deadline, now));
                    return Effects::one(IdleDetachEffect::Wake(wait));
                }
                if ready.ws_key != flushing && ready.needs_persist {
                    *self = Self::Flushing { ws_key: ready.ws_key, deadline: now + FLUSH_TIMEOUT_SECS };
                    return Effects::two(IdleDetachEffect::QueueSave, IdleDetachEffect::Wake(FLUSH_POLL_INTERVAL));
                }
                self.finish_detach(ready.ws_key, more_ready, next_due, now)
            }
            (
                Self::Idle | Self::Waiting { .. },
                IdleDetachEvent::Tick { now, ready: Some(ready), more_ready, next_due },
            ) => {
                if ready.needs_persist {
                    *self = Self::Flushing { ws_key: ready.ws_key, deadline: now + FLUSH_TIMEOUT_SECS };
                    Effects::two(IdleDetachEffect::QueueSave, IdleDetachEffect::Wake(FLUSH_POLL_INTERVAL))
                } else {
                    self.finish_detach(ready.ws_key, more_ready, next_due, now)
                }
            }
        }
    }

    fn finish_detach(
        &mut self,
        ws_key: String,
        more_ready: bool,
        next_due: Option<f64>,
        now: f64,
    ) -> Effects<IdleDetachEffect> {
        if more_ready {
            *self = Self::Waiting { due_at: now };
            Effects::two(IdleDetachEffect::Detach { ws_key }, IdleDetachEffect::Wake(Duration::from_millis(16)))
        } else if let Some(due_at) = next_due {
            *self = Self::Waiting { due_at };
            Effects::two(IdleDetachEffect::Detach { ws_key }, IdleDetachEffect::Wake(wake_delay(due_at, now)))
        } else {
            *self = Self::Idle;
            Effects::one(IdleDetachEffect::Detach { ws_key })
        }
    }
}

/// Zero-allocation helper to format `"terminal:{id}"` on the stack for `side_tab_visible` checks.
pub(crate) fn with_panel_key<R>(id: &str, f: impl FnOnce(&str) -> R) -> R {
    const PREFIX: &str = "terminal:";
    let total = PREFIX.len() + id.len();
    let mut stack = [0u8; 96];
    if total <= stack.len() {
        stack[..PREFIX.len()].copy_from_slice(PREFIX.as_bytes());
        stack[PREFIX.len()..total].copy_from_slice(id.as_bytes());
        if let Ok(key) = std::str::from_utf8(&stack[..total]) {
            return f(key);
        }
    }
    f(&panel_key(id))
}

/// Zero-allocation lookup of the active workspace key present in `pane.workspaces`.
pub(crate) fn active_workspace_key_ref(host: &dyn TerminalSurfaceHost) -> Option<&str> {
    let pane = host.terminal();
    if host.is_story_stage() {
        let key = host.story_workspace_key();
        return pane.workspaces.get_key_value(key).map(|(k, _)| k.as_str());
    }
    let sid = host.active_session_id()?;
    let srv = ops::server_id_str(host);
    let root = host.panel_root(sid);
    pane.workspaces
        .keys()
        .find(|k| k.split_once('\0') == Some((srv, root)))
        .map(String::as_str)
}

/// Keeps `lru_order` and each workspace's [`WorkspaceActivity`] in sync with the active workspace.
/// Zero allocations and zero `host.terminal_mut()` writes when steady.
fn sync_workspace_activity(host: &mut dyn TerminalSurfaceHost, now: f64) {
    let (needs_lru, needs_activity, active_owned) = {
        let pane = host.terminal();
        if pane.workspaces.is_empty() {
            return;
        }
        let active_wk = active_workspace_key_ref(host);
        let needs_lru = active_wk.is_some_and(|ak| pane.lru_order.last().map(String::as_str) != Some(ak));
        let needs_activity = pane.workspaces.iter().any(|(wk, ws)| {
            let is_active = active_wk == Some(wk.as_str());
            is_active != matches!(ws.activity, WorkspaceActivity::Active)
        });
        if !needs_lru && !needs_activity {
            return;
        }
        (needs_lru, needs_activity, active_wk.map(str::to_owned))
    };

    let pane = host.terminal_mut();
    if needs_lru && let Some(ak) = active_owned.as_deref() {
        pane.touch_lru(ak);
    }
    if needs_activity {
        for (wk, ws) in &mut pane.workspaces {
            if active_owned.as_deref() == Some(wk.as_str()) {
                ws.activity.step(ActivityEvent::Activated);
            } else {
                ws.activity.step(ActivityEvent::HiddenAt { now });
            }
        }
    }
}

/// Verifies every safety invariant before detaching `tab` in background workspace `wk`:
/// - server-backed `TabBackend::PersistentPty` only (never local/stream/fixture shells)
/// - currently `TabSession::Attached` and `Mount::Live`, settled `SessionStatus::Connected`
/// - not visible in this window or active in another window's / narrow mode's `GRID_ROWS`
/// - not focused, no active drag/edge-scroll/selection/find/hover/preedit/rename/paste/osc8
fn is_tab_detachable(
    host: &dyn TerminalSurfaceHost,
    pane: &TerminalPane,
    wk: &str,
    tab: &TerminalTab,
    focus: Option<&(String, String)>,
) -> bool {
    if !matches!(tab.backend, TabBackend::PersistentPty)
        || !tab.session.is_attached()
        || !matches!(tab.mount, mount::Mount::Live { .. })
    {
        return false;
    }
    if tab.focused.get()
        || focus.is_some_and(|(fw, fid)| fw == wk && fid == &tab.id)
        || !matches!(tab.drag, mount::TextDrag::Idle)
        || tab.edge_scroll.is_some()
        || tab.find.is_some()
        || tab.hover != HoverLink::None
        || tab.preedit.is_some()
        || pane.renaming.is_renaming_tab(wk, &tab.id)
        || pane.pending_paste.as_ref().is_some_and(|p| p.ws == wk && p.tab == tab.id)
        || pane
            .pending_osc8
            .as_ref()
            .is_some_and(|p| wk.split_once('\0').map(|(_, s)| s) == Some(p.sid.as_str()))
    {
        return false;
    }
    if with_panel_key(&tab.id, |k| host.side_tab_visible(k)) || grid::is_tab_active_in_grid(&tab.id) {
        return false;
    }
    if tab.session.status() != SessionStatus::Connected || tab.session.generation() == 0 {
        return false;
    }
    tab.session.selected_text().is_none()
}

/// Zero-allocation scan over `lru_order` (newest to oldest) for cold background `PersistentPty`
/// workspaces beyond [`MAX_MOUNTED_BG_WORKSPACES`].
fn scan_cold_workspaces(
    host: &dyn TerminalSurfaceHost,
    now: f64,
) -> (Option<ReadyDetach>, bool, Option<f64>) {
    let pane = host.terminal();
    let active_wk = active_workspace_key_ref(host);
    let mut mounted_bg = 0usize;
    let mut ready: Option<ReadyDetach> = None;
    let mut more_ready = false;
    let mut next_due: Option<f64> = None;
    let mut focus: Option<Option<(String, String)>> = None;

    for wk in pane.lru_order.iter().rev() {
        if active_wk == Some(wk.as_str()) {
            continue;
        }
        let Some(ws) = pane.workspaces.get(wk.as_str()) else { continue };
        let has_attached = ws.tabs.iter().any(|t| t.session.is_attached());
        if !has_attached {
            continue;
        }
        mounted_bg += 1;
        if mounted_bg <= MAX_MOUNTED_BG_WORKSPACES {
            continue;
        }
        if ws.call != calls::Call::Idle {
            continue;
        }
        let Some(since) = ws.activity.hidden_since() else { continue };
        let due = since + IDLE_DETACH_SECS;
        if now >= due {
            let focus_ref = focus.get_or_insert_with(|| side_ops::terminal_focus(host)).as_ref();
            let has_detachable = ws
                .tabs
                .iter()
                .any(|t| is_tab_detachable(host, pane, wk, t, focus_ref));
            if has_detachable {
                if ready.is_none() {
                    let needs_persist = persist::workspace_needs_save(host, wk);
                    ready = Some(ReadyDetach { ws_key: wk.clone(), needs_persist });
                } else {
                    more_ready = true;
                }
            }
        } else {
            let has_candidate = ws.tabs.iter().any(|t| {
                matches!(t.backend, TabBackend::PersistentPty)
                    && t.session.is_attached()
                    && matches!(t.mount, mount::Mount::Live { .. })
            });
            if has_candidate {
                next_due = Some(next_due.map_or(due, |prev| prev.min(due)));
            }
        }
    }
    (ready, more_ready, next_due)
}

/// Detaches all eligible `PersistentPty` tabs in `ws_key` via `Mount::step(MountEvent::IdleDetach)`.
fn detach_workspace(host: &mut dyn TerminalSurfaceHost, ws_key: &str) -> bool {
    let focus = side_ops::terminal_focus(host);
    let theme = host.terminal_theme(ops::terminal_dark(host));
    let tab_ids: Vec<String> = {
        let pane = host.terminal();
        if active_workspace_key_ref(host) == Some(ws_key) {
            return false;
        }
        let Some(ws) = pane.workspaces.get(ws_key) else { return false };
        if ws.call != calls::Call::Idle {
            return false;
        }
        ws.tabs
            .iter()
            .filter(|t| is_tab_detachable(host, pane, ws_key, t, focus.as_ref()))
            .map(|t| t.id.clone())
            .collect()
    };
    if tab_ids.is_empty() {
        return false;
    }
    let mut detached_any = false;
    let pane = host.terminal_mut();
    let Some(ws) = pane.workspaces.get_mut(ws_key) else { return false };
    for id in &tab_ids {
        let Some(tab) = ws.tabs.iter_mut().find(|t| &t.id == id) else { continue };
        if !matches!(tab.backend, TabBackend::PersistentPty) || !tab.session.is_attached() {
            continue;
        }
        for effect in tab.mount.step(mount::MountEvent::IdleDetach) {
            if matches!(effect, mount::MountEffect::Detach) && tab.session.detach(theme.clone()) {
                tab.fit.set(mount::Fit::Unmeasured);
                grid::evict_tab_rows_if_hidden(&tab.id);
                detached_any = true;
            }
        }
    }
    detached_any
}

/// Per-frame zero-allocation idle-detach poll. Returns `true` when at least one tab detached.
pub(crate) fn poll_idle_detach(host: &mut dyn TerminalSurfaceHost, tx: &mut Tx) -> bool {
    let now = host.clock();
    sync_workspace_activity(host, now);

    if ops::live_terminals(host).is_none() || host.terminal().workspaces.len() <= MAX_MOUNTED_BG_WORKSPACES {
        if host.terminal().idle_detach != IdleDetach::Idle {
            drop(host.terminal_mut().idle_detach.step(IdleDetachEvent::Clear));
        }
        return false;
    }

    let (ready, more_ready, next_due) = scan_cold_workspaces(host, now);
    let steady = ready.is_none()
        && match (&host.terminal().idle_detach, next_due) {
            (IdleDetach::Idle, None) => true,
            (IdleDetach::Waiting { due_at }, Some(next)) if *due_at == next => true,
            _ => false,
        };
    if steady {
        return false;
    }

    let effects = host
        .terminal_mut()
        .idle_detach
        .step(IdleDetachEvent::Tick { now, ready, more_ready, next_due });
    let mut changed = false;
    for effect in effects {
        match effect {
            IdleDetachEffect::QueueSave => persist::queue_terminal_save(host),
            IdleDetachEffect::Detach { ws_key } => changed |= detach_workspace(host, &ws_key),
            IdleDetachEffect::Wake(after) => tx.wake_after(after),
        }
    }
    changed
}