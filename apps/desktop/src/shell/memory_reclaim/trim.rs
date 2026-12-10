//! Active, maintenance, and full-rest trim helpers for `ReviewPane`, `FilesPane`, `TurnDiffs`, and
//! `session-view` TLS caches, factored out of `maintenance.rs` to stay well under file-size caps.

use std::collections::HashSet;

use rune::Tracked;

use super::maintenance::SweepMode;
use crate::{App, Route, Source};

/// Cooling window (`30 s`, matching one active sweep interval) before `SweepMode::Active` releases
/// the active session's heavy Review diffs while Review is closed.
const CLOSED_REVIEW_COOL_SECS: f64 = 30.0;

/// Explicit state machine gating active-session heavy-diff release on closed-panel `Active` sweeps
/// (`Maintenance` and `FullRest` release immediately whenever Review is closed).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) enum ClosedReviewState {
    #[default]
    Open,
    Cooling { since: f64, seq: u64 },
    Cooled { seq: u64 },
}

#[derive(Clone, Copy, Debug)]
enum ClosedReviewEvent {
    Visible,
    Sweep { now: f64, mode: SweepMode, seq: u64 },
}

fn step_closed_review(state: &mut ClosedReviewState, event: ClosedReviewEvent) -> bool {
    match (*state, event) {
        (_, ClosedReviewEvent::Visible) => {
            *state = ClosedReviewState::Open;
            false
        }
        (_, ClosedReviewEvent::Sweep { mode: SweepMode::Maintenance | SweepMode::FullRest, seq, .. }) => {
            *state = ClosedReviewState::Cooled { seq };
            true
        }
        (ClosedReviewState::Open, ClosedReviewEvent::Sweep { now, mode: SweepMode::Active, seq }) => {
            *state = ClosedReviewState::Cooling { since: now, seq };
            false
        }
        (
            ClosedReviewState::Cooling { since, seq: prev_seq },
            ClosedReviewEvent::Sweep { now, mode: SweepMode::Active, seq },
        ) => {
            if seq != prev_seq {
                *state = ClosedReviewState::Cooling { since: now, seq };
                false
            } else if now - since + 1e-6 >= CLOSED_REVIEW_COOL_SECS {
                *state = ClosedReviewState::Cooled { seq };
                true
            } else {
                false
            }
        }
        (
            ClosedReviewState::Cooled { seq: prev_seq },
            ClosedReviewEvent::Sweep { now, mode: SweepMode::Active, seq },
        ) => {
            if seq != prev_seq {
                *state = ClosedReviewState::Cooling { since: now, seq };
                false
            } else {
                true
            }
        }
    }
}

/// Result of the untracked pre-check and cooling step for `prune_review`.
#[derive(Clone, Copy, Debug)]
pub(super) struct ReviewSweepPlan {
    pub(super) check: bool,
    pub(super) review_shown: bool,
    pub(super) release_active: bool,
}

/// Review-specific visibility: true when the built-in Review tab is open in any pane, narrow
/// Changes (or its More drawer view) is shown, or any currently visible plugin surface renders
/// `ui.diffView` over a session `DiffDocument`.
fn review_visible(s: &App) -> bool {
    s.side_tab_visible(crate::review::REVIEW_KEY)
        || (s.side_open() && s.is_review_active())
        || (s.narrow()
            && (s.narrow_view().starts_with("review")
                || Tracked::untracked(&s.layout)
                    .narrow
                    .more
                    .drawn_view()
                    .is_some_and(|v| v.starts_with("review"))))
        || crate::plugin_host::native::diff::has_visible_diff_view(s)
}

