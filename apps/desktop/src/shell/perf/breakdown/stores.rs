//! Export-time heap byte attribution for desktop stores and rewind recording
//! (`app.diag.rewind`, `app.restore`, `app.catalog`, `app.switcher`, `app.mentions`,
//! `app.search`, and `app.add_menu`).
//!
//! - Runs strictly on demand inside [`super::collect`] without touching `Tracked` cells.
//! - Reuses the parent `seen_bytes` pointer set so shared `Arc<str>` / `Arc<ModelRef>` handles
//!   never double-count against `app.sessions`, `app.projects`, `app.inbox`, or `app.transcripts`.
//! - Emits `"app.diag.rewind"` only when `procwatch` does not already report a positive
//!   `"rune.runtime.rewind"` gauge, preventing double-counting once upstream Rune adds a native
//!   rewind gauge.

use std::collections::HashSet;

use rune::Tracked;

use super::session_heap_bytes;
use crate::App;

fn procwatch_reports_rewind() -> bool {
    #[cfg(not(target_arch = "wasm32"))]
    {
        procwatch::gauges()
            .into_iter()
            .any(|(name, bytes)| name == "rune.runtime.rewind" && bytes > 0)
    }
    #[cfg(target_arch = "wasm32")]
    {
        false
    }
}

/// Appends disjoint, non-zero byte rows for unattributed desktop stores and rewind recording.
pub(super) fn collect(
    app: &App,
    seen_bytes: &mut HashSet<usize>,
    push: &mut impl FnMut(&'static str, usize),
) {
    if !procwatch_reports_rewind() {
        push("app.diag.rewind", Tracked::untracked(&app.diag.glitch).estimated_bytes());
    }
    if let Some(restore) = app.kernel.slots.try_untracked(&crate::restore::RESTORE) {
        push("app.restore", restore.estimated_bytes());
    }
    if let Some(catalog) = app.kernel.slots.try_untracked(&crate::session_catalog::CATALOG) {
        push("app.catalog", catalog.estimated_bytes());
    }
    if let Some(switcher) = app.kernel.slots.try_untracked(&crate::switcher::SWITCHER) {
        push("app.switcher", switcher.estimated_bytes(seen_bytes, session_heap_bytes));
    }
    push("app.mentions", crate::mentions::estimated_bytes(app, seen_bytes, session_heap_bytes));
    let search = crate::home_search::estimated_bytes(app, seen_bytes, session_heap_bytes)
        .saturating_add(crate::fulltext::estimated_bytes(app, seen_bytes, session_heap_bytes));
    push("app.search", search);
    if let Some(add_menu) = app.kernel.slots.try_untracked(&crate::add_menu::ADD_MENU) {
        push("app.add_menu", add_menu.estimated_bytes());
    }
}
