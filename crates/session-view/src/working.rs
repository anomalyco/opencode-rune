//! The Working row under a running turn: Desktop's label, with a smooth sweep
//! of light across the words, tuned by the Working knobs (⌥⇧⌘K, Working).
//!
//! The sweep is loops the renderer runs by itself, so nothing lays out again per frame. Its
//! rhythm is keyed to the run rather than to when a node mounted: [`sync`] notes when each
//! session's run started, and a loop that mounts mid-run waits for its place (a slide's
//! `delay`). A new label keeps the same nodes (the drum's live face keeps one key), so their
//! loops carry on at the same phase (`LoopTrack::retime`) and the light never goes dark.
//!
//! Under Reduce Motion the label stands still: Rune holds an endless slide at its midpoint
//! (`LoopTrack::offset`), which would leave the light parked mid-word.
//!
//! The active session's last lane fades Working and Interrupted on [`Fade`] tracks: what the
//! server brings lands in a commit no input caused, which mounts and unmounts at once. Its
//! words change in one slot ([`WordMorph`]), and only once the run has read steady a moment
//! ([`Steady`]), so calls and thoughts back to back don't flap the line.

use std::collections::HashMap;

mod fade;
mod heading;
mod sheen;
mod steady;
pub use fade::{Fade, Fades};
pub use heading::{STAGGER as HEADING_STAGGER, heading_row, heading_row_edge, heading_row_with, reasoning_heading};
pub use sheen::{Band, Run, band, colors, shimmer, width};
use sheen::{label_str, relabel_band};
pub(crate) use steady::{Steady, Timing};

use rune::El;

use crate::TimelineHost;
use crate::palette::Pal;
use crate::run_state::{LiveActivity, SessionRunState};
use crate::style::{UI, UI_MED};

/// Explicit turn-end handoff state machine synchronizing `Working -> Copy` with the streaming
/// reply row's `GrowTrack` visual landing (`El::on_growth_settled`), capped at 280 ms.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Handoff {
    #[default]
    Idle,
    /// Turn is actively running or Adaptive Drip is still draining buffered bytes.
    Active { session: String, run_key: String, saw_reply: bool },
    /// Server & Drip finished; waiting for `El::on_growth_settled` (max 280 ms safety cap) so
    /// `Working -> Copy` runs on a completely still frame.
    Settling { session: String, run_key: String, deadline: f64 },
    /// Visual ink landed (or unpinned / Esc / Reduced Motion / tool-only bypassed settling).
    Settled { session: String, run_key: String },
}

/// Hard upper bound (seconds) waiting for `El::on_growth_settled` before releasing `Copy`.
const SETTLE_CAP: f64 = 0.28;

#[derive(Default)]
pub struct Working {
    /// When each live session's current run started, on the scaled animation clock (`Tx::t()`):
    /// strictly tracks [`TimelineHost::is_session_live`].
    since: HashMap<String, f64>,
    /// Active lane's shimmer epoch preserved across post-turn drain, `Handoff::Settling`, and
    /// exit fade after `since` drops the session; cleared alongside `last_activity` at rest.
    last_since: Option<(String, f64)>,
    /// A label in place of "Working" (the storybook's L).
    label: Option<&'static str>,
    /// The sweep across a change of label.
    relabeled: Relabel,
    /// The active session's status words while it runs, as [`sync`] last saw them: when they
    /// change mid-run ("Working" to "Waiting for shell"), the sweep's pass finishes over them.
    shown: Option<(String, &'static str)>,
    /// Working's words and Interrupted fading on the active session's last lane.
    pub fades: Fades,
    /// The active session's status line held steady over a run's quick back-and-forth.
    /// Interior-mutable so suppressed sub-settle blips arm their wake timer without dirtying
    /// `Tracked<Working>`; visible transitions still write through `working_state_mut` in `sync`.
    pub(crate) steady: std::cell::RefCell<Steady>,
    /// Synchronized turn-end handoff state for the active session's last lane.
    handoff: Handoff,
    /// Last live activity seen on the active session while settling, so `Handoff::Settling`
    /// never flashes `"Working"` during the 280 ms settle window.
    last_activity: Option<(String, LiveActivity)>,
    /// Non-invalidating snapshot of the latest poll/callback unscaled app clock (`compaction`).
    poll_clock: std::cell::Cell<f64>,
    /// Non-invalidating snapshot of the latest poll/callback scaled animation clock (`Tx::t()`).
    anim_clock: std::cell::Cell<f64>,
    /// Last `(tx.clock(), tx.t())` sample and host/runtime scale tracking for slow-motion and pause.
    last_sample: std::cell::Cell<Option<(f64, f64)>>,
    last_host_scale: std::cell::Cell<f32>,
    observed_scale: std::cell::Cell<Option<f32>>,
    /// Last armed `tx.wake_after` deadline on the app clock (deduplicates repeated polls).
    wake_due: std::cell::Cell<Option<f64>>,
    /// Last retry `(attempt, at_ms, countdown_secs)` drawn on this window's open session (`turn_errors::poll`).
    pub(crate) retry_shown: Option<(u32, i64, i64)>,
    /// Monotonic counter incremented whenever the active session's `Working` state transitions
    /// (`sync`, `relabel`, `on_growth_settled`).
    transitions: u64,
    /// Non-invalidating cache of the active turn's `(run_key, reply_id)`, keyed by
    /// `(transcript_source_id, session, transcript_version, revert)`.
    turn_cache: std::cell::RefCell<Option<TurnInfoCache>>,
}

type TurnInfo = (String, Option<String>);
struct TurnInfoCache {
    source_id: u64,
    session: String,
    version: u64,
    revert: Option<String>,
    info: Option<TurnInfo>,
}

/// The sweep across a change of the label's words (Kit's design: Desktop's `TextShimmer` starts
/// a new text's sweep afresh, `text-shimmer/machine.ts` has no such phase).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) enum Relabel {
    #[default]
    Steady,
    /// Velocity-preserving pass finishing from `phase_at` (`at`) until `end` on the app clock.
    Finishing { band: Band, phase_at: f32, at: f64, end: f64 },
}

