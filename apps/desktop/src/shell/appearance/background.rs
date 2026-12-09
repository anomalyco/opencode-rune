//! Moving a run's blocking work to the background, as OpenCode Desktop does
//! (`session/requests/steer-background.ts`, `requests/model.ts`, `timeline/message-timeline.tsx`).
//!
//! A steer moves the run's blocking shells and subagents to the background, so the agent reads
//! it at its next step. The move follows admission: the steer already waits in the inbox when
//! the moved work ends the step. It reads the blocking work once admitted, so work that started
//! meanwhile moves too, and makes no call when nothing blocks. Nothing is claimed: the server
//! moves each job once and ignores repeats. A steer's move drops its errors; ⌃B and the "Move
//! to background" hint beside Working report theirs.

use std::collections::HashSet;

use rune::{Curve, Easing, El, KeyEvent, Tx, row, text};

use opencode_kit::client::Write;
use opencode_kit::model::{Part, ToolStatus};

use crate::palette::Pal;
use crate::view::UI_MED;
use crate::{App, Route, Source};

/// The hint's accessible label: "Press ⌃B to move running work to the background".
pub fn hint_label() -> String {
    opencode_i18n::t!("session.background.moveInline", keybind = crate::keymap::Bind::Background.label())
}
const HINT_H: f32 = 24.0;
/// How long the latest blocking call runs before the hint shows, counted from when the call
/// started blocking, so a quick command never flashes it and one already running on a tab you
/// switch to shows at once.
const HINT_DELAY_MS: i64 = 1000;
/// The hint's smooth enter and exit durations, in seconds.
const FADE_IN: f32 = 0.24;
const FADE_OUT: f32 = 0.18;
/// Subtle directional slide distance (points) emerging from beside the status words.
const SLIDE_X: f32 = 4.0;

pub struct Background {
    /// Steers sent while their session worked, by session and inbox id, until the server admits
    /// them.
    awaiting: HashSet<(String, String)>,
    /// The sessions the fixture's server moved work for, in order (`served.rs`).
    pub fixture_moves: Vec<String>,
    hint: Hint,
    /// The hint's opacity (`1.0` while [`Hint::Shown`]).
    opacity: rune::Live<f32>,
    /// Subtle directional offset emerging from beside the status word (`[0.0, 0.0]` while [`Hint::Shown`]).
    offset: rune::Live<[f32; 2]>,
}

impl Default for Background {
    fn default() -> Self {
        Self {
            awaiting: HashSet::default(),
            fixture_moves: Vec::new(),
            hint: Hint::default(),
            opacity: rune::Live::new(0.0),
            offset: rune::Live::new([-SLIDE_X, 0.0]),
        }
    }
}

/// Explicit state machine for the open session's `"Move to background ⌃B"` hint.
#[derive(Clone, Default, PartialEq)]
enum Hint {
    #[default]
    Hidden,
    /// Viewing `session` with no active blocking call, so a newly unblocked call (e.g. right
    /// after `permission.replied`) counts its 1000 ms delay from when it began blocking on screen,
    /// while switching from another session honors an already-running `started` timestamp.
    Idle { session: String },
    /// Waiting until `until` (ms) before revealing the hint for `part`. `fade_until > i64::MIN`
    /// keeps the element mounted while a previously shown hint finishes fading out.
    Waiting { session: String, part: String, until: i64, fade_until: i64 },
    /// Visibly shown beside the status word for `part`.
    Shown { session: String, part: String },
    /// No call blocks any more: the hint fades and glides out until `until`, then unmounts.
    Fading { session: String, until: i64 },
}

impl Hint {
    fn session(&self) -> Option<&str> {
        match self {
            Hint::Hidden => None,
            Hint::Idle { session }
            | Hint::Waiting { session, .. }
            | Hint::Shown { session, .. }
            | Hint::Fading { session, .. } => Some(session),
        }
    }

    fn visible(&self) -> bool {
        matches!(self, Hint::Shown { .. })
    }

    fn mounted(&self) -> bool {
        matches!(self, Hint::Waiting { .. } | Hint::Shown { .. } | Hint::Fading { .. })
    }
}

enum HintEvent<'a> {
    Seen {
        active: Option<&'a str>,
        latest: Option<(&'a str, &'a str, Option<i64>)>,
        now: i64,
        scale: f32,
    },
}

#[derive(Default)]
struct HintEffects {
    wake_ms: Option<i64>,
    /// Target visibility (`true` = shown, `false` = hidden) and whether to snap immediately.
    pose: Option<(bool, bool)>,
}

