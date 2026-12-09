//! Terminal memory accounting ([`TerminalPane::estimated_bytes`]) and explicit hidden `GRID_ROWS`
//! rest/idle trimming ([`GridTrim`]).

#![forbid(unsafe_code)]

use rune::machine::Effects;

use crate::{TerminalPane, TerminalSurfaceHost, TerminalTab, TerminalWorkspace, grid, ops, persist};

/// Seconds a hidden terminal tab retains its shaped `GRID_ROWS` before automatic eviction.
pub const HIDDEN_GRID_TRIM_DELAY: f64 = 10.0;

/// Explicit rest/idle trim state for hidden `GRID_ROWS` caches.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum GridTrim {
    /// All cached `GRID_ROWS` belong to currently visible tabs (or the cache is empty).
    #[default]
    Clean,
    /// At least one hidden tab still holds cached `GRID_ROWS`; waiting until `trim_at`
    /// (`host.clock()`) before evicting hidden caches so rapid tab switches stay instant.
    Waiting { trim_at: f64 },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GridTrimEvent {
    Tick { has_hidden: bool, now: f64 },
    Cleared,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GridTrimEffect {
    TrimHidden,
}

impl GridTrim {
    pub fn step(&mut self, event: GridTrimEvent) -> Effects<GridTrimEffect> {
        match (*self, event) {
            (_, GridTrimEvent::Cleared) | (_, GridTrimEvent::Tick { has_hidden: false, .. }) => {
                *self = Self::Clean;
                Effects::none()
            }
            (Self::Clean, GridTrimEvent::Tick { has_hidden: true, now }) => {
                *self = Self::Waiting { trim_at: now + HIDDEN_GRID_TRIM_DELAY };
                Effects::none()
            }
            (Self::Waiting { trim_at }, GridTrimEvent::Tick { has_hidden: true, now }) if now >= trim_at => {
                *self = Self::Clean;
                Effects::one(GridTrimEffect::TrimHidden)
            }
            (Self::Waiting { .. }, GridTrimEvent::Tick { has_hidden: true, .. }) => Effects::none(),
        }
    }
}

fn is_tab_visible(host: &dyn TerminalSurfaceHost, active_ws: Option<&TerminalWorkspace>, tab_id: &str, pkey: &str) -> bool {
    let Some(ws) = active_ws else { return false };
    if host.is_story_stage() {
        let shown = ws.active.as_deref().or_else(|| ws.tabs.first().map(|t| t.id.as_str()));
        return shown == Some(tab_id);
    }
    ws.tabs.iter().any(|t| t.id == tab_id) && host.side_tab_visible(pkey)
}

/// Zero-allocation per-frame check that evicts hidden tabs' `GRID_ROWS` caches after
/// [`HIDDEN_GRID_TRIM_DELAY`] seconds while keeping active visible terminal tabs 100% warm.
pub(crate) fn poll_hidden_grid_trim(host: &mut dyn TerminalSurfaceHost, now: f64) {
    if !grid::has_cached_rows() {
        if host.terminal().grid_trim != GridTrim::Clean {
            drop(host.terminal_mut().grid_trim.step(GridTrimEvent::Cleared));
        }
        return;
    }
    let active_key = ops::active_terminal_workspace_key(host);
    let has_hidden = {
        let active_ws = active_key.as_deref().and_then(|k| host.terminal().workspaces.get(k));
        grid::any_hidden_rows(|tab_id, pkey| is_tab_visible(host, active_ws, tab_id, pkey))
    };
    match (host.terminal().grid_trim, has_hidden) {
        (GridTrim::Clean, false) => return,
        (GridTrim::Waiting { trim_at }, true) if now < trim_at => return,
        _ => {}
    }
    let effects = host.terminal_mut().grid_trim.step(GridTrimEvent::Tick { has_hidden, now });
    for effect in effects {
        match effect {
            GridTrimEffect::TrimHidden => {
                let active_ws = active_key.as_deref().and_then(|k| host.terminal().workspaces.get(k));
                let _ = grid::trim_hidden_rows_with_key(|tab_id, pkey| is_tab_visible(host, active_ws, tab_id, pkey));
            }
        }
    }
}

impl TerminalPane {
    /// Drops cached `GRID_ROWS` for every tab where `is_visible(tab_id)` returns `false`,
    /// keeping active visible terminal tabs 100% warm. Returns the number of evicted tabs.
    pub fn trim_hidden(&mut self, is_visible: impl Fn(&str) -> bool) -> usize {
        drop(self.grid_trim.step(GridTrimEvent::Cleared));
        grid::trim_hidden_rows(is_visible)
    }

    /// Rest/idle hook: drops cached `GRID_ROWS` for all hidden tabs, keeping only the active tab
    /// of the most recently used workspace warm (or clearing all when no workspace is open).
    pub fn clear_idle(&mut self) -> usize {
        let keep = self.lru_order.last().and_then(|wk| {
            let ws = self.workspaces.get(wk)?;
            ws.active.as_deref().or_else(|| ws.tabs.first().map(|t| t.id.as_str()))
        });
        drop(self.grid_trim.step(GridTrimEvent::Cleared));
        grid::clear_idle_rows(keep)
    }

    /// Host-aware rest hook: drops cached `GRID_ROWS` for every tab not currently visible in a
    /// side/split/bottom pane, keeping visible terminal tabs 100% warm.
    pub fn trim_hidden_for_host(host: &mut dyn TerminalSurfaceHost) -> usize {
        drop(host.terminal_mut().grid_trim.step(GridTrimEvent::Cleared));
        let active_key = ops::active_terminal_workspace_key(host);
        let active_ws = active_key.as_deref().and_then(|k| host.terminal().workspaces.get(k));
        grid::trim_hidden_rows_with_key(|tab_id, pkey| is_tab_visible(host, active_ws, tab_id, pkey))
    }

    /// Approximate total heap bytes retained across live terminal sessions, unhydrated `stored`
    /// workspace metadata, `persist::CACHE`, and thread-local `GRID_ROWS` caches.
    pub fn estimated_bytes(&self) -> usize {
        let mut total = self
            .workspaces
            .capacity()
            .saturating_mul(std::mem::size_of::<(String, TerminalWorkspace)>() + 8);
        for (wk, ws) in &self.workspaces {
            total = total
                .saturating_add(wk.capacity())
                .saturating_add(ws.directory.capacity())
                .saturating_add(ws.active.as_ref().map_or(0, String::capacity))
                .saturating_add(ws.failure.as_ref().map_or(0, String::capacity))
                .saturating_add(ws.tabs.capacity().saturating_mul(std::mem::size_of::<TerminalTab>()));
            for tab in &ws.tabs {
                total = total
                    .saturating_add(tab.id.capacity())
                    .saturating_add(tab.title.capacity())
                    .saturating_add(tab.cwd.capacity())
                    .saturating_add(tab.preedit.as_ref().map_or(0, |p| p.text.capacity()))
                    .saturating_add(tab.find.as_ref().map_or(0, |f| f.text.capacity()))
                    .saturating_add(tab.session.estimated_bytes());
            }
        }

        total = total.saturating_add(
            self.stored
                .capacity()
                .saturating_mul(std::mem::size_of::<(String, persist::StoredWorkspace)>() + 8),
        );
        for (wk, sw) in &self.stored {
            total = total
                .saturating_add(wk.capacity())
                .saturating_add(sw.estimated_bytes());
        }

        total = total.saturating_add(self.lru_order.capacity().saturating_mul(std::mem::size_of::<String>()));
        for k in &self.lru_order {
            total = total.saturating_add(k.capacity());
        }

        if let Ok(shells) = self.server_shells.try_borrow() {
            total = total.saturating_add(
                shells
                    .capacity()
                    .saturating_mul(std::mem::size_of::<(String, Option<String>)>() + 8),
            );
            for (k, v) in shells.iter() {
                total = total
                    .saturating_add(k.capacity())
                    .saturating_add(v.as_ref().map_or(0, String::capacity));
            }
        }

        total
            .saturating_add(persist::cache_estimated_bytes())
            .saturating_add(grid::grid_rows_estimated_bytes())
    }
}