/// What a working session waits on the user for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Waiting {
    Approval,
    Answer,
}

/// The status line's words under a working turn (`timeline-next/status.ts`'s `timelineStatus`,
/// [`LiveActivity::words`]): the host's while it starts the session, then the storybook's label
/// (its L), then the activity's as [`Steady`] holds it. The subagent wait is this app's own:
/// official's status line goes with its session's own run, and here a session whose subagents
/// still run stays live under it (`TimelineHost::is_session_live`), where Working read as the
/// model thinking while nothing in the session itself ran.
pub fn words_for<S: TimelineHost>(s: &S, activity: Option<LiveActivity>) -> &'static str {
    match activity {
        Some(LiveActivity::Preparing(words)) => words,
        other => s.working_state().label.unwrap_or_else(|| other.map_or(opencode_i18n::t!("session.timeline.status.working"), LiveActivity::words)),
    }
}

pub fn status<S: TimelineHost>(s: &S, run: SessionRunState) -> &'static str {
    words_for(s, run.activity())
}

/// Whether the running turn ends in thoughts (`message-timeline.tsx:495-500` `liveThought`): the
/// thought the model is writing, or the finished thoughts the turn ends on while nothing else
/// shows after them (`turns::fold_with`, anomalyco/opencode#66349). Where thoughts group, the
/// tail's status line reads Thinking; where they stand apart, their row stands in for it. For a
/// session that is busy: read from the turn's last parts, never a fold of the turn, as each poll
/// asks.
pub fn thinking<S: TimelineHost>(s: &S, session: &str) -> bool {
    let detail = s.timeline_detail();
    if detail.placement(crate::detail::Category::Thinking) == crate::detail::Placement::Hidden {
        return false;
    }
    if s.session_revert(session).is_some() || s.subagents_awaited(session) > 0 {
        return false;
    }
    let executing = s.is_session_executing(session);
    s.with_transcript(session, |t| crate::turns::ends_in_thought(&t.messages, &detail, executing)) == Some(true)
}

/// Trailing live reasoning parts of the active turn (`packages/session-ui/src/timeline-next/projection.ts`:
/// `trailingThoughts`, `TimelineRow.Thinking`), owned by `TurnTail` when `Category::Thinking` is
/// `Placement::Grouped` so clicking `Thinking <heading>` expands the live thoughts in place under
/// the same disclosure key (`r-{msg}-{ordinal}`) they keep once settled.
pub struct LiveThoughts<'a> {
    pub key: String,
    pub parts: Vec<crate::style::ThoughtPart<'a>>,
    pub heading: Option<String>,
    pub has_details: bool,
}

/// Walks consecutive trailing reasoning parts of the active unended run at the end of `messages`
/// in reverse (`(msg_id, ordinal, body, streaming)`), without allocating, while `keep_going`
/// returns `true`. Returns `true` when `keep_going` stopped early. Only the latest step must
/// still be live (`a.completed.is_none() || executing`); earlier unhalted steps in the same
/// trailing thought run stay part of it (`turns::take_tail`).
pub(crate) fn walk_trailing_thoughts<'a>(
    messages: &'a [opencode_kit::model::Message],
    detail: &crate::detail::Detail,
    executing: bool,
    mut keep_going: impl FnMut(&'a str, usize, &'a str, bool) -> bool,
) -> bool {
    use opencode_kit::model::{Message, NoticeKind, Part};
    let mut saw_live = false;
    for m in messages.iter().rev() {
        let a = match m {
            Message::Assistant(a) => a,
            Message::Notice(n) if n.kind != NoticeKind::Idle && (crate::detail::notice_placement(n, detail) == crate::detail::Placement::Hidden || crate::timeline::echoes_user_shell(n, messages)) => continue,
            _ => break,
        };
        if crate::turns::step_halted(a) || (!saw_live && a.completed.is_some() && !executing) {
            break;
        }
        saw_live = true;
        let mut ordinal = None;
        for part in a.parts.iter().rev() {
            match part {
                Part::Text { text } if text.trim().is_empty() => {}
                Part::Reasoning { text, completed, .. } => {
                    let ord = ordinal.get_or_insert_with(|| a.parts.iter().filter(|p| matches!(p, Part::Reasoning { .. })).count());
                    *ord = ord.saturating_sub(1);
                    if !keep_going(&a.id, *ord, text.as_str(), completed.is_none()) {
                        return true;
                    }
                }
                Part::Tool(t)
                    if crate::activity::rules::rule_summary(&t.name, t.payload.summary()).hidden
                        || (crate::activity::rules::stopped_summary(&t.status, t.payload.summary()) && t.payload.summary().input.empty_input) => {}
                _ => return false,
            }
        }
    }
    false
}

