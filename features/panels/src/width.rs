//! How the session row splits between the chat panel and the side region
//! (`session/session-panel-width.ts`, `session/screen-layout.ts`). The side region has no width of
//! its own: the chat panel keeps one (600 until the divider is dragged, then the session's own) and
//! the side region takes the rest of the row, so it grows with the window rather than the chat.
//!
//! Also owns transient per-window compact (tape) panel size overrides so a panel like `perf:main`
//! can collapse below the drag minimum without mutating persisted `session_width` / `bottom_height`
//! (including `None`/unset) or shrinking sibling tabs.

use std::collections::HashSet;

use crate::SessionPane;
use crate::host::PanelsHost;
use crate::state::{BOTTOM_DEFAULT_H, SPLIT_DEFAULT_RATIO, SessionSideState, all_panels, bottom_open};
use crate::tabs::{session_pane_tab, session_tab_pane};

/// `DEFAULT_SESSION_WIDTH` (`shell/state/layout.tsx`).
pub const SESSION_DEFAULT_W: f32 = 600.0;
/// `SESSION_PANEL_WIDTH_MIN`: room for the session header's title beside its controls.
pub const SESSION_MIN_W: f32 = 400.0;
/// `SIDE_PANE_WIDTH_MIN`: how narrow a drag takes the side region.
pub const SIDE_PANE_MIN_W: f32 = 320.0;
/// Transient compact (tape) bar height for Bottom pane.
pub const COMPACT_BOTTOM_BAR_H: f32 = 28.0;
/// Transient compact (tape) total card height for Bottom pane (~52 pt content + 28.5 pt chrome).
pub const COMPACT_BOTTOM_H: f32 = 80.5;
/// Transient compact (tape) bar height for Side pane.
pub const COMPACT_SIDE_BAR_H: f32 = 32.0;
/// Transient compact (tape) width for a narrow vertical Side strip.
pub const COMPACT_SIDE_W: f32 = 58.0;
/// `SESSION_PANEL_WIDTH_FIT`: the chat panel's floor until the divider is dragged.
const SESSION_FIT_W: f32 = 450.0;
/// `REVIEW_PANE_WIDTH_FIT` and `_SPLIT`: what the side region keeps until the divider is
/// dragged, wider while a panel shows split diffs.
const REVIEW_FIT_W: f32 = 480.0;
const REVIEW_FIT_SPLIT_W: f32 = 800.0;
/// The row's inline insets (`px-[var(--shell-inline-inset,8px)]`) and the gap between its panes.
const ROW_INSET: f32 = 8.0;
const ROW_GAP: f32 = 8.0;

/// Explicit state machine tracking whether a divider drag promoted a compact (tape) panel to Full,
/// so cancelling the drag restores the exact prior compact mode alongside the stored size.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum CompactDrag {
    #[default]
    Idle,
    Promoted {
        session_id: String,
        panel_key: String,
    },
}

/// Events delivered to [`CompactDrag::step`].
pub enum CompactDragEvent {
    Down { active_compact: Option<(String, String)>, clicks: u32 },
    Up { cancelled: bool },
}

/// Effect returned by [`CompactDrag::step`].
pub enum CompactDragEffect {
    None,
    Promote(String, String),
    Restore(String, String),
}

impl CompactDrag {
    pub fn step(&mut self, event: CompactDragEvent) -> CompactDragEffect {
        let prev = std::mem::take(self);
        let (next, effect) = match (prev, event) {
            (_, CompactDragEvent::Down { active_compact: Some((sid, key)), clicks: ..=1 }) => (
                Self::Promoted { session_id: sid.clone(), panel_key: key.clone() },
                CompactDragEffect::Promote(sid, key),
            ),
            (Self::Promoted { session_id, panel_key }, CompactDragEvent::Up { cancelled: true }) => {
                (Self::Idle, CompactDragEffect::Restore(session_id, panel_key))
            }
            (_, CompactDragEvent::Up { .. }) => (Self::Idle, CompactDragEffect::None),
            (state, _) => (state, CompactDragEffect::None),
        };
        *self = next;
        effect
    }
}

/// Transient, per-window compact panel override registry (never persisted to `ui.json`).
#[derive(Clone, Debug, Default)]
pub struct CompactState {
    pub active: HashSet<(String, String)>,
    pub bottom_drag: CompactDrag,
    pub chat_drag: CompactDrag,
}

/// Whether `key` in `session_id` has an active transient compact (tape) override.
pub fn is_panel_compact(host: &dyn PanelsHost, session_id: &str, key: &str) -> bool {
    let active = &host.side().compact.active;
    !active.is_empty() && active.iter().any(|(s, k)| s == session_id && k == key)
}

/// Sets or clears `key`'s transient compact (tape) override for `session_id`.
pub fn set_panel_compact(host: &mut dyn PanelsHost, session_id: &str, key: &str, compact: bool) {
    let set = &mut host.side_mut().compact.active;
    if compact {
        set.insert((session_id.to_owned(), key.to_owned()));
    } else {
        set.retain(|(s, k)| !(s == session_id && k == key));
    }
}