fn active_session_and_dir(s: &App) -> (Option<String>, Option<String>) {
    let active_session = match Tracked::untracked(&s.route) {
        Route::Session { id, .. } => Some(id.clone()),
        _ => None,
    };
    let active_dir = active_session.as_deref().and_then(|sid| {
        Tracked::untracked(&s.sessions)
            .iter()
            .find(|sess| sess.id == sid && !sess.directory.is_empty())
            .map(|sess| sess.directory.clone())
            .or_else(|| {
                Tracked::untracked(&s.tabs)
                    .iter()
                    .find(|t| !t.is_draft() && t.id == sid && !t.directory.is_empty())
                    .map(|t| t.directory.clone())
            })
    });
    (active_session, active_dir)
}

/// Fast untracked gate and closed-panel cooling step before `collect_all_kept` / `prune_review`:
/// skips cross-server walks when closed windows are already clean (0 active heavy diffs + at most
/// 1 compact `<= 512 KiB` snapshot).
pub(super) fn review_sweep_plan(s: &mut App, mode: SweepMode) -> ReviewSweepPlan {
    let Some((true, seq)) = s
        .kernel
        .slots
        .try_untracked(&crate::review::REVIEW)
        .map(|r| (r.has_retained_state(), r.activity_seq()))
    else {
        return ReviewSweepPlan { check: false, review_shown: false, release_active: false };
    };
    let review_shown = review_visible(s);
    let now = *Tracked::untracked(&s.clock);
    let prev = s
        .kernel
        .slots
        .try_untracked(&super::SWEEP)
        .map_or(ClosedReviewState::Open, |sl| sl.closed_review.get());
    let mut next = prev;
    let ev = if review_shown {
        ClosedReviewEvent::Visible
    } else {
        ClosedReviewEvent::Sweep { now, mode, seq }
    };
    let release_active = step_closed_review(&mut next, ev);
    if next != prev {
        if let Some(sl) = s.kernel.slots.try_untracked(&super::SWEEP) {
            sl.closed_review.set(next);
        } else {
            s.kernel.slots.get_or_default(&super::SWEEP).closed_review.set(next);
        }
    }
    let check = match mode {
        SweepMode::Maintenance | SweepMode::FullRest => true,
        SweepMode::Active if !review_shown => {
            let (sid, dir) = active_session_and_dir(s);
            s.kernel.slots.try_untracked(&crate::review::REVIEW).is_some_and(|r| {
                r.has_active_closed_prunable(sid.as_deref(), dir.as_deref(), release_active)
            })
        }
        SweepMode::Active => false,
    };
    ReviewSweepPlan { check, review_shown, release_active }
}

/// Removes evicted review sessions and runs `review.prune_cache` + `review.trim_maintenance` on
/// `FullRest`, stale sessions (`!review_gone.is_empty()`), `Maintenance`, or closed-panel 30 s
/// `Active` sweeps when prunable state exists (checked untracked first so clean windows skip
/// bumping `REVIEW`).
pub(super) fn prune_review(
    s: &mut App,
    review_gone: &[String],
    kept_ids: &HashSet<String>,
    keep_dirs: &HashSet<String>,
    mode: SweepMode,
    plan: ReviewSweepPlan,
) {
    let has_state = s
        .kernel
        .slots
        .try_untracked(&crate::review::REVIEW)
        .is_some_and(crate::review::ReviewPane::has_retained_state);
    if !has_state && review_gone.is_empty() {
        return;
    }
    let force = mode == SweepMode::FullRest || !review_gone.is_empty();
    let review_shown = plan.review_shown;
    let release_active = !review_shown && plan.release_active;
    let active_closed = mode == SweepMode::Active && !review_shown;
    if !force && mode != SweepMode::Maintenance && !active_closed {
        return;
    }
    let (active_session, active_dir) = active_session_and_dir(s);
    let trim_inactive = matches!(mode, SweepMode::Maintenance | SweepMode::FullRest) || active_closed;
    let shown_refs: HashSet<&str> = kept_ids.iter().map(String::as_str).collect();
    if !force
        && !s.kernel.slots.try_untracked(&crate::review::REVIEW).is_some_and(|r| {
            r.has_prunable_cache(&shown_refs, keep_dirs)
                || (trim_inactive
                    && r.has_prunable_maintenance(
                        &shown_refs,
                        active_session.as_deref(),
                        active_dir.as_deref(),
                        review_shown,
                        release_active,
                    ))
        })
    {
        return;
    }
    let review = s.kernel.slots.get_mut(&crate::review::REVIEW);
    for id in review_gone {
        review.remove_session(id);
    }
    review.prune_cache(&shown_refs, keep_dirs);
    if trim_inactive {
        review.trim_maintenance(
            &shown_refs,
            active_session.as_deref(),
            active_dir.as_deref(),
            review_shown,
            release_active,
        );
    }
}