/// Collects the consecutive trailing reasoning parts of the active unended run at the end of
/// `messages`, matching `turns::ends_in_thought` and `turns::fold_with_flags`.
pub fn live_thoughts<'a>(messages: &'a [opencode_kit::model::Message], detail: &crate::detail::Detail, executing: bool) -> Option<LiveThoughts<'a>> {
    let mut found: Vec<(&'a str, usize, &'a str, bool)> = Vec::new();
    walk_trailing_thoughts(messages, detail, executing, |msg, ord, body, streaming| {
        found.push((msg, ord, body, streaming));
        true
    });
    if found.is_empty() {
        return None;
    }
    found.reverse();
    let has_details = found.iter().any(|(_, _, body, _)| !body.trim().is_empty());
    let (msg, idx, _, _) = found.iter().copied().find(|(_, _, body, _)| !body.trim().is_empty()).unwrap_or(found[0]);
    let parts: Vec<crate::style::ThoughtPart<'a>> = found
        .into_iter()
        .filter(|(_, _, body, streaming)| !has_details || *streaming || !body.trim().is_empty())
        .map(|(_, _, body, streaming)| crate::style::ThoughtPart { body, streaming })
        .collect();
    let heading = parts.iter().rev().find_map(|p| reasoning_heading(p.body));
    Some(LiveThoughts { key: format!("r-{msg}-{idx}"), parts, heading, has_details })
}

impl Working {
    /// Current poll/callback unscaled app clock, readable during view without subscribing to 60 Hz `clock`.
    pub fn poll_clock(&self) -> f64 {
        self.poll_clock.get()
    }

    /// Current poll/callback scaled animation clock (`Tx::t()`), readable during view without subscribing.
    pub fn anim_clock(&self) -> f64 {
        self.anim_clock.get()
    }

    /// Effective animation clock scale (`Cx::time_scale` multiplied with any Playground stage speed/pause).
    pub fn effective_time_scale<S: TimelineHost>(&self, s: &S) -> f32 {
        let host = s.time_scale();
        let host_k = if host.is_nan() { 1.0 } else { host.clamp(0.0, 8.0) };
        if host_k <= 0.0 {
            return 0.0;
        }
        if self.last_host_scale.get().to_bits() != host_k.to_bits() {
            return host_k;
        }
        self.observed_scale.get().unwrap_or(host_k)
    }

    /// Monotonic generation of `Working` state transitions.
    pub fn transition_gen(&self) -> u64 {
        self.transitions
    }

    pub fn label(&self) -> &'static str {
        self.label.unwrap_or(opencode_i18n::t!("session.timeline.status.working"))
    }
    /// When `session`'s run started, strictly while the host counts it live.
    pub fn since(&self, session: &str) -> Option<f64> {
        self.since.get(session).copied()
    }
    /// Shimmer phase epoch for `session` (live `since`, or `last_since` across post-turn drain/settle/fade).
    pub fn shimmer_since(&self, session: &str) -> Option<f64> {
        self.since
            .get(session)
            .copied()
            .or_else(|| self.last_since.as_ref().and_then(|(s, t)| (s == session).then_some(*t)))
    }
    /// Shows `label` from `now` on (app clock).
    pub fn relabel(&mut self, label: &'static str, now: f64) {
        self.label = Some(label);
        self.poll_clock.set(now);
        if self.last_sample.get().is_none() {
            self.anim_clock.set(now);
        }
        self.transitions = self.transitions.wrapping_add(1);
    }
    /// Fast O(1) check whether `session` currently holds any turn in `Handoff::Settling`.
    pub(crate) fn has_settling(&self, session: &str) -> bool {
        matches!(&self.handoff, Handoff::Settling { session: s, .. } if s == session)
    }
    /// True while `(session, run_key)` is waiting on `El::on_growth_settled` after stream end.
    pub fn is_settling(&self, session: &str, run_key: &str) -> bool {
        matches!(&self.handoff, Handoff::Settling { session: s, run_key: r, .. } if s == session && r == run_key)
    }
    /// Last live activity seen for `session`, preserved across post-turn drain, `Handoff::Settling`,
    /// and exit fade, normalizing user-wait prompts to calm `Working`.
    pub fn settling_activity(&self, session: &str) -> Option<LiveActivity> {
        self.last_activity.as_ref().and_then(|(s, a)| {
            (s == session).then_some(match *a {
                LiveActivity::WaitingUser(_) => LiveActivity::Working,
                other => other,
            })
        })
    }
}

