//! The capsule's settled counts: what the pill shows, held briefly against the rapid
//! back-to-back shells and scripts of a live turn, so its width and the timeline's pill lane
//! never flicker with every shell that exits. A running turn that starts and ends shells every
//! few hundred ms used to shrink and grow the pill on every event, and a split second at zero
//! unmounted it, dropping the whole timeline by the pill lane and yanking it back.

use crate::shells::{Due, Shells};
use crate::{SubagentsHost, live_counts, subtree_running};

/// How long a count the capsule shows survives its drop while its session still runs. Long
/// enough to bridge the gap between back-to-back shells and scripts in one turn.
pub const CAPSULE_HOLD_SECS: f64 = 1.0;
/// The shorter hold once the session itself has gone idle, so a finished turn's pill leaves
/// its work behind promptly.
pub const CAPSULE_IDLE_HOLD_SECS: f64 = 0.35;

type Counts = (usize, usize, usize);

fn total(c: Counts) -> usize {
    c.0 + c.1 + c.2
}

/// The counts the capsule displays, and the drop each category is holding against.
#[derive(Default)]
pub(crate) struct CapsuleTrack {
    session: Option<String>,
    /// What the pill shows (the live counts, or the counts a hold keeps until it settles).
    counts: Counts,
    /// When each category's held drop settles, on the host clock (seconds), by category
    /// (subagents, scripts, shells). None while nothing is held.
    holds: [Option<f64>; 3],
    /// Whether the capsule showed before the current commit (its groups enter without a
    /// sub-wipe when it mounts).
    was_visible: bool,
    /// Bumped whenever the displayed counts or the capsule's visibility change, so the page
    /// region holding the pill rebuilds when a hold settles.
    version: u64,
    /// Adopt the next drop immediately (a manual Stop, the list closing), so an explicit
    /// action never waits out a hold.
    drop_now: bool,
}

impl CapsuleTrack {
    /// The session whose counts this tracks, if any.
    pub(super) fn session(&self) -> Option<&str> {
        self.session.as_deref()
    }

    /// The counts the capsule shows for session, when the steady state is its.
    pub(crate) fn shown(&self, session: &str) -> Option<Counts> {
        (self.session.as_deref() == Some(session)).then_some(self.counts)
    }

    /// Whether the capsule was visible for session before the current commit.
    pub(crate) fn seen(&self, session: &str) -> bool {
        self.session.as_deref() == Some(session) && self.was_visible
    }

    /// Changes whenever the displayed counts or the capsule's visibility do.
    pub(crate) fn version(&self) -> u64 {
        self.version
    }

    /// A manual Stop landed: the next drop shows live at once.
    pub(crate) fn drop_now(&mut self) {
        self.drop_now = true;
    }

    /// The earliest held drop, when any.
    fn next_hold(&self) -> Option<f64> {
        self.holds.iter().flatten().copied().min_by(f64::total_cmp)
    }

    /// Shows counts now, dropping every hold (a session switch or an explicit release).
    fn adopt(&mut self, counts: Counts) {
        let before = self.counts;
        self.counts = counts;
        self.holds = [None; 3];
        self.drop_now = false;
        self.was_visible = total(before) > 0 && total(counts) > 0;
        if before != counts {
            self.version = self.version.wrapping_add(1);
        }
    }