fn fade_out_ms(scale: f32) -> Option<i64> {
    (scale > 0.0).then(|| (f64::from(FADE_OUT) * 1000.0 / f64::from(scale)).ceil() as i64)
}

fn fade_deadline(now: i64, scale: f32) -> i64 {
    fade_out_ms(scale).map_or(i64::MAX, |ms| now.saturating_add(ms))
}

fn active_fade(until: i64, now: i64, scale: f32) -> Option<(i64, Option<i64>)> {
    if until == i64::MIN {
        return None;
    }
    let Some(ms) = fade_out_ms(scale) else {
        return Some((i64::MAX, None));
    };
    let deadline = if until == i64::MAX { now.saturating_add(ms) } else { until };
    (now < deadline).then_some((deadline, Some(deadline - now)))
}

fn rest_for(active: Option<&str>) -> Hint {
    match active {
        Some(s) => Hint::Idle { session: s.to_owned() },
        None => Hint::Hidden,
    }
}

fn step(state: &Hint, event: HintEvent<'_>) -> (Option<Hint>, HintEffects) {
    let HintEvent::Seen { active, latest, now, scale } = event;
    let same_open = state.session().is_some() && state.session() == active;

    let next = match (state, latest) {
        (Hint::Hidden, None) if active.is_none() => return (None, HintEffects::default()),
        (Hint::Idle { session }, None) if Some(session.as_str()) == active => {
            return (None, HintEffects::default());
        }
        (_, None) if !same_open => rest_for(active),
        (Hint::Hidden | Hint::Idle { .. }, None) => rest_for(active),
        (Hint::Waiting { session, fade_until, .. }, None) => {
            match active_fade(*fade_until, now, scale) {
                Some((until, _)) => Hint::Fading { session: session.clone(), until },
                None => rest_for(active),
            }
        }
        (Hint::Fading { session, until }, None) => match active_fade(*until, now, scale) {
            Some((new_until, wake_ms)) if new_until == *until => {
                return (None, HintEffects { wake_ms, ..HintEffects::default() });
            }
            Some((new_until, _)) => Hint::Fading { session: session.clone(), until: new_until },
            None => rest_for(active),
        },
        (Hint::Shown { session, .. }, None) => {
            Hint::Fading { session: session.clone(), until: fade_deadline(now, scale) }
        }
        (Hint::Shown { session, part }, Some((s, p, _))) if session == s && part == p => {
            return (None, HintEffects::default());
        }
        (Hint::Waiting { session, part, until, fade_until }, Some((s, p, _)))
            if session == s && part == p =>
        {
            if now >= *until {
                Hint::Shown { session: s.to_owned(), part: p.to_owned() }
            } else {
                let fade = active_fade(*fade_until, now, scale);
                let next_fade = fade.map_or(i64::MIN, |(d, _)| d);
                let show_wake = *until - now;
                let wake_ms = Some(fade.and_then(|(_, w)| w).map_or(show_wake, |fw| fw.min(show_wake)));
                if next_fade == *fade_until {
                    return (None, HintEffects { wake_ms, ..HintEffects::default() });
                }
                Hint::Waiting { session: s.to_owned(), part: p.to_owned(), until: *until, fade_until: next_fade }
            }
        }
        (_, Some((session, part, started))) => {
            // Switching tabs to an already-running session honors `started` (clamped to `now`
            // against fast remote server clocks); a call newly starting or unblocking on the open
            // session counts from `now`.
            let from = if state.session() == Some(session) {
                now
            } else {
                started.map_or(now, |t| t.min(now))
            };
            let until = from + HINT_DELAY_MS;
            let (session, part) = (session.to_owned(), part.to_owned());
            if now >= until {
                Hint::Shown { session, part }
            } else {
                let fade_until = if state.visible() && same_open {
                    fade_deadline(now, scale)
                } else if same_open
                    && let Hint::Waiting { fade_until: prev, .. } | Hint::Fading { until: prev, .. } = state
                    && let Some((d, _)) = active_fade(*prev, now, scale)
                {
                    d
                } else {
                    i64::MIN
                };
                Hint::Waiting { session, part, until, fade_until }
            }
        }
    };

    let wake_ms = match &next {
        Hint::Waiting { until, fade_until, .. } => {
            let show_wake = until - now;
            let fade_wake = active_fade(*fade_until, now, scale).and_then(|(_, w)| w);
            Some(fade_wake.map_or(show_wake, |fw| fw.min(show_wake)))
        }
        Hint::Fading { until, .. } => active_fade(*until, now, scale).and_then(|(_, w)| w),
        Hint::Hidden | Hint::Idle { .. } | Hint::Shown { .. } => None,
    };
    let snap = !same_open || (!state.mounted() && next.visible());
    let pose = (snap || next.visible() != state.visible()).then_some((next.visible(), snap));
    ((next != *state).then_some(next), HintEffects { wake_ms, pose })
}