fn sample_clocks<S: TimelineHost>(s: &S, tx: &rune::Tx) -> (f64, f64) {
    let clock = s.clock();
    let host = s.time_scale();
    let host_k = if host.is_nan() { 1.0 } else { host.clamp(0.0, 8.0) };
    let synthetic = tx.clock() == 0.0 && clock != 0.0;
    let (sample_c, anim_t) = if synthetic { (clock, clock * f64::from(host_k)) } else { (tx.clock(), tx.t()) };
    let w = s.working_state();
    if w.last_host_scale.get().to_bits() != host_k.to_bits() {
        w.last_host_scale.set(host_k);
        w.observed_scale.set(None);
    }
    if let Some((pc, pt)) = w.last_sample.get() {
        let dc = sample_c - pc;
        if dc >= 1e-5 {
            let dt = (anim_t - pt).max(0.0);
            if dt == 0.0 {
                w.observed_scale.set(Some(0.0));
            } else if dc <= 0.09 {
                w.observed_scale.set(Some(((dt / dc) as f32).clamp(0.0, 8.0)));
            } else if w.observed_scale.get() == Some(0.0) {
                w.observed_scale.set(None);
            }
            w.last_sample.set(Some((sample_c, anim_t)));
        }
    } else {
        w.last_sample.set(Some((sample_c, anim_t)));
    }
    w.poll_clock.set(clock);
    w.anim_clock.set(anim_t);
    (clock, anim_t)
}

/// Called from `El::on_growth_settled_tx` on the exact frame a streaming reply row's `GrowTrack`
/// finishes landing and its bottom feather reaches 0. Releases `Handoff::Settling -> Settled`.
pub fn on_growth_settled<S: TimelineHost>(s: &mut S, tx: &mut rune::Tx) {
    let should_release = matches!(s.working_state().handoff, Handoff::Settling { .. });
    if !should_release {
        return;
    }
    let _ = sample_clocks(s, tx);
    let scale = f64::from(s.working_state().effective_time_scale(s));
    let w = s.working_state_mut();
    if let Handoff::Settling { session, run_key, .. } = std::mem::take(&mut w.handoff) {
        w.handoff = Handoff::Settled { session, run_key };
        w.transitions = w.transitions.wrapping_add(1);
        if scale > 0.0 {
            tx.wake_after(std::time::Duration::from_secs_f64(f64::from(fade::FADE_OUT) / scale));
        }
    }
}

/// Active turn's `(run_key, reply_id)` for synchronizing `Handoff` in `working::sync`.
fn active_turn_info<S: TimelineHost>(s: &S, session: &str) -> Option<TurnInfo> {
    let revert = s.session_revert(session);
    s.with_transcript(session, |t| {
        let vis = &t.messages[..t.visible_len(revert)];
        let last_user = vis.iter().rposition(|m| matches!(m, opencode_kit::model::Message::User { .. }))?;
        let idle = vis[..last_user]
            .iter()
            .rposition(|m| matches!(m, opencode_kit::model::Message::Notice(n) if n.kind == opencode_kit::model::NoticeKind::Idle))
            .map_or(0, |i| i + 1);
        let run_start = (idle..=last_user).find(|&i| matches!(vis[i], opencode_kit::model::Message::User { .. })).unwrap_or(last_user);
        let run_key = vis[run_start].id().to_owned();
        let reply_id = vis[last_user + 1..].iter().rev().find_map(|m| match m {
            opencode_kit::model::Message::Assistant(a)
                if a.parts.iter().any(|p| matches!(p, opencode_kit::model::Part::Text { text } if !text.trim().is_empty())) =>
            {
                Some(a.id.clone())
            }
            _ => None,
        });
        Some((run_key, reply_id))
    })
    .flatten()
}

/// Reads `active_turn_info` from `Working::turn_cache` when `(source_id, session, version, revert)`
/// matches, avoiding per-frame O(turn) scans and `String` clones. Unversioned hosts scan directly.
fn read_turn_info<S: TimelineHost, R>(s: &S, session: &str, f: impl FnOnce(Option<(&str, Option<&str>)>) -> R) -> R {
    let (source_id, revert) = (s.transcript_source_id(), s.session_revert(session));
    if let Some(version) = s.transcript_version(session) {
        let cache = &s.working_state().turn_cache;
        let hit = cache.borrow().as_ref().is_some_and(|c| {
            c.source_id == source_id && c.version == version && c.session == session && c.revert.as_deref() == revert
        });
        if !hit {
            let info = active_turn_info(s, session);
            *cache.borrow_mut() = Some(TurnInfoCache { source_id, session: session.to_owned(), version, revert: revert.map(str::to_owned), info });
        }
        let guard = cache.borrow();
        return f(guard.as_ref().and_then(|c| c.info.as_ref()).map(|(rk, r)| (rk.as_str(), r.as_deref())));
    }
    let info = active_turn_info(s, session);
    f(info.as_ref().map(|(rk, r)| (rk.as_str(), r.as_deref())))
}

enum HandoffNext<'a> { Keep, Idle, Active(&'a str, &'a str, bool), Settling(&'a str, &'a str, f64), Settled(&'a str, &'a str) }
#[derive(Clone, Copy, PartialEq, Eq)]
enum WorkingExit { None, Leave, Snap { snap_footer: bool } }