    /// Moves the displayed counts toward live: a category that grows shows at once, one that
    /// shrinks is held until its own deadline (and cancelled the moment it comes back).
    fn settle(&mut self, session: Option<&str>, live: Counts, busy: bool, open: bool, clock: f64) -> bool {
        if self.session.as_deref() != session {
            let had = self.session.is_some();
            self.session = session.map(str::to_owned);
            self.counts = live;
            self.holds = [None; 3];
            self.drop_now = false;
            self.was_visible = false;
            self.version = self.version.wrapping_add(1);
            return had || total(live) > 0;
        }
        let before = self.counts;
        let mut counts = before;
        let held = if busy { CAPSULE_HOLD_SECS } else { CAPSULE_IDLE_HOLD_SECS };
        for (i, slot) in [&mut counts.0, &mut counts.1, &mut counts.2].into_iter().enumerate() {
            let now = [live.0, live.1, live.2][i];
            if *slot == now {
                self.holds[i] = None;
            } else if now > *slot || open || self.drop_now || self.holds[i].is_some_and(|until| clock >= until - 1e-9) {
                *slot = now;
                self.holds[i] = None;
            } else if self.holds[i].is_none() {
                self.holds[i] = Some(clock + held);
            }
        }
        self.drop_now = false;
        self.counts = counts;
        self.was_visible = total(before) > 0 && total(counts) > 0;
        if counts != before {
            self.version = self.version.wrapping_add(1);
        }
        counts != before
    }
}

impl Shells {
    /// The capsule's settled counts for session, when it has any.
    pub(crate) fn capsule_counts(&self, session: &str) -> Option<Counts> {
        self.capsule_track.borrow().shown(session)
    }

    /// A stamp that changes whenever the capsule's displayed counts or visibility do, so the
    /// page region holding the pill (and the timeline's pill lane) rebuilds when a hold settles.
    pub fn capsule_stamp(&self) -> u64 {
        self.capsule_track.borrow().version()
    }
}

/// Settles the capsule's counts each poll against the live counts the poll already saw:
/// adopts new work at once, holds a drop while its session still runs, and wakes on the host
/// clock when the hold expires. Returns true when the displayed counts or the capsule's
/// visibility changed.
pub(crate) fn steady(host: &mut dyn SubagentsHost, now: i64, live: Counts) -> bool {
    let active = host.active_session_id().map(str::to_owned);
    let Some(id) = active.as_deref() else { return false };
    let busy = subtree_running(host, id);
    let open = host.shells().activity.is_open();
    let clock = host.clock();
    let (changed, hold) = {
        let mut t = host.shells().capsule_track.borrow_mut();
        let changed = t.settle(Some(id), live, busy, open, clock);
        (changed, t.next_hold())
    };
    arm(host, now, hold);
    changed
}

/// Shows live counts at once for the active session, dropping any held count (the list closed
/// under the capsule, so its ghost must not linger).
pub(crate) fn release(host: &mut dyn SubagentsHost) {
    let Some(id) = host.active_session_id().map(str::to_owned) else { return };
    let live = if host.background_activity_enabled() { live_counts(host, &id) } else { (0, 0, 0) };
    host.shells().capsule_track.borrow_mut().adopt(live);
}

/// A manual Stop settled: adopt the next drop at once instead of holding it.
pub(crate) fn stop_settled(host: &mut dyn SubagentsHost) {
    host.shells().capsule_track.borrow_mut().drop_now();
}

/// Keeps exactly one hold timer, due when the earliest held drop settles, and writes it only
/// when that moves: it keeps the stage awake (timers_quiet false) until the hold expires, and
/// at rest the capsule arms nothing.
fn arm(host: &mut dyn SubagentsHost, now: i64, hold: Option<f64>) {
    let clock = host.clock();
    let want = hold.map(|until| now + (((until - clock) * 1000.0).ceil().max(0.0) as i64).max(1));
    let existing = host.shells().timers.iter().find_map(|(at, d)| matches!(d, Due::CapsuleHold).then_some(*at));
    match (want, existing) {
        (None, None) => {}
        (Some(want), Some(at)) if (want - at).abs() <= 2 => {}
        (Some(want), None) => host.shells_mut().timers.push((want, Due::CapsuleHold)),
        (None, Some(_)) => host.shells_mut().timers.retain(|(_, d)| !matches!(d, Due::CapsuleHold)),
        (Some(want), Some(_)) => {
            for (at, d) in &mut host.shells_mut().timers {
                if matches!(d, Due::CapsuleHold) {
                    *at = want;
                }
            }
        }
    }
}
