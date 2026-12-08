//! The status line holds what it shows. A run's activity can change and change back within a few
//! milliseconds: a step opens on a thought summary that arrives whole and closes at once, then a
//! call starts, so Thinking stood between two Workings for 3–30 ms. In two days of real runs the
//! line turned and turned back within half a second about 20 times an hour. So the active
//! session's line shows a new activity only once it has read steady for [`STATUS_SETTLE`], and
//! keeps what it shows for at least [`STATUS_DWELL`]; a change that turns back before then never
//! shows. Words the same as those shown (Working while a script runs) change nothing.
//!
//! What the user must act on, the host's own words and a retry show at once: a wait on the
//! user, `Preparing`, `Retrying`, and Thinking where it stands apart as its own row, which the
//! timeline draws without asking this line.

use crate::knobs::{STATUS_DWELL, STATUS_SETTLE, secs};
use crate::run_state::LiveActivity;

/// The active session's status line as it shows, with the activity waiting to.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Steady(Option<Track>);

#[derive(Clone, Debug, PartialEq)]
struct Track {
    session: String,
    shown: LiveActivity,
    /// When `shown` first showed, on the app clock.
    since: f64,
    /// The activity the run reads as now, and since when, while it waits to show.
    next: Option<(LiveActivity, f64)>,
}

/// How long a new activity waits, and how long a shown one stays, in seconds.
#[derive(Clone, Copy)]
pub struct Timing {
    pub settle: f64,
    pub dwell: f64,
}

impl Timing {
    pub fn of(k: &rune_knobs::Knobs) -> Timing {
        Timing { settle: secs(k, &STATUS_SETTLE), dwell: secs(k, &STATUS_DWELL) }
    }
}

fn same(a: LiveActivity, b: LiveActivity) -> bool {
    a == b || a.words() == b.words()
}

fn urgent(a: LiveActivity, separate: bool) -> bool {
    matches!(a, LiveActivity::WaitingUser(_) | LiveActivity::Preparing(_) | LiveActivity::Retrying) || (separate && a == LiveActivity::Thinking)
}

impl Steady {
    /// What `session`'s line shows while its run reads as `raw`: the activity it shows while
    /// `raw` waits its turn, else `raw`.
    pub fn read(&self, session: &str, raw: LiveActivity) -> LiveActivity {
        match &self.0 {
            Some(t) if t.session == session && t.next.is_some_and(|(n, _)| same(n, raw)) => t.shown,
            _ => raw,
        }
    }

    /// The line after seeing the active session's run read as `seen` at `now` (`None`: no live
    /// run), or `None` when nothing changes. `separate`: thoughts stand apart as their own row.
    pub fn step(&self, seen: Option<(&str, LiveActivity)>, now: f64, timing: Timing, separate: bool) -> Option<Steady> {
        let Some((session, raw)) = seen else { return self.0.is_some().then(Steady::default) };
        let fresh = |shown| Some(Steady(Some(Track { session: session.to_owned(), shown, since: now, next: None })));
        let Some(t) = self.0.as_ref().filter(|t| t.session == session) else { return fresh(raw) };
        if same(t.shown, raw) {
            let next = Track { shown: raw, next: None, ..t.clone() };
            return (next != *t).then_some(Steady(Some(next)));
        }
        if urgent(raw, separate) || urgent(t.shown, separate) {
            return fresh(raw);
        }
        let first = match t.next {
            Some((n, at)) if same(n, raw) => at,
            _ => now,
        };
        if now + 1e-6 >= due(t.since, first, timing) {
            return fresh(raw);
        }
        let next = Track { next: Some((raw, first)), ..t.clone() };
        (next != *t).then_some(Steady(Some(next)))
    }

    /// When the activity waiting to show may, on the app clock.
    pub fn due(&self, timing: Timing) -> Option<f64> {
        let t = self.0.as_ref()?;
        t.next.map(|(_, first)| due(t.since, first, timing))
    }
}

fn due(since: f64, first: f64, timing: Timing) -> f64 {
    (first + timing.settle).max(since + timing.dwell)
}
