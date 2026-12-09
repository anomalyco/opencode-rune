//! Subagent tile status presentation, tabular elapsed durations, and trailing metadata layout.

use rune::{Color, El, TextStyle, Transition, row, text};

use super::{SubagentStage, SubagentTimer, TileState, TileStatus};
use crate::palette::Pal;
use crate::style::UI;
use crate::subagent_card;

const TIME_FONT: TextStyle = TextStyle::new(12.0, 440.0).lh(16.0).features("\"tnum\", \"lnum\"");

/// Trailing status word placed in [`right_meta`].
#[derive(Clone, Copy, Debug)]
pub enum RightWord {
    /// Standoff status label (`Needs you`, `Failed`, or `Stopped` in `Today` mode): adds extra right margin without `·`.
    Alert(&'static str, Color),
    /// Quiet monochrome lifecycle label (`Done`, `Updated`, `Started`, `Stopped`): joins with `·`.
    Status(&'static str, Color),
}

impl RightWord {
    pub fn text(self) -> &'static str {
        match self {
            Self::Alert(w, _) | Self::Status(w, _) => w,
        }
    }
}

/// Resolved presentation for a subagent tile row under `status`.
pub struct SubagentPresentation {
    pub tile_state: TileState,
    pub inline_verb: Option<&'static str>,
    pub right_word: Option<RightWord>,
    pub a11y_word: &'static str,
}

pub fn present_subagent(
    p: &Pal,
    stage: SubagentStage,
    status: TileStatus,
    fallback_word: &'static str,
) -> SubagentPresentation {
    let quiet = |tile_state, word, a11y_word, today_alert, check_pip_label| {
        let (inline_verb, right_word) = match status {
            TileStatus::Today if today_alert => (None, Some(RightWord::Alert(word, p.muted))),
            TileStatus::RightLabel => (None, Some(RightWord::Status(word, p.muted))),
            TileStatus::CheckPip if check_pip_label => (None, Some(RightWord::Status(word, p.muted))),
            TileStatus::InlineVerb => (Some(word), None),
            TileStatus::Today | TileStatus::CheckPip => (None, None),
        };
        SubagentPresentation { tile_state, inline_verb, right_word, a11y_word }
    };

    match stage {
        SubagentStage::Waiting => {
            let w = opencode_i18n::t!("navigation.section.attention");
            SubagentPresentation {
                tile_state: TileState::Waiting,
                inline_verb: None,
                right_word: Some(RightWord::Alert(w, p.warning)),
                a11y_word: w,
            }
        }
        SubagentStage::Failed => {
            let w = opencode_i18n::t!("ui.toolErrorCard.failed");
            SubagentPresentation {
                tile_state: TileState::Failed,
                inline_verb: None,
                right_word: Some(RightWord::Alert(w, p.danger)),
                a11y_word: w,
            }
        }
        SubagentStage::Running => SubagentPresentation {
            tile_state: TileState::Running,
            inline_verb: None,
            right_word: None,
            a11y_word: fallback_word,
        },
        SubagentStage::RunningUpdated => {
            let w = opencode_i18n::t!("ui.timeline.subagent.updated");
            quiet(TileState::Running, w, w, false, true)
        }
        SubagentStage::Updated => {
            let w = opencode_i18n::t!("ui.timeline.subagent.updated");
            quiet(TileState::Updated, w, w, false, false)
        }
        SubagentStage::Started => {
            let w = opencode_i18n::t!("ui.timeline.event.started");
            quiet(TileState::Idle, w, w, false, false)
        }
        SubagentStage::Done => quiet(
            TileState::Done,
            opencode_i18n::t!("session.child.status.succeeded"),
            opencode_i18n::t!("ui.timeline.subagent.completed"),
            false,
            false,
        ),
        SubagentStage::Stopped => {
            let w = opencode_i18n::t!("ui.timeline.event.stopped");
            quiet(TileState::Stopped, w, w, true, true)
        }
    }
}

/// Resolved presentation for a finished background Code Mode script notice row under `status`,
/// matching subagent `Done` / `Failed` / `Stopped` rules across `Today`, `Right label`,
/// `Inline verb`, and `Check pip`.
pub fn present_script(
    p: &Pal,
    outcome: opencode_kit::model::Outcome,
    status: TileStatus,
) -> SubagentPresentation {
    use opencode_kit::model::Outcome;
    let stage = match outcome {
        Outcome::Completed => SubagentStage::Done,
        Outcome::Error => SubagentStage::Failed,
        Outcome::Cancelled => SubagentStage::Stopped,
    };
    present_subagent(p, stage, status, "")
}

fn format_duration(ms: i64, running: bool) -> String {
    let ms = ms.max(0);
    if !running && (100..10_000).contains(&ms) && (ms / 100) % 10 != 0 {
        return format!("{:.1}s", ms as f64 / 1000.0);
    }
    subagent_card::elapsed(ms)
}

fn format_coarse(ms: i64) -> String {
    let t = (ms / 1000).max(0);
    match t {
        0..10 => "<10s".to_owned(),
        10..60 => format!("{}s", (t / 10) * 10),
        60..3600 => format!("{}m", t / 60),
        _ => format!("{}h {:02}m", t / 3600, t / 60 % 60),
    }
}

/// Inputs for rendering a tile row's trailing elapsed time slot.
#[derive(Clone, Copy, Debug)]
pub struct TimeSpec<'a> {
    pub key: Option<&'a str>,
    pub ms: i64,
    pub running: bool,
    pub mode: SubagentTimer,
    pub reduced_motion: bool,
}