struct SyncUpdate {
    active_sid: Option<String>,
    active_has_prose: bool,
    working_exit: WorkingExit,
    handoff: Option<Handoff>,
    shown: Option<Option<(String, &'static str)>>,
    relabel: Option<Relabel>,
    next_activity: Option<(String, LiveActivity)>,
    next_since: Option<(String, f64)>,
}

fn eval_sync<S: TimelineHost>(
    s: &S, anim_t: f64, active_sid: Option<&str>, active_live: bool,
    turn_info: Option<(&str, Option<&str>)>, steady_changed: bool, check_tracked: bool,
) -> Option<SyncUpdate> {
    let w = s.working_state();
    let active_draining = active_sid.zip(turn_info.and_then(|(_, r)| r)).is_some_and(|(id, mid)| s.line_hold().is_draining(id, mid));
    let active_has_prose = turn_info.is_some_and(|(_, r)| r.is_some());
    let separate = s.timeline_detail().placement(crate::detail::Category::Thinking) == crate::detail::Placement::Separate;
    let active_run = active_sid.filter(|_| active_live).map(|id| (id, s.run_state(id)));
    let handoff_next = match (&w.handoff, active_sid, turn_info) {
        (cur, Some(sid), Some((rk, r))) if active_live || active_draining => {
            if matches!(cur, Handoff::Active { session, run_key, saw_reply } if session == sid && run_key == rk && *saw_reply == r.is_some()) {
                HandoffNext::Keep
            } else { HandoffNext::Active(sid, rk, r.is_some()) }
        }
        (Handoff::Active { session, run_key, saw_reply }, Some(sid), Some((rk, r))) if session == sid && run_key == rk => {
            if (*saw_reply || r.is_some()) && s.ends().at_end(sid) && !s.is_session_stopped(sid) && !s.reduced_motion() {
                HandoffNext::Settling(sid, rk, anim_t + SETTLE_CAP)
            } else { HandoffNext::Settled(sid, rk) }
        }
        (Handoff::Settling { session, run_key, deadline }, Some(sid), Some((rk, _))) if session == sid && run_key == rk => {
            if anim_t + 1e-6 >= *deadline || !s.ends().at_end(sid) || s.is_session_stopped(sid) || s.reduced_motion() {
                HandoffNext::Settled(sid, rk)
            } else { HandoffNext::Keep }
        }
        (Handoff::Settled { session, run_key }, Some(sid), Some((rk, _))) if session == sid && run_key == rk => HandoffNext::Keep,
        (Handoff::Idle, _, _) => HandoffNext::Keep,
        _ => HandoffNext::Idle,
    };
    let live_activity = active_run.and_then(|(_, run)| run.activity());
    let next_idle_or_settled = match handoff_next {
        HandoffNext::Keep => matches!(w.handoff, Handoff::Idle | Handoff::Settled { .. }),
        HandoffNext::Idle | HandoffNext::Settled(..) => true,
        HandoffNext::Active(..) | HandoffNext::Settling(..) => false,
    };
    let held_for_drain = active_sid
        .filter(|_| !active_live && !next_idle_or_settled)
        .and_then(|id| {
            let calm = w.settling_activity(id)?;
            (!(separate && calm == LiveActivity::Thinking)).then(|| (id, words_for(s, Some(calm))))
        });
    let raw = active_run
        .and_then(|(id, run)| {
            // Where Thinking stands apart, `Block::Thought { live: true }` stands in for the status lane.
            (!(separate && run.activity() == Some(LiveActivity::Thinking))).then(|| (id, status(s, run)))
        })
        .or(held_for_drain);
    let working_exit = active_sid
        .filter(|sid| !active_live && !active_draining && next_idle_or_settled && w.fades.working.is_in_for(sid))
        .map_or(WorkingExit::None, |sid| {
            let at_end = s.ends().at_end(sid);
            if !s.is_timeline_visible() || !at_end || s.reduced_motion() { WorkingExit::Snap { snap_footer: !at_end } } else { WorkingExit::Leave }
        });
    let fades_resting = w.fades.resting_at(anim_t) && !matches!(working_exit, WorkingExit::Leave);
    let next_activity = match (active_sid, live_activity) {
        (Some(sid), Some(act)) => Some((sid, act)),
        _ if next_idle_or_settled && fades_resting => None,
        _ => w.last_activity.as_ref().map(|(sid, act)| (sid.as_str(), *act)),
    };
    let next_since = match active_sid.filter(|_| active_live) {
        Some(sid) => Some((sid, w.since.get(sid).copied().unwrap_or(anim_t))),
        None if next_idle_or_settled && fades_resting => None,
        None => w.last_since.as_ref().map(|(sid, t)| (sid.as_str(), *t)),
    };
    let same_activity = w.last_activity.as_ref().map(|(sid, act)| (sid.as_str(), *act)) == next_activity;
    let same_since = w.last_since.as_ref().map(|(sid, t)| (sid.as_str(), *t)) == next_since;
    let words = raw;
    let same_words = w.shown.as_ref().map(|(a, x)| (a.as_str(), *x)) == words;
    let reset_relabel = w.relabeled != Relabel::Steady
        && match (&w.shown, words) {
            (Some((a, _)), Some((b, _))) => a != b,
            (None, Some(_)) => true,
            (_, None) => (next_idle_or_settled && fades_resting) || !w.last_since.as_ref().is_some_and(|(id, _)| Some(id.as_str()) == active_sid),
        };
    let is_live = |id: &str| if active_sid == Some(id) { active_live } else { s.is_session_live(id) };
    let mut quiet = !steady_changed && same_words && same_activity && same_since && !reset_relabel
        && matches!(working_exit, WorkingExit::None) && matches!(handoff_next, HandoffNext::Keep)
        && !w.fades.due(anim_t) && pass_end(w).is_none_or(|end| anim_t + 1e-6 < end);
    if quiet && check_tracked {
        quiet = w.since.keys().all(|id| is_live(id));
        if quiet { s.for_each_tracked_session(|id| if quiet { quiet = w.since.contains_key(id) || !is_live(id); }); }
    }
    if quiet { return None; }
    // New words on the same run: the pass under way carries on from where it was rather than
    // the sweep starting afresh (`Relabel::Finishing`), so its light never jumps; reset stale
    // finishing passes across tab switches, fresh runs from rest, and finished exit fades.
    let relabel = if reset_relabel {
        Some(Relabel::Steady)
    } else {
        match (&w.shown, words) {
            (Some((a, old)), Some((b, new))) if a == b && old != &new => Some(relabeled(s, w, b, old, new, anim_t)),
            _ => None,
        }
    };
    let handoff = match handoff_next {
        HandoffNext::Keep => None,
        HandoffNext::Idle => Some(Handoff::Idle),
        HandoffNext::Active(session, run_key, saw_reply) => Some(Handoff::Active { session: session.to_owned(), run_key: run_key.to_owned(), saw_reply }),
        HandoffNext::Settling(session, run_key, deadline) => Some(Handoff::Settling { session: session.to_owned(), run_key: run_key.to_owned(), deadline }),
        HandoffNext::Settled(session, run_key) => Some(Handoff::Settled { session: session.to_owned(), run_key: run_key.to_owned() }),
    };
    Some(SyncUpdate {
        active_sid: active_sid.map(str::to_owned),
        active_has_prose,
        working_exit,
        handoff,
        shown: (!same_words).then(|| words.map(|(id, words)| (id.to_owned(), words))),
        relabel,
        next_activity: next_activity.map(|(sid, act)| (sid.to_owned(), act)),
        next_since: next_since.map(|(sid, t)| (sid.to_owned(), t)),
    })
}

/// Fast path when all host state inputs to [`sync`] are unchanged: updates clocks, arms `tx` for
/// pending timers, and returns `true` only when no deadline or post-turn drain/settle/fade is active.
pub fn idle_tick<S: TimelineHost>(s: &S, tx: &mut rune::Tx) -> bool {
    let (clock, anim_t) = sample_clocks(s, tx);
    let w = s.working_state();
    let active_sid = s.active_session_id();
    let active_live = active_sid.is_some_and(|id| w.since.contains_key(id));
    let post_turn = !active_live
        && (!s.line_hold().is_empty()
            || matches!(w.handoff, Handoff::Active { .. } | Handoff::Settling { .. })
            || active_sid.is_some_and(|id| w.fades.working.is_in_for(id))
            || w.relabeled != Relabel::Steady
            || w.last_activity.is_some()
            || w.last_since.is_some());
    let steady_due = w.steady.borrow().due(Timing::of(s.knobs())).is_some_and(|until| clock + 1e-6 >= until);
    let due = post_turn || !w.fades.resting() || steady_due || pass_end(w).is_some_and(|end| anim_t + 1e-6 >= end);
    if due { return false; }
    arm(s, clock, anim_t, tx);
    true
}

/// Like [`sync`], when the host already verified that no tracked session's liveness changed.
pub fn sync_active<S: TimelineHost>(s: &mut S, tx: &mut rune::Tx) -> bool { sync_with(s, tx, false) }

/// After the frame's events: starts the clock of each run that began and drops those that
/// ended, and ends a pass a new label interrupted once it's over. True when what's drawn
/// changed. It asks `tx` to wake when a fade finishes leaving, a finishing pass ends, or the
/// status line's waiting activity may show, so none waits on input that never comes.
pub fn sync<S: TimelineHost>(s: &mut S, tx: &mut rune::Tx) -> bool { sync_with(s, tx, true) }

fn sync_with<S: TimelineHost>(s: &mut S, tx: &mut rune::Tx, check_tracked: bool) -> bool {
    // Every poll comes here: with every live session counted, none ended, the active one's
    // words and activity as they were, no finishing pass over and no fade out, nothing below
    // changes, so the state isn't written (`Tracked<Working>` stays clean). Suppressed blips only arm `tx`.
    let (clock, anim_t) = sample_clocks(s, tx);
    let steady_changed = step_steady(s, clock);
    let sr: &S = s;
    let active_sid = sr.active_session_id();
    let active_live = active_sid.is_some_and(|id| sr.is_session_live(id));
    let need_turn_info = active_sid.is_some_and(|id| {
        active_live || !sr.line_hold().is_empty() || !matches!(sr.working_state().handoff, Handoff::Idle) || sr.working_state().fades.working.is_in_for(id)
    });
    let update = match active_sid.filter(|_| need_turn_info) {
        Some(sid) => read_turn_info(sr, sid, |info| eval_sync(sr, anim_t, active_sid, active_live, info, steady_changed, check_tracked)),
        None => eval_sync(sr, anim_t, active_sid, active_live, None, steady_changed, check_tracked),
    };
    let Some(update) = update else {
        arm(s, clock, anim_t, tx);
        return false;
    };
    let active_sid = update.active_sid;
    let mut working = std::mem::take(s.working_state_mut());
    let handoff_changed = update.handoff.is_some();
    let words_changed = update.shown.is_some();
    let fades_settled = working.fades.settle(anim_t);
    if let Some(handoff) = update.handoff { working.handoff = handoff; }
    if let Some(shown) = update.shown { working.shown = shown; }
    let activity_changed = working.last_activity != update.next_activity;
    let since_changed = working.last_since != update.next_since;
    let mut active_changed = words_changed || steady_changed || handoff_changed || fades_settled || activity_changed || since_changed;
    let mut changed = active_changed;
    working.last_activity = update.next_activity;
    working.last_since = update.next_since;
    let exited_tk = match (active_sid.as_deref(), update.working_exit) {
        (Some(sid), WorkingExit::Leave) => working.fades.working.exit_in_for(sid, anim_t, false),
        (Some(sid), WorkingExit::Snap { .. }) => working.fades.working.exit_in_for(sid, anim_t, true),
        _ => None,
    };
    // Advance fades in background when a turn settles while scrolled offscreen so scrolling back
    // never replays a stale Working -> Copy transition.
    let snap_offscreen_footer = matches!(update.working_exit, WorkingExit::Snap { snap_footer: true })
        || (handoff_changed && matches!(&working.handoff, Handoff::Settled { session, .. } if !s.ends().at_end(session)));
    if snap_offscreen_footer {
        let settled_tk = match &working.handoff { Handoff::Settled { session, run_key } => Some(format!("{session}\u{0}{run_key}")), _ => None };
        if let Some(tk) = exited_tk.as_deref().map(str::to_owned).or(settled_tk) {
            if exited_tk.is_none() { working.fades.working.show(&tk, false, anim_t, true); }
            working.fades.footer.show(&tk, update.active_has_prose, anim_t, true);
        }
    }
    if exited_tk.is_some() || snap_offscreen_footer { active_changed = true; changed = true; }
    if let Some(next) = update.relabel {
        active_changed |= working.relabeled != next;
        working.relabeled = next;
    }
    let prev_active_since = active_sid.as_deref().and_then(|id| working.since.get(id).copied());
    if check_tracked {
        let runs = working.since.len();
        working.since.retain(|id, _| {
            if active_sid.as_deref() == Some(id.as_str()) { active_live } else { s.is_session_live(id) }
        });
        changed |= working.since.len() != runs;
        s.for_each_tracked_session(|id| {
            let live = if active_sid.as_deref() == Some(id) { active_live } else { s.is_session_live(id) };
            if !working.since.contains_key(id) && live { working.since.insert(id.to_owned(), anim_t); changed = true; }
        });
    }
    if let Some(end) = pass_end(&working).filter(|&end| anim_t + 1e-6 >= end) {
        // The new words' passes run from the end of the one they interrupted, where the
        // band is out of sight: a row that mounts again picks up the same rhythm.
        if let Some(id) = active_sid.as_deref().filter(|_| end.is_finite()) {
            if let Some(slot) = working.since.get_mut(id) { *slot = end; }
            if let Some((ls_id, ls_t)) = &mut working.last_since && ls_id == id { *ls_t = end; }
        }
        working.relabeled = Relabel::Steady;
        active_changed = true;
        changed = true;
    }
    active_changed |= active_sid.as_deref().and_then(|id| working.since.get(id).copied()) != prev_active_since;
    working.poll_clock.set(clock);
    working.anim_clock.set(anim_t);
    if active_changed {
        working.transitions = working.transitions.wrapping_add(1);
    }
    *s.working_state_mut() = working;
    if changed {
        // The lane this builds may start a fade out (`Fade::show`) or a change of words
        // (`WordMorph::show`): the poll after the soonest could end asks for its end.
        let scale = f64::from(s.working_state().effective_time_scale(s));
        if scale > 0.0 {
            tx.wake_after(std::time::Duration::from_secs_f64(f64::from(fade::FADE) / scale));
        }
    }
    arm(s, clock, anim_t, tx);
    changed
}

/// Steps the active session's [`Steady`] line by what its run reads as now without dirtying
/// `Tracked<Working>`. True only when the line's visible output (`(session, shown, heading)`)
/// changed; suppressed blips mutate pending settle timing inside `RefCell<Steady>` and return false.
fn step_steady<S: TimelineHost>(s: &S, clock: f64) -> bool {
    let seen = s.active_session_id().and_then(|id| crate::run_state::derive_raw(s, id).activity().map(|a| (id, a)));
    let detail = s.timeline_detail();
    let separate = detail.placement(crate::detail::Category::Thinking) == crate::detail::Placement::Separate;
    let holds = seen.is_some_and(|(id, a)| s.working_state().steady.borrow().holds_thinking(id, a, separate));
    let thought_folded = holds && seen.is_some_and(|(id, _)| crate::run_state::thought_folded_in_group(s, id, &detail));
    let subagents_awaited = seen.is_some_and(|(id, _)| s.subagents_awaited(id) > 0);
    // The heading only shows where thoughts group into the status line (`tail::turn_tail`).
    let heading = seen.filter(|(_, a)| *a == LiveActivity::Thinking).and_then(|(id, _)| {
        s.with_transcript(id, |t| crate::timeline::tail::grouped_live_thoughts(s, t, true, true, &detail).and_then(|lt| lt.heading)).flatten()
    });
    steady::step(
        &mut s.working_state().steady.borrow_mut(),
        steady::Event::Seen {
            active: seen,
            heading,
            now: clock,
            timing: Timing::of(s.knobs()),
            separate,
            thought_folded,
            subagents_awaited,
        },
    )
    .changed
}

fn pass_end(w: &Working) -> Option<f64> {
    match w.relabeled {
        Relabel::Finishing { end, .. } => Some(end),
        Relabel::Steady => None,
    }
}

fn relabeled<S: TimelineHost>(s: &S, w: &Working, session: &str, old: &'static str, new: &str, anim_t: f64) -> Relabel {
    let Some(since) = w.shimmer_since(session) else { return Relabel::Steady };
    relabel_band(s, w.relabeled, since, old, new, anim_t)
}

/// Asks `tx` to wake when the next fade finishes leaving, the finishing pass ends, or the status
/// line's waiting activity may show.
fn arm<S: TimelineHost>(s: &S, clock: f64, anim_t: f64, tx: &mut rune::Tx) {
    let w = s.working_state();
    let steady_wait = w.steady.borrow().due(Timing::of(s.knobs())).map(|d| (d - clock).max(0.0));
    let settle = match w.handoff {
        Handoff::Settling { deadline, .. } => Some(deadline),
        _ => None,
    };
    let scale = f64::from(w.effective_time_scale(s));
    let anim_wait = (scale > 0.0)
        .then(|| [w.fades.leaving_until(), pass_end(w), settle].into_iter().flatten().reduce(f64::min))
        .flatten()
        .map(|d| (d - anim_t).max(0.0) / scale);
    if let Some(wait) = [steady_wait, anim_wait].into_iter().flatten().reduce(f64::min).filter(|v| v.is_finite()) {
        let due = clock + wait;
        if let Some(armed) = w.wake_due.get()
            && armed > clock + 1e-6
            && armed <= due + 1e-6
            && armed - clock <= wait + 0.5
        {
            return;
        }
        w.wake_due.set(Some(due));
        tx.wake_after(std::time::Duration::from_secs_f64(wait));
    } else {
        w.wake_due.set(None);
    }
}

/// The label alone, as wide as its `words`, as Desktop's Working is. Hidden, it is drawn still:
/// its loops would keep waking frames. On the active session's last lane (`morph`) new words
/// take its one slot once the old are out ([`WordMorph`]), so it changes width only out of sight.
pub fn row<S: TimelineHost>(s: &S, p: &Pal, session: &str, live: bool, words: &'static str, drum_key: Option<&str>) -> El {
    let reduced_live = live && s.reduced_motion();
    let font = if reduced_live { UI_MED } else { UI };
    let Some(key) = drum_key else {
        let w = rune::text::measure(words, &[], font, None).0;
        return rune::row().w(w).h(LINE).center_y().child(label_str(s, p, session, live, true, words));
    };
    // Only the live face sweeps: it keeps one node across new words, so the light carries on
    // over them. A face rolling out is a fresh node whose loops would only wait unseen.
    opencode_ui::drum::Drum::new(format!("status/{key}"), words, font, p.muted)
        .pad_y((H - LINE) / 2.0)
        .reduced(s.reduced_motion())
        .face(&|w, is_live| label_str(s, p, session, live, is_live, w))
        .build()
}

/// Desktop's Working lane under a turn (`h-9 pt-3`): its row is the bottom 24 of 36.
/// Official's `StatusLane` (`timeline-next.css:523-541`) lays the 16 pt label flush at its top
/// gap without the extra 4 pt centering of a 24 pt box (`LANE_TEXT_TOP`).
pub const LANE_PAD: f32 = 12.0;
pub const LANE_TEXT_TOP: f32 = 11.0;
pub const H: f32 = 24.0;
pub const LANE: f32 = LANE_PAD + H;
/// The status line's height (`--line-height-compact`).
pub const LINE: f32 = 16.0;
/// Room remaining below the 16 pt status line inside `LANE` (36 - 11 - 16 = 9 pt).
pub const LANE_TEXT_BOTTOM: f32 = LANE - LANE_TEXT_TOP - LINE;
/// The lane's row (`timeline-status-lane`: flex, centred, 8 apart): the status line and what
/// sits beside it, the background hint's 24 pt button centred on the line and reaching 4 past it.
pub const ROW_TOP: f32 = LANE_TEXT_TOP - (H - LINE) / 2.0;

/// Desktop's reply Copy in that lane (`text-part-copy-wrapper`): a 20 pt square holding a 14 pt
/// glyph in its middle, 8 pt under the reply's last line, pulled 2 pt toward the text edge when
/// it leads the footer (`message-part.css:607-609`, `margin-inline-start: -2px`).
pub const COPY: f32 = 20.0;
pub const COPY_GLYPH: f32 = 14.0;
pub const COPY_AT: (f32, f32) = (-2.0, 8.0);


