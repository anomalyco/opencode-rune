//! Export-time heap byte attribution for desktop stores and rewind recording
//! (`app.diag.rewind`, `app.restore`, `app.catalog`, `app.switcher`, `app.mentions`,
//! `app.search`, `app.add_menu`, `app.subagents.shells`, and `app.panels.side`).
//!
//! - Runs strictly on demand inside [`super::collect`] without touching `Tracked` cells.
//! - Reuses the parent `seen_bytes` pointer set so shared `Arc<str>` / `Arc<ModelRef>` /
//!   `Arc<[u8]>` handles never double-count against `app.sessions`, `app.projects`, `app.inbox`,
//!   `app.model.user_files`, `app.media.ref_bytes`, or `app.transcripts`.
//! - Emits `"app.diag.rewind"` only when the capture's own `memory_breakdown()` does not already
//!   report a positive `"rune.runtime.rewind"` gauge, keeping live and frozen exports consistent
//!   and preventing double-counting once upstream Rune adds a native rewind gauge.

use std::collections::HashSet;

use opencode_kit::model::{JobInfo, JobKind, JobLoadPhase, JobStatus, JobTracker};
use rune::Tracked;

use super::{sat_sum, session_heap_bytes, string_set_bytes, table_bytes, vec_bytes};
use crate::App;