/// Tabular duration slot that hugs its natural width so `Explore · 1s` keeps symmetric spacing
/// around `·`, while the outer `right` container smoothly glides on `SLIDE` across digit jumps.
pub fn time_slot(p: &Pal, spec: TimeSpec<'_>) -> El {
    let coarse = spec.running && spec.mode == SubagentTimer::Coarse;
    let label = if coarse {
        format_coarse(spec.ms)
    } else {
        format_duration(spec.ms, spec.running)
    };
    let animate = !spec.reduced_motion;
    let body = if !coarse
        && spec.mode == SubagentTimer::Rolling
        && animate
        && let Some(key) = spec.key
    {
        let secs = spec.ms.max(0) as f64 / 1000.0;
        crate::odometer::odometer_end(key, label, secs, TIME_FONT, p.faint)
    } else {
        text(label).key("time").font(TIME_FONT).color(p.faint)
    };
    row()
        .key("time-slot")
        .justify_end()
        .center_y()
        .child(body)
}

/// Trailing metadata cluster: optional status word (`Needs you` / `Failed` / `Done` / `Updated` /
/// `Started` / `Stopped`), optional specialist agent name (`P3`: non-`General`), and optional
/// tabular elapsed time. In `SubagentTimer::Hidden`, a running timer (and its leading `·`
/// separator) hides at rest and reveals instantaneously on row hover/focus with zero layout shift.
pub fn right_meta(
    p: &Pal,
    word: Option<RightWord>,
    agent: Option<&str>,
    time: Option<TimeSpec<'_>>,
) -> Option<El> {
    right_meta_with(p, None, word, agent, time, false)
}

/// [`right_meta`] with opt-in smooth horizontal layout glide and `InlineSwap` status-word morphing.
pub fn right_meta_with(
    p: &Pal,
    word_key: Option<&str>,
    word: Option<RightWord>,
    agent: Option<&str>,
    time: Option<TimeSpec<'_>>,
    animate: bool,
) -> Option<El> {
    let agent = agent.filter(|a| !a.is_empty());
    if word.is_none() && agent.is_none() && time.is_none() {
        return None;
    }
    let slide = opencode_ui::roll::SLIDE;
    let fade = || Transition::opacity().springs(rune::SpringPair::new(slide, slide));
    let hide_time = time.is_some_and(|t| t.running && t.mode == SubagentTimer::Hidden);
    let mut r = row().key("right").gap(6.0).center_y().transition(Transition::none());
    if animate {
        r = r.animate_layout().animated_changes().motion(slide);
    }
    // Right-aligned metadata widens leftward from a fixed trailing edge: riding `r`'s trailing
    // edge keeps `time-tail` locked flush right while newly prepended `Failed` / `Needs you`
    // labels mount at their exact standoff slot without ever sliding through the timer.
    let build_word = |w: &'static str, ink: Color, trail: f32| -> El {
        let el = match word_key.filter(|_| animate) {
            Some(k) => opencode_ui::inline::InlineSwap::new(k, w, UI, ink).trail(trail).build(),
            None => {
                let t = text(w.to_owned()).key("word").font(UI).color(ink);
                if trail > 0.0 { t.mr(trail) } else { t }
            }
        };
        let el = if animate { el.transition(fade()) } else { el };
        el.ride_trailing()
    };
    let mut need_dot_before_time = false;
    if let Some(word) = word {
        match word {
            RightWord::Alert(w, ink) => {
                let trail = if agent.is_some() || time.is_some() { 4.0 } else { 0.0 };
                r = r.child(build_word(w, ink, trail));
            }
            RightWord::Status(w, ink) => {
                r = r.child(build_word(w, ink, 0.0));
                if agent.is_some() {
                    let sep = text("\u{00b7}").key("word-sep").font(UI).color(p.faint).ride_trailing();
                    r = r.child(if animate { sep.transition(fade()) } else { sep });
                } else if time.is_some() {
                    need_dot_before_time = true;
                }
            }
        }
    }
    if let Some(a) = agent {
        r = r.child(text(a.to_owned()).key("subagent-agent").font(UI).color(p.faint).ride_trailing());
        if time.is_some() {
            need_dot_before_time = true;
        }
    }
    if let Some(spec) = time {
        let mut tail = row().key("time-tail").gap(6.0).center_y().ride_trailing();
        if need_dot_before_time {
            let sep = text("\u{00b7}").key("sep").font(UI).color(p.faint);
            tail = tail.child(if animate { sep.transition(fade()) } else { sep });
        }
        tail = tail.child(time_slot(p, spec).ride_trailing());
        if hide_time {
            tail = tail.group_opacity(0.0, 1.0);
        }
        r = r.child(tail);
    }
    Some(r)
}