/// Sweeps hidden `FilesPane` caches using a fast untracked pre-check so clean windows never bump
/// `FILES` or allocate.
pub(super) fn prune_files(s: &mut App, mode: SweepMode) {
    let files_mode = match mode {
        SweepMode::Active => crate::files::FilesSweepMode::ActiveClosed,
        SweepMode::Maintenance => crate::files::FilesSweepMode::Maintenance,
        SweepMode::FullRest => crate::files::FilesSweepMode::FullRest,
    };
    let should_sweep = match s.kernel.slots.try_untracked(&crate::files::FILES) {
        Some(pane) if !pane.sessions.is_empty() => {
            let files_visible = s.files_visible();
            let active_sid = match Tracked::untracked(&s.route) {
                Route::Session { id, .. } => Some(id.as_str()),
                _ => None,
            };
            let is_live = matches!(*Tracked::untracked(&s.source), Source::Live { .. });
            pane.has_prunable_files(files_mode, files_visible, active_sid, is_live)
        }
        _ => {
            if crate::files::markdown::has_trimmable_cache() {
                crate::files::markdown::rest_trim_cache();
            }
            false
        }
    };
    if should_sweep {
        let _ = crate::files::sweep_files(s, files_mode);
    }
}

/// Trims cold `TurnDiffs` entries after an untracked `has_trimmable` pre-check so clean windows
/// never bump `Tracked<TurnDiffs>`.
pub(super) fn trim_turn_diffs(s: &mut App, mode: SweepMode) {
    let full_rest = mode == SweepMode::FullRest;
    let active_sid = match Tracked::untracked(&s.route) {
        Route::Session { id, .. } => Some(id.as_str()),
        _ => None,
    };
    if Tracked::untracked(&s.turn_diffs).has_trimmable(active_sid, full_rest) {
        let active_owned = active_sid.map(str::to_owned);
        s.turn_diffs.trim_cold(active_owned.as_deref(), full_rest);
    }
}

/// Active 30-second UI-thread TLS trim: retains `session-view` timeline caches and execute-code
/// `VIEWABLE` sets against all open tabs, kept sessions, and sibling windows (preserving 0 ms tab
/// switches and keeping visible active tool diffs warm).
pub(super) fn trim_session_view_tls_active(s: &App, kept_ids: &HashSet<String>) {
    let win_id = &Tracked::untracked(&s.window).id;
    if crate::windows::any_other_window_unreported(win_id) {
        return;
    }
    let mut kept_open: Vec<String> = kept_ids.iter().cloned().collect();
    for t in Tracked::untracked(&s.tabs) {
        if !t.is_draft() {
            kept_open.push(t.id.clone());
        }
    }
    if let Route::Session { id, .. } = Tracked::untracked(&s.route) {
        kept_open.push(id.clone());
    }
    if let Some(o) = Tracked::untracked(&s.opening) {
        kept_open.push(o.id.clone());
        if let Route::Session { id, .. } = &o.from {
            kept_open.push(id.clone());
        }
    }
    kept_open.extend(Tracked::untracked(&s.running).iter().cloned());
    kept_open.extend(crate::windows::other_windows_all_shown(win_id));
    kept_open.sort_unstable();
    kept_open.dedup();
    let kept_open_refs: Vec<&str> = kept_open.iter().map(String::as_str).collect();
    session_view::trim_caches_active(&kept_open_refs);
}