fn hidden_offset() -> [f32; 2] {
    let dir = if opencode_i18n::direction() == opencode_i18n::Direction::Rtl { 1.0 } else { -1.0 };
    [dir * SLIDE_X, 0.0]
}

/// After the frame's events: moves the hint's machine on for the open session. True when the
/// hint's visibility changed.
pub fn poll(s: &mut App, tx: &mut Tx) -> bool {
    let active = match &*s.route {
        Route::Session { id, .. } => Some(id.as_str()),
        _ => None,
    };
    let latest = active.and_then(|id| last_blocking(s, id).map(|(part, started)| (id, part, started)));
    let prev_mounted = s.appearance_state.background.hint.mounted();
    let prev_visible = s.appearance_state.background.hint.visible();
    let scale = s.timeline_fx.working.effective_time_scale(s);
    let (next, fx) = step(
        &s.appearance_state.background.hint,
        HintEvent::Seen { active, latest, now: *s.now_ms, scale },
    );
    if let Some(ms) = fx.wake_ms {
        tx.wake_after(std::time::Duration::from_millis(ms.max(0) as u64));
    }
    let reduced = *s.appearance_state.reduced_motion;
    if let Some((shown, snap)) = fx.pose {
        let bg = &s.appearance_state.background;
        let to_alpha = if shown { 1.0 } else { 0.0 };
        let away = hidden_offset();
        if snap || reduced {
            let _ = bg.opacity.snap(to_alpha);
            let _ = bg.offset.snap(if shown || reduced { [0.0, 0.0] } else { away });
        } else {
            if shown && !prev_visible {
                let _ = bg.offset.snap(away);
            }
            let _ = bg.opacity.set(to_alpha);
            let _ = bg.offset.set(if shown { [0.0, 0.0] } else { away });
        }
    } else if !prev_mounted
        && next.as_ref().is_some_and(Hint::mounted)
        && !next.as_ref().is_some_and(Hint::visible)
    {
        let bg = &s.appearance_state.background;
        let _ = bg.opacity.snap(0.0);
        let _ = bg.offset.snap(if reduced { [0.0, 0.0] } else { hidden_offset() });
    }
    let visual_changed = next.as_ref().is_some_and(|n| n.mounted() != prev_mounted || n.visible() != prev_visible);
    if let Some(hint) = next {
        s.appearance_state.background.hint = hint;
    }
    visual_changed
}

fn iter_blocking<'a>(s: &'a App, session: &str) -> impl DoubleEndedIterator<Item = (&'a str, Option<i64>)> {
    let allowed = s.root_of(session) == session
        && !s.stops.has(session)
        && s.session_busy(session)
        && session_view::TimelineHost::session_waiting(s, session).is_none();
    allowed
        .then(|| rune::Tracked::untracked(&s.transcripts).get(session)?.open_reply())
        .flatten()
        .into_iter()
        .flat_map(|reply| &reply.parts)
        .filter_map(|p| match p {
            Part::Tool(t)
                if t.status == ToolStatus::Running
                    && (t.name == "shell"
                        || (t.name == "execute"
                            && t.payload.summary().meta_background == Some(true))) =>
            {
                Some((&*t.id, t.payload.summary().ran()))
            }
            _ => None,
        })
}

/// The session's blocking work: the running shell calls and backgroundable Code Mode scripts
/// (`metadata.background == true`) of its latest unfinished reply, by part id
/// (`requests/background.ts`'s `blocking`, anomalyco/opencode#63391, #64790). Subagents always
/// run in the background, a subagent's own session has no blocking moves, and a session paused
/// on a user permission or question is waiting on the user rather than backgroundable work.
pub fn blocking(s: &App, session: &str) -> Vec<String> {
    iter_blocking(s, session).map(|(id, _)| id.to_owned()).collect()
}

/// The session's latest blocking call and when it started running, with no heap allocation.
fn last_blocking<'a>(s: &'a App, session: &str) -> Option<(&'a str, Option<i64>)> {
    iter_blocking(s, session).next_back()
}

impl App {
    /// Steer `id` went to `session` while it worked: once the server admits it, it moves the
    /// blocking work. The fixture admits at once.
    pub fn steered(&mut self, session: &str, id: &str) {
        match *self.source {
            Source::Fixture => {
                self.move_blocking(session, true);
            }
            Source::Live { .. } => {
                self.appearance_state.background.awaiting.insert((session.to_owned(), id.to_owned()));
            }
        }
    }