/// Clears any transient compact override for `key` when its tab closes.
pub fn clear_panel_compact(host: &mut dyn PanelsHost, session_id: &str, key: &str) {
    set_panel_compact(host, session_id, key, false);
}

/// If the currently displayed active tab in `pane` for the routed session uses the transient
/// compact override (and is neither covered by New tab nor sharing the side column with a visible
/// Split sibling), returns `Some((session_id, panel_key))`.
pub fn active_compact_in_pane(host: &dyn PanelsHost, pane: SessionPane) -> Option<(String, String)> {
    let side = host.side();
    if side.compact.active.is_empty() {
        return None;
    }
    let sid = host.panel_session_id()?;
    if pane == SessionPane::Bottom && !bottom_open(host) {
        return None;
    }
    if side.adding.iter().any(|n| n.session_id == sid && n.pane == pane) {
        return None;
    }
    let st = side.sessions.get(sid)?;
    let tabs = &st.tab_state.tabs;
    if pane == SessionPane::Side {
        let has_split = tabs.all.iter().any(|k| session_tab_pane(tabs, k) == SessionPane::Split)
            || side.adding.iter().any(|n| n.session_id == sid && n.pane == SessionPane::Split);
        if has_split {
            return None;
        }
    }
    let active = session_pane_tab(tabs, pane)?;
    side.compact
        .active
        .iter()
        .any(|(s, k)| s == sid && k == active)
        .then(|| (sid.to_owned(), active.to_owned()))
}

/// `sessionPanelWidthMax`: the widest the chat panel gets in `available` (the row less its gap).
pub fn session_width_max(available: f32, split: bool, resized: bool) -> f32 {
    if resized {
        return SESSION_MIN_W.max(available - SIDE_PANE_MIN_W);
    }
    let pane = if split { REVIEW_FIT_SPLIT_W } else { REVIEW_FIT_W };
    SESSION_FIT_W.max(available - pane)
}

/// `clampSessionPanelWidth`: a stored width, raised to the minimum and kept below the maximum.
pub fn clamp_session_width(width: f32, available: f32, split: bool, resized: bool) -> f32 {
    width.max(SESSION_MIN_W).min(session_width_max(available, split, resized))
}

/// The session row's width less the gap between its panes (`available` in `screen-layout.ts`),
/// for a window `zoomed_w` wide.
pub fn session_row_available(host: &dyn PanelsHost, zoomed_w: f32) -> f32 {
    (zoomed_w - host.sidebar_shown_w() - ROW_INSET * 2.0 - ROW_GAP).max(0.0)
}

/// The width the routed session stores for its chat panel, and whether the user dragged it.
fn stored_session_width(host: &dyn PanelsHost) -> (f32, bool) {
    let stored = routed_side(host).and_then(|st| st.session_width);
    (stored.unwrap_or(SESSION_DEFAULT_W), stored.is_some())
}

/// Whether a side panel asks for the wider minimum (`region.wide`): any of them, shown or not,
/// as the review does while its diffs are split.
pub fn side_wide(host: &dyn PanelsHost) -> bool {
    all_panels(host).iter().any(|p| p.is_wide(host))
}

/// The chat panel's width beside an open side region (`resizedWidth`).
pub fn chat_width(host: &dyn PanelsHost, zoomed_w: f32) -> f32 {
    let avail = session_row_available(host, zoomed_w);
    if active_compact_in_pane(host, SessionPane::Side).is_some() {
        return (avail - COMPACT_SIDE_W).max(SESSION_MIN_W).min(avail);
    }
    let (width, resized) = stored_session_width(host);
    clamp_session_width(width, avail, side_wide(host), resized)
}

/// The side region's open width: what the chat panel leaves of the row.
pub fn side_width(host: &dyn PanelsHost, zoomed_w: f32) -> f32 {
    let avail = session_row_available(host, zoomed_w);
    if active_compact_in_pane(host, SessionPane::Side).is_some() {
        return COMPACT_SIDE_W.min((avail - SESSION_MIN_W).max(0.0)).max(0.0);
    }
    (avail - chat_width(host, zoomed_w)).max(0.0)
}

/// The widest a drag takes the chat panel (`panel.max`).
pub fn chat_width_max(host: &dyn PanelsHost, zoomed_w: f32) -> f32 {
    session_width_max(session_row_available(host, zoomed_w), side_wide(host), true)
}

fn routed_side(host: &dyn PanelsHost) -> Option<&SessionSideState> {
    host.panel_session_id().and_then(|id| host.side().sessions.get(id))
}

/// The side pane's share of the side region's height while a pane splits below it.
pub fn split_ratio(host: &dyn PanelsHost) -> f32 {
    routed_side(host).and_then(|st| st.split_ratio).unwrap_or(SPLIT_DEFAULT_RATIO)
}

/// The bottom pane's effective height (transient compact override when active, else stored/default).
pub fn bottom_height(host: &dyn PanelsHost) -> f32 {
    if active_compact_in_pane(host, SessionPane::Bottom).is_some() {
        return COMPACT_BOTTOM_H;
    }
    routed_side(host).and_then(|st| st.bottom_height).unwrap_or(BOTTOM_DEFAULT_H)
}
