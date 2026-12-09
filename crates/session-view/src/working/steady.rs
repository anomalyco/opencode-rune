//! Explicit hysteresis and dwell state machine for the active session's status line.
//!
//! A live multi-tool turn can cycle rapidly across transient states: a 15 ms empty thought before a
//! tool call, a 180–250 ms `git status` or `ls`, or a 300 ms inter-step wait for the model's first
//! token. Without promotion hysteresis and post-spin dwell, the status drum spins back and forth
//! faster than its own 360 ms roll spring can settle.
//!
//! - **Promotion debounce (`STATUS_SETTLE`, 450 ms; `1.4x` when demoting to generic `Working`):**
//!   non-urgent candidates must persist for the debounce window before spinning the status word
//!   (`630 ms` before dropping a specific `Thinking` / `Waiting for shell` / `Waiting for subagent`
//!   label back to generic inter-step `Working`). `A -> B -> A` inside the window cancels `B`
//!   cleanly with zero spin.
//! - **Minimum post-spin dwell (`STATUS_DWELL`, 900 ms):** once a visible non-urgent spin occurs
//!   (`Origin::Spun`), that label holds for at least `STATUS_DWELL` before another non-urgent spin
//!   can fire. Initial session mount (`Origin::Initial`) carries zero dwell debt.
//! - **Zero-delay urgent bypass:** `WaitingUser` (`Waiting for approval`, `Waiting for answer`),
//!   `Preparing`, `Retrying`, and `separate` `Thinking` switch immediately (`0 ms`). Leaving an
//!   urgent state drops immediately (`0 ms`) to calm `Working` (or post-turn `WaitingSubagents`),
//!   gating any subsequent non-urgent promotion behind `STATUS_SETTLE` + `STATUS_DWELL`.
//! - **Grouped `Thinking` release (`RELEASE_SETTLE`, 80 ms):** when a grouped thought settles onto
//!   its own visible `Thought` row during an active turn (`!thought_folded && !subagents_awaited`),
//!   `Thinking <heading>` steps down to calm `Working` after an 80 ms micro-grace (avoiding both
//!   duplicate headings and 20 ms `tool.called` -> `permission.asked` double-spins).

use crate::knobs::{STATUS_DWELL, STATUS_SETTLE, secs};
use crate::run_state::LiveActivity;

/// Micro-grace (seconds) before dropping grouped `Thinking` to `Working` when its thought settled
/// onto a visible `Thought` row mid-turn, absorbing sub-80 ms `tool.called -> permission.asked` gaps.
const RELEASE_SETTLE: f64 = 0.08;
/// Multiplier on `timing.settle` when demoting from a specific active label (`Thinking`,
/// `WaitingShell`, `WaitingSubagents`) back to generic fallback `Working`, absorbing 400-600 ms
/// inter-step TTFT / quick-tool gaps on ultra-fast models without spinning `Thinking -> Working -> Thinking`.
const WORKING_DEMOTE_FACTOR: f64 = 1.4;

/// What the status line currently displays, making illegal `(non-Thinking, Some(heading))` states
/// unrepresentable.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Shown {
    Thinking {
        heading: Option<String>,
        /// App-clock timestamp when `heading` (`Some`) was adopted, gating rapid heading-to-heading flips.
        heading_since: Option<f64>,
        /// Wake deadline when a newer heading arrived while the current heading was still dwelling.
        next_heading_at: Option<f64>,
    },
    Other(LiveActivity),
}

impl Shown {
    pub fn activity(&self) -> LiveActivity {
        match self {
            Shown::Thinking { .. } => LiveActivity::Thinking,
            Shown::Other(a) => *a,
        }
    }

    pub fn heading(&self) -> Option<&str> {
        match self {
            Shown::Thinking { heading, .. } => heading.as_deref(),
            Shown::Other(_) => None,
        }
    }

    fn heading_due(&self) -> Option<f64> {
        match self {
            Shown::Thinking { next_heading_at, .. } => *next_heading_at,
            Shown::Other(_) => None,
        }
    }

    fn new(activity: LiveActivity, heading: Option<String>, now: f64) -> Self {
        if activity == LiveActivity::Thinking {
            let heading_since = heading.as_ref().map(|_| now);
            Shown::Thinking { heading, heading_since, next_heading_at: None }
        } else {
            Shown::Other(activity)
        }
    }