/// Appends disjoint, non-zero byte rows for unattributed desktop stores and rewind recording.
pub(super) fn collect(
    app: &App,
    has_rune_rewind: bool,
    seen_bytes: &mut HashSet<usize>,
    push: &mut impl FnMut(&'static str, usize),
) {
    if !has_rune_rewind {
        push("app.diag.rewind", Tracked::untracked(&app.diag.glitch).estimated_bytes());
    }
    if let Some(restore) = app.kernel.slots.try_untracked(&crate::restore::RESTORE) {
        push("app.restore", restore.estimated_bytes_dedup(seen_bytes));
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
    if let Some(shells) = app.kernel.slots.try_untracked(&crate::subagents::SHELLS) {
        push("app.subagents.shells", shells_bytes(shells));
    }
    if let Some(side) = app.kernel.slots.try_untracked(&crate::panels::SIDE) {
        push("app.panels.side", side_panel_bytes(side));
    }
}

fn opt_cap(s: Option<&String>) -> usize {
    s.map_or(0, String::capacity)
}

fn shell_bytes(sh: &crate::subagents::Shell) -> usize {
    sh.id
        .capacity()
        .saturating_add(sh.session.capacity())
        .saturating_add(sh.call.capacity())
        .saturating_add(sh.command.capacity())
        .saturating_add(sh.directory.capacity())
}

fn job_info_bytes(j: &JobInfo) -> usize {
    let status = match &j.status {
        JobStatus::Unknown(s) => s.capacity(),
        _ => 0,
    };
    let kind = match &j.kind {
        JobKind::Shell { shell_id, command } => shell_id.capacity().saturating_add(command.capacity()),
        JobKind::Subagent { child_session_id, agent, description } => {
            child_session_id.capacity().saturating_add(agent.capacity()).saturating_add(description.capacity())
        }
        JobKind::Image { path, model } => path.capacity().saturating_add(model.capacity()),
        JobKind::Video { path } => path.capacity(),
        JobKind::CodeMode => 0,
        JobKind::Unknown { kind } => kind.capacity(),
    };
    j.id.capacity()
        .saturating_add(j.session_id.capacity())
        .saturating_add(opt_cap(j.title.as_ref()))
        .saturating_add(status)
        .saturating_add(kind)
}

fn shells_bytes(shells: &crate::subagents::Shells) -> usize {
    use crate::subagents::activity::Panel;
    let running = shells.running();
    let mut total = shells
        .follow
        .heap_bytes()
        .saturating_add(shells.running_capacity().saturating_mul(size_of::<crate::subagents::Shell>()))
        .saturating_add(sat_sum(running.iter().map(shell_bytes)))
        .saturating_add(shells.activity.stopping.len().saturating_mul(size_of::<(String, u64)>()))
        .saturating_add(sat_sum(shells.activity.stopping.keys().map(String::capacity)))
        .saturating_add(shells.activity.armed.as_ref().map_or(0, |(k, _)| k.capacity()));
    match &shells.activity.panel {
        Panel::Shell { shell, tail, .. } => {
            total = total.saturating_add(shell_bytes(shell)).saturating_add(tail.text().output.capacity());
        }
        Panel::Script { script, code, .. } => {
            total = total
                .saturating_add(script.id.capacity())
                .saturating_add(script.session.capacity())
                .saturating_add(script.label.capacity())
                .saturating_add(code.capacity());
        }
        Panel::Closed | Panel::List => {}
    }
    for (scope, tracker) in &shells.jobs {
        total = total.saturating_add(size_of::<(String, JobTracker)>()).saturating_add(scope.capacity());
        for job in tracker.running() {
            total = total.saturating_add(size_of::<(String, JobInfo)>()).saturating_add(job_info_bytes(job));
        }
        if let JobLoadPhase::Loading { session, updates, .. } = tracker.phase() {
            total = total
                .saturating_add(session.capacity())
                .saturating_add(updates.len().saturating_mul(size_of::<(String, JobInfo)>()))
                .saturating_add(sat_sum(updates.iter().map(|(k, j)| k.capacity().saturating_add(job_info_bytes(j)))));
        }
    }
    total
}

fn compact_drag_bytes(drag: &crate::panels::width::CompactDrag) -> usize {
    use crate::panels::width::CompactDrag;
    match drag {
        CompactDrag::Idle => 0,
        CompactDrag::Armed { session_id, panel_key } | CompactDrag::Promoted { session_id, panel_key } => {
            session_id.capacity().saturating_add(panel_key.capacity())
        }
    }
}

fn side_panel_bytes(side: &crate::panels::SideState) -> usize {
    use crate::panels::{EmptySpan, SessionPane, SessionSideState, SideMenu};
    let mut total = table_bytes::<String, SessionSideState>(side.sessions.capacity())
        .saturating_add(string_set_bytes(&side.shared_mounted))
        .saturating_add(vec_bytes(&side.adding))
        .saturating_add(table_bytes::<SessionPane, String>(side.chosen_new_tab.capacity()))
        .saturating_add(sat_sum(side.chosen_new_tab.values().map(String::capacity)))
        .saturating_add(table_bytes::<(String, String), ()>(side.compact.active.capacity()))
        .saturating_add(sat_sum(side.compact.active.iter().map(|(s, k)| s.capacity().saturating_add(k.capacity()))))
        .saturating_add(compact_drag_bytes(&side.compact.bottom_drag))
        .saturating_add(compact_drag_bytes(&side.compact.chat_drag));
    if let EmptySpan::Within { session } = &side.empty_span {
        total = total.saturating_add(session.capacity());
    }
    if let SideMenu::Tab { key, .. } = &side.menu {
        total = total.saturating_add(key.capacity());
    }
    for e in &side.adding {
        total = total
            .saturating_add(e.id.capacity())
            .saturating_add(e.session_id.capacity())
            .saturating_add(opt_cap(e.over.as_ref()));
    }
    for (sid, st) in &side.sessions {
        let tabs = &st.tab_state.tabs;
        total = total
            .saturating_add(sid.capacity())
            .saturating_add(opt_cap(st.tab_state.preview.as_ref()))
            .saturating_add(opt_cap(tabs.active.as_ref()))
            .saturating_add(vec_bytes(&tabs.all))
            .saturating_add(sat_sum(tabs.all.iter().map(String::capacity)))
            .saturating_add(table_bytes::<String, SessionPane>(tabs.panes.capacity()))
            .saturating_add(sat_sum(tabs.panes.keys().map(String::capacity)))
            .saturating_add(table_bytes::<SessionPane, String>(tabs.selected.capacity()))
            .saturating_add(sat_sum(tabs.selected.values().map(String::capacity)))
            .saturating_add(vec_bytes(&st.closed));
        for c in &st.closed {
            total = total
                .saturating_add(c.key.capacity())
                .saturating_add(c.title.capacity())
                .saturating_add(opt_cap(c.icon_name.as_ref()))
                .saturating_add(opt_cap(c.file.as_ref()))
                .saturating_add(opt_cap(c.detail.as_ref()))
                .saturating_add(opt_cap(c.data.as_ref()));
        }
    }
    total
}