    pub fn steer_reverted(&mut self, session: &str, id: &str) {
        self.appearance_state.background.awaiting.remove(&(session.to_owned(), id.to_owned()));
    }

    /// ⌃B and the hint: moves the open session's blocking work, reporting a failure.
    pub fn move_to_background(&mut self, tx: &mut Tx) -> bool {
        let Route::Session { id, .. } = (*self.route).clone() else { return false };
        tx.instant();
        self.move_blocking(&id, false)
    }

    fn move_blocking(&mut self, session: &str, quiet: bool) -> bool {
        let parts = blocking(self, session);
        if parts.is_empty() {
            return false;
        }
        match *self.source {
            Source::Fixture => {
                self.fixture_background(session, &parts);
                true
            }
            Source::Live { .. } => self.write(Write::Background { session: session.to_owned(), quiet }),
        }
    }
}

/// `session.inbox.*`: the server admitted a steer this app sent (`enqueued`, or a queued prompt
/// turned into a steer), so its move runs now.
pub fn admitted(s: &mut App, ty: &str, data: &serde_json::Value, sid: &str) {
    let Some(id) = data["inboxID"].as_str() else { return };
    let key = (sid.to_owned(), id.to_owned());
    match ty {
        "session.inbox.enqueued" | "session.inbox.delivery.changed" if data["delivery"].as_str() != Some("queue") && data["item"]["delivery"].as_str() != Some("queue") => {
            if s.appearance_state.background.awaiting.remove(&key) {
                s.move_blocking(sid, true);
            }
        }
        "session.inbox.delivered" | "session.inbox.cancelled" => {
            s.appearance_state.background.awaiting.remove(&key);
        }
        _ => {}
    }
}

/// ⌃B, Desktop's `session.background` keybind, while the open session has blocking work.
pub fn key(s: &mut App, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if !crate::keymap::Bind::Background.matches_tx(ev, tx) {
        return false;
    }
    let Route::Session { id, .. } = (*s.route).clone() else { return false };
    if last_blocking(s, &id).is_none() {
        return false;
    }
    s.move_to_background(tx);
    true
}

fn hint_mounted(s: &App, session: &str) -> bool {
    match &s.appearance_state.background.hint {
        Hint::Waiting { session: at, part, fade_until, .. } => {
            at == session
                && (*fade_until > i64::MIN
                    || last_blocking(s, session).is_some_and(|(id, _)| id == part))
        }
        Hint::Shown { session: at, part } => {
            at == session && last_blocking(s, session).is_some_and(|(id, _)| id == part)
        }
        Hint::Fading { session: at, .. } => at == session,
        Hint::Hidden | Hint::Idle { .. } => false,
    }
}

/// Version stamp for `"Move to background ⌃B"` in `RowContent::TurnTail`.
pub fn hint_version(s: &App, session: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    if !hint_mounted(s, session) {
        return 0;
    }
    let mut h = std::hash::DefaultHasher::new();
    (1u8, s.appearance_state.background.hint.visible(), crate::keymap::overrides::version()).hash(&mut h);
    h.finish().max(1)
}

pub fn hint(s: &App, p: &Pal, session: &str, lane: bool) -> Option<El> {
    if !lane || !hint_mounted(s, session) {
        return None;
    }
    let bg = &s.appearance_state.background;
    let opacity = bg
        .opacity
        .smooth_with(Curve::tween(FADE_IN, Easing::EASE_OUT))
        .rest_with(Curve::tween(FADE_OUT, Easing::EXIT));
    let offset = bg
        .offset
        .smooth_with(opencode_ui::roll::SLIDE)
        .rest_with(Curve::tween(FADE_OUT, Easing::EXIT));
    let hint = row()
        .key("background-hint")
        .role("button")
        .label(hint_label())
        .h(HINT_H)
        .px(9.0)
        .gap(6.0)
        .center_y()
        .radius(4.0)
        .width_leads()
        .hover(p.hover)
        .press(p.pressed)
        .hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
        .live_opacity(opacity)
        .live_offset(offset)
        .on_press(|s: &mut App, tx: &mut Tx| {
            s.move_to_background(tx);
        })
        .child(text(opencode_i18n::t!("session.background.moveRunning")).font(UI_MED).color(p.faint))
        .child(opencode_ui::keycap::chord(p, crate::keymap::Bind::Background.keycaps(), opencode_ui::keycap::Size::Sm, opencode_ui::keycap::Tone::Row));
    Some(if bg.hint.visible() { hint } else { hint.inert().a11y_hidden() })
}