    fn without_next_heading(self) -> Self {
        match self {
            Shown::Thinking { heading, heading_since, .. } => {
                Shown::Thinking { heading, heading_since, next_heading_at: None }
            }
            other => other,
        }
    }

    fn update_thinking(self, seen: Option<String>, now: f64, settle: f64) -> (Self, bool) {
        let Shown::Thinking { heading: old, heading_since, .. } = self else {
            return (self, false);
        };
        let Some(seen) = seen else {
            return (Shown::Thinking { heading: old, heading_since, next_heading_at: None }, false);
        };
        if old.as_deref() == Some(seen.as_str()) {
            return (Shown::Thinking { heading: old, heading_since, next_heading_at: None }, false);
        }
        if old.is_none() {
            return (Shown::Thinking { heading: Some(seen), heading_since: Some(now), next_heading_at: None }, true);
        }
        let ready = heading_since.map_or(now, |at| at + settle);
        if now + 1e-6 >= ready {
            (Shown::Thinking { heading: Some(seen), heading_since: Some(now), next_heading_at: None }, true)
        } else {
            (Shown::Thinking { heading: old, heading_since, next_heading_at: Some(ready) }, false)
        }
    }
}

/// How the currently shown activity entered the status slot.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Origin {
    /// Initial session mount, urgent state, or hidden under `separate` `Thinking` (no spin debt).
    Initial,
    /// Entered via a visible non-urgent drum spin at `at` on the app clock.
    Spun { at: f64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GateKind {
    Standard,
    ReleaseThought,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Candidate {
    pub activity: LiveActivity,
    pub first: f64,
    pub kind: GateKind,
}

/// Explicit state machine for the active session's steady status line.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) enum Steady {
    #[default]
    Idle,
    /// Showing `shown` with no replacement activity waiting.
    Showing {
        session: String,
        shown: Shown,
        origin: Origin,
    },
    /// Holding `shown` while `next` waits for promotion debounce and any active post-spin dwell.
    Settling {
        session: String,
        shown: Shown,
        origin: Origin,
        next: Candidate,
    },
}

/// Promotion debounce (`settle`) and post-spin hold (`dwell`), in seconds.
#[derive(Clone, Copy)]
pub(crate) struct Timing {
    pub settle: f64,
    pub dwell: f64,
}

impl Timing {
    pub fn of(k: &rune_knobs::Knobs) -> Timing {
        Timing { settle: secs(k, &STATUS_SETTLE), dwell: secs(k, &STATUS_DWELL) }
    }
}

pub(crate) enum Event<'a> {
    Seen {
        active: Option<(&'a str, LiveActivity)>,
        heading: Option<String>,
        now: f64,
        timing: Timing,
        separate: bool,
        thought_folded: bool,
        subagents_awaited: bool,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Effects {
    /// True when what the status line visibly shows (`(session, activity, heading)`) changed.
    pub changed: bool,
}

fn urgent(a: LiveActivity, separate: bool) -> bool {
    matches!(a, LiveActivity::WaitingUser(_) | LiveActivity::Preparing(_) | LiveActivity::Retrying)
        || (separate && a == LiveActivity::Thinking)
}

fn same(a: LiveActivity, b: LiveActivity) -> bool {
    a == b
        || (!matches!(a, LiveActivity::Retrying | LiveActivity::Preparing(_))
            && !matches!(b, LiveActivity::Retrying | LiveActivity::Preparing(_))
            && a.words() == b.words())
}

fn baseline_for(raw: LiveActivity) -> LiveActivity {
    if same(LiveActivity::Working, raw) { raw } else { LiveActivity::Working }
}

fn is_specific_activity(a: LiveActivity) -> bool {
    matches!(
        a,
        LiveActivity::Thinking | LiveActivity::WaitingShell | LiveActivity::WaitingSubagents { count: 1.. }
    )
}

fn candidate_due(shown: LiveActivity, origin: Origin, cand: Candidate, timing: Timing) -> f64 {
    match cand.kind {
        GateKind::ReleaseThought => cand.first + timing.settle.min(RELEASE_SETTLE),
        GateKind::Standard => {
            let settle = if is_specific_activity(shown) && same(cand.activity, LiveActivity::Working) {
                timing.settle * WORKING_DEMOTE_FACTOR
            } else {
                timing.settle
            };
            let settle_at = cand.first + settle;
            match origin {
                Origin::Initial => settle_at,
                Origin::Spun { at } => settle_at.max(at + timing.dwell),
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn step_via_baseline(
    session: String,
    raw: LiveActivity,
    seen_heading: Option<String>,
    now: f64,
    timing: Timing,
    subagents_awaited: bool,
    base_origin: Origin,
    cand_first: f64,
) -> Steady {
    let spun = Origin::Spun { at: now };
    if subagents_awaited {
        return Steady::Showing { session, shown: Shown::new(raw, seen_heading, now), origin: spun };
    }
    let base = baseline_for(raw);
    if same(base, raw) {
        return Steady::Showing { session, shown: Shown::Other(base), origin: base_origin };
    }
    let next = Candidate { activity: raw, first: cand_first, kind: GateKind::Standard };
    if now + 1e-6 >= candidate_due(base, base_origin, next, timing) {
        Steady::Showing { session, shown: Shown::new(raw, seen_heading, now), origin: spun }
    } else {
        Steady::Settling { session, shown: Shown::Other(base), origin: base_origin, next }
    }
}

pub(crate) fn step(state: &mut Steady, event: Event<'_>) -> Effects {
    let Event::Seen {
        active,
        heading: seen_heading,
        now,
        timing,
        separate,
        thought_folded,
        subagents_awaited,
    } = event;

    let Some((session, raw)) = active else {
        let changed = !matches!(state, Steady::Idle);
        *state = Steady::Idle;
        return Effects { changed };
    };

    let same_session = match state {
        Steady::Showing { session: s, .. } | Steady::Settling { session: s, .. } => s == session,
        Steady::Idle => false,
    };
    if !same_session {
        *state = Steady::Showing {
            session: session.to_owned(),
            shown: Shown::new(raw, seen_heading, now),
            origin: Origin::Initial,
        };
        return Effects { changed: true };
    }

    let prev = std::mem::take(state);
    let (session_owned, old_shown, origin, pending) = match prev {
        Steady::Showing { session, shown, origin } => (session, shown, origin, None),
        Steady::Settling { session, shown, origin, next } => (session, shown, origin, Some(next)),
        Steady::Idle => unreachable!(),
    };
    let old_activity = old_shown.activity();

    // 1. Urgent target (`Waiting for approval`, `Waiting for answer`, `Retrying`, `Preparing`,
    //    or separate `Thinking`): zero-delay immediate switch.
    if urgent(raw, separate) {
        let next_shown = Shown::new(raw, seen_heading, now);
        let changed = next_shown.activity() != old_activity || next_shown.heading() != old_shown.heading();
        *state = Steady::Showing { session: session_owned, shown: next_shown, origin: Origin::Initial };
        return Effects { changed };
    }

    // 2. Leaving an urgent state (`Waiting for approval` -> non-urgent `raw`): release urgent words
    //    immediately (`0 ms`) to calm `Working` (or post-turn `WaitingSubagents`), gating any new
    //    non-urgent promotion behind `settle` + `dwell`.
    if urgent(old_activity, separate) {
        let was_hidden = separate && old_activity == LiveActivity::Thinking;
        let base_origin = if was_hidden { Origin::Initial } else { Origin::Spun { at: now } };
        *state = step_via_baseline(session_owned, raw, seen_heading, now, timing, subagents_awaited, base_origin, now);
        return Effects { changed: true };
    }

    // 3. Same rendered status words (`A -> B -> A` cancellation, `Working <-> WaitingScript`, or
    //    ongoing `Thinking` with streaming headings).
    if same(old_activity, raw) {
        let (shown, heading_changed) = match old_shown {
            thinking @ Shown::Thinking { .. } => thinking.update_thinking(seen_heading, now, timing.settle),
            Shown::Other(_) => (Shown::Other(raw), false),
        };
        *state = Steady::Showing { session: session_owned, shown, origin };
        return Effects { changed: heading_changed };
    }

    // 4. Grouped `Thinking` whose thought settled onto its own visible `Thought` row:
    //    - Post-turn detached subagents (`subagents_awaited`): switch at once (`0 ms`).
    //    - Active turn (`!subagents_awaited`): step down to calm `Working` after `RELEASE_SETTLE`
    //      (`80 ms`) so duplicate headings clear promptly without double-spinning across `permission.asked`.
    if old_activity == LiveActivity::Thinking && !separate && !thought_folded {
        let first = match pending {
            Some(c) if c.kind == GateKind::ReleaseThought => c.first,
            _ => now,
        };
        let rel = Candidate { activity: baseline_for(raw), first, kind: GateKind::ReleaseThought };
        if subagents_awaited || now + 1e-6 >= candidate_due(old_activity, origin, rel, timing) {
            let spun = Origin::Spun { at: now };
            *state = step_via_baseline(session_owned, raw, seen_heading, now, timing, subagents_awaited, spun, first);
            return Effects { changed: true };
        }
        *state = Steady::Settling {
            session: session_owned,
            shown: old_shown.without_next_heading(),
            origin,
            next: rel,
        };
        return Effects { changed: false };
    }

    // 5. Standard non-urgent transition: require both promotion debounce (`timing.settle`) and any
    //    active post-spin dwell (`timing.dwell`).
    let first = match pending {
        Some(c) if c.kind == GateKind::Standard && same(c.activity, raw) => c.first,
        _ => now,
    };
    let cand = Candidate { activity: raw, first, kind: GateKind::Standard };
    if now + 1e-6 >= candidate_due(old_activity, origin, cand, timing) {
        *state = Steady::Showing {
            session: session_owned,
            shown: Shown::new(raw, seen_heading, now),
            origin: Origin::Spun { at: now },
        };
        Effects { changed: true }
    } else {
        *state = Steady::Settling {
            session: session_owned,
            shown: old_shown.without_next_heading(),
            origin,
            next: cand,
        };
        Effects { changed: false }
    }
}

impl Steady {
    /// Whether `self` is holding `Thinking` for `session` while `raw` transitions to a non-`Thinking`,
    /// non-urgent activity under grouped thinking (`!separate`).
    pub fn holds_thinking(&self, session: &str, raw: LiveActivity, separate: bool) -> bool {
        !separate
            && raw != LiveActivity::Thinking
            && !urgent(raw, separate)
            && matches!(
                self,
                Steady::Showing { session: s, shown: Shown::Thinking { .. }, .. }
                    | Steady::Settling { session: s, shown: Shown::Thinking { .. }, .. }
                    if s == session
            )
    }

    /// Reads the steady activity for `session` given current `raw`, matching [`step`]'s immediate
    /// bypasses even when queried before [`crate::working::sync`] runs.
    pub fn read(
        &self,
        session: &str,
        raw: LiveActivity,
        separate: bool,
        thought_folded: bool,
        subagents_awaited: bool,
    ) -> LiveActivity {
        let shown = match self {
            Steady::Showing { session: s, shown, .. } | Steady::Settling { session: s, shown, .. } if s == session => {
                shown.activity()
            }
            _ => return raw,
        };
        if same(shown, raw) || urgent(raw, separate) {
            return raw;
        }
        if urgent(shown, separate) {
            return if subagents_awaited { raw } else { baseline_for(raw) };
        }
        if shown == LiveActivity::Thinking && !separate && !thought_folded && subagents_awaited {
            return raw;
        }
        shown
    }

    /// Returns `Some(heading)` while `self` is actively displaying `Thinking` for `session`, or
    /// `None` when `self` is `Idle`, on another session, or showing a non-`Thinking` activity.
    pub fn thinking_heading(&self, session: &str) -> Option<Option<&str>> {
        match self {
            Steady::Showing { session: s, shown: Shown::Thinking { heading, .. }, .. }
            | Steady::Settling { session: s, shown: Shown::Thinking { heading, .. }, .. }
                if s == session =>
            {
                Some(heading.as_deref())
            }
            _ => None,
        }
    }

    /// Next app-clock wake deadline for a pending promotion or gated thought heading.
    pub fn due(&self, timing: Timing) -> Option<f64> {
        match self {
            Steady::Idle => None,
            Steady::Showing { shown, .. } => shown.heading_due(),
            Steady::Settling { shown, origin, next, .. } => {
                let gate = candidate_due(shown.activity(), *origin, *next, timing);
                Some(shown.heading_due().map_or(gate, |h| gate.min(h)))
            }
        }
    }
}