//! Unified `22 pt` squircle outline icon tiles with corner status pips and tabular right-hand
//! metadata for standalone timeline event rows (`Settings › Experimental › Timeline icon tiles`).
//!
//! Glyphs come from `icon-lab` through `renderRune`: `Kind::Mono` bodies, `currentColor` only,
//! zero `<mask>`, zero `#hex`. Running, updated, started, stopped, and done stay strictly
//! monochrome; only Failed (`p.danger`) and Needs you (`p.warning`) take semantic colour.

use std::cell::Cell;
use std::sync::OnceLock;

use rune::{Color, Cycle, Easing, El, Icon, LoopSpec, TextStyle, Transition, el, icon, row, text};
use rune_knobs::Knobs;

use crate::palette::Pal;
use crate::style::UI;
use crate::subagent_card;

pub const ROW_H: f32 = 28.0;
/// Horizontal gap between the `22 pt` tile slot and the row's label/title, matching untiled
/// `subagent_classic`'s `8 pt` gap while still leaving `6 pt` clear past the widest corner pip.
pub const TILE_GAP: f32 = 8.0;
/// Vertical inset from `ROW_H` to the `22 pt` squircle tile's top and bottom edges (`(28 - 22) / 2`).
pub const TILE_INSET: f32 = (ROW_H - SIZE) / 2.0;
pub const CODE_LINE: TextStyle = TextStyle::new(13.0, 440.0).mono().lh(16.0).tracking(-0.04);

const SIZE: f32 = 22.0;
const GLYPH: f32 = 14.0;
const RX: f32 = 6.5;
const PIP: f32 = 8.0;
const PIP_CENTER: f32 = 20.0;
const HALO: f32 = 1.5;

const SOFT_DOT: f32 = 5.0;
const GRID_DOT: f32 = 2.5;
const GRID_GAP: f32 = 1.25;
const GRID_BOX: f32 = GRID_DOT * 2.0 + GRID_GAP;
const GRID_CENTER: f32 = 19.75;

const SHEEN_PERIOD: f64 = 2.4;
const SHEEN_BAND: f32 = 14.0;
const SHEEN_SOFT: f32 = 7.0;
const SHEEN_STAGGER_S: f64 = 0.42;
/// Smoothstep travel across the tile in the first 42% (~1.0 s) of `SHEEN_PERIOD`, then calm rest.
const SHEEN_TRAVEL: &[[f32; 2]] = &[
    [0.0, 0.0],
    [0.0525, 0.043],
    [0.105, 0.156],
    [0.1575, 0.316],
    [0.21, 0.5],
    [0.2625, 0.684],
    [0.315, 0.844],
    [0.3675, 0.957],
    [0.42, 1.0],
    [1.0, 1.0],
];

const BREATH_PERIOD: f32 = 2.6;
const DOT_PERIOD: f32 = 2.2;
const GRID_PERIOD: f32 = 1.6;

const TIME_FONT: TextStyle = TextStyle::new(12.0, 440.0).lh(16.0).features("\"tnum\", \"lnum\"");

/// Which standalone event row a tile leads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TileKind {
    Subagent,
    Script,
    Shell,
    Rule,
}

/// Lifecycle state shown on the tile's glyph ink and bottom-right corner pip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TileState {
    Idle,
    Running,
    Updated,
    Done,
    Stopped,
    Waiting,
    Failed,
}

impl TileState {
    fn active_ink(self) -> bool {
        matches!(self, Self::Idle | Self::Running | Self::Updated | Self::Waiting | Self::Failed)
    }
}

/// Explicit subagent event lifecycle resolved before applying [`TileStatus`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubagentStage {
    Running,
    RunningUpdated,
    Updated,
    Started,
    Done,
    Stopped,
    Waiting,
    Failed,
}

/// How the `22 pt` squircle frames its `14 pt` outline glyph.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TileFrame {
    /// Quiet borderless whisper surface fill (`S3`, default).
    Whisper,
    /// Hairline `1 pt` border ring with no fill (`S1`).
    Border,
}

/// How running icon tiles show live activity (all strictly monochrome).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TileRunning {
    CornerSpinner,
    SheenSweep,
    BorderBreath,
    SoftDot,
    MicroGrid,
    Calm,
}

/// How running subagent elapsed durations update in the right column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubagentTimer {
    Snap,
    Rolling,
    Coarse,
    Hidden,
}

/// How non-running (and `Updated`) subagent tile states read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TileStatus {
    Today,
    RightLabel,
    InlineVerb,
    CheckPip,
}

/// Snapshot of tile appearance knobs and per-row animation context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TileOpts {
    pub frame: TileFrame,
    pub running: TileRunning,
    pub timer: SubagentTimer,
    pub status: TileStatus,
    pub stagger: usize,
    pub reduced_motion: bool,
}

impl TileOpts {
    pub fn from_knobs(knobs: &Knobs, stagger: usize, reduced_motion: bool) -> Self {
        Self {
            frame: frame_of(knobs),
            running: running_of(knobs),
            timer: timer_of(knobs),
            status: status_of(knobs),
            stagger,
            reduced_motion,
        }
    }
}

pub fn frame_of(knobs: &Knobs) -> TileFrame {
    if knobs.get(&crate::knobs::TILE_STYLE).round() as usize == 1 {
        TileFrame::Border
    } else {
        TileFrame::Whisper
    }
}

pub fn running_of(knobs: &Knobs) -> TileRunning {
    match knobs.get(&crate::knobs::TILE_RUNNING).round() as usize {
        1 => TileRunning::SheenSweep,
        2 => TileRunning::BorderBreath,
        3 => TileRunning::SoftDot,
        4 => TileRunning::MicroGrid,
        5 => TileRunning::Calm,
        _ => TileRunning::CornerSpinner,
    }
}

pub fn timer_of(knobs: &Knobs) -> SubagentTimer {
    match knobs.get(&crate::knobs::SUBAGENT_TIMER).round() as usize {
        1 => SubagentTimer::Rolling,
        2 => SubagentTimer::Coarse,
        3 => SubagentTimer::Hidden,
        _ => SubagentTimer::Snap,
    }
}

pub fn status_of(knobs: &Knobs) -> TileStatus {
    match knobs.get(&crate::knobs::TILE_STATUS).round() as usize {
        1 => TileStatus::RightLabel,
        2 => TileStatus::InlineVerb,
        3 => TileStatus::CheckPip,
        _ => TileStatus::Today,
    }
}

/// Packed stamp of all 4 tile knobs for `TurnStamp` row-memo invalidation.
pub fn knobs_stamp(knobs: &Knobs) -> u16 {
    (frame_of(knobs) as u16)
        | ((running_of(knobs) as u16) << 2)
        | ((timer_of(knobs) as u16) << 6)
        | ((status_of(knobs) as u16) << 9)
}

/// Quantizes `ms` for `subagent_row_stamp` so `Coarse` mode skips wasted 1 Hz row rebuilds.
pub fn stamp_ms(knobs: &Knobs, ms: Option<i64>, running: bool) -> Option<i64> {
    let ms = ms?;
    if running && timer_of(knobs) == SubagentTimer::Coarse {
        let clamped = ms.max(0);
        let bucket = if clamped < 60_000 { 10_000 } else { 60_000 };
        Some((clamped / bucket) * bucket)
    } else {
        Some(ms)
    }
}

/// Trailing status word placed in [`right_meta`].
#[derive(Clone, Copy, Debug)]
pub enum RightWord {
    /// Semantic attention/failure label (`Needs you`, `Failed`): stands off with extra right margin.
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
    let t_waiting = opencode_i18n::t!("navigation.section.attention");
    let t_failed = opencode_i18n::t!("ui.toolErrorCard.failed");
    let t_stopped = opencode_i18n::t!("ui.timeline.event.stopped");
    let t_updated = opencode_i18n::t!("ui.timeline.subagent.updated");
    let t_started = opencode_i18n::t!("ui.timeline.event.started");
    let t_done = opencode_i18n::t!("session.child.status.succeeded");
    let t_completed = opencode_i18n::t!("ui.timeline.subagent.completed");

    let tile_state = match stage {
        SubagentStage::Running | SubagentStage::RunningUpdated => TileState::Running,
        SubagentStage::Updated => TileState::Updated,
        SubagentStage::Started => TileState::Idle,
        SubagentStage::Done => TileState::Done,
        SubagentStage::Stopped => TileState::Stopped,
        SubagentStage::Waiting => TileState::Waiting,
        SubagentStage::Failed => TileState::Failed,
    };

    let (inline_verb, right_word, a11y_word) = match stage {
        SubagentStage::Waiting => (None, Some(RightWord::Alert(t_waiting, p.warning)), t_waiting),
        SubagentStage::Failed => (None, Some(RightWord::Alert(t_failed, p.danger)), t_failed),
        SubagentStage::Running => (None, None, fallback_word),
        SubagentStage::RunningUpdated => match status {
            TileStatus::Today => (None, None, t_updated),
            TileStatus::RightLabel | TileStatus::CheckPip => {
                (None, Some(RightWord::Status(t_updated, p.muted)), t_updated)
            }
            TileStatus::InlineVerb => (Some(t_updated), None, t_updated),
        },
        SubagentStage::Updated => match status {
            TileStatus::Today | TileStatus::CheckPip => (None, None, t_updated),
            TileStatus::RightLabel => (None, Some(RightWord::Status(t_updated, p.muted)), t_updated),
            TileStatus::InlineVerb => (Some(t_updated), None, t_updated),
        },
        SubagentStage::Started => match status {
            TileStatus::Today | TileStatus::CheckPip => (None, None, t_started),
            TileStatus::RightLabel => (None, Some(RightWord::Status(t_started, p.muted)), t_started),
            TileStatus::InlineVerb => (Some(t_started), None, t_started),
        },
        SubagentStage::Done => match status {
            TileStatus::Today | TileStatus::CheckPip => (None, None, t_completed),
            TileStatus::RightLabel => (None, Some(RightWord::Status(t_done, p.muted)), t_completed),
            TileStatus::InlineVerb => (Some(t_done), None, t_completed),
        },
        SubagentStage::Stopped => match status {
            TileStatus::InlineVerb => (Some(t_stopped), None, t_stopped),
            TileStatus::Today | TileStatus::RightLabel | TileStatus::CheckPip => {
                (None, Some(RightWord::Status(t_stopped, p.muted)), t_stopped)
            }
        },
    };

    SubagentPresentation { tile_state, inline_verb, right_word, a11y_word }
}

pub static ANTENNA_TWIN_O_14: Icon = Icon {
    name: "tiles-antenna-twin-14",
    view: 14.0,
    body: r#"<g fill="none" stroke="currentColor" stroke-width="1" stroke-linecap="round" stroke-linejoin="round"><path d="M2.5 6.333A2.333 2.333 0 0 1 4.833 4L9.167 4A2.333 2.333 0 0 1 11.5 6.333L11.5 9.167A2.333 2.333 0 0 1 9.167 11.5L4.833 11.5A2.333 2.333 0 0 1 2.5 9.167Z"/><path d="M5 4L4 1.5"/><path d="M9 4L10 1.5"/><path d="M5.5 6.5L5.5 8.5"/><path d="M8.5 6.5L8.5 8.5"/><path d="M5.339 3.5L5.79 3.5L5.691 3.493L5.594 3.471L5.502 3.435L5.416 3.385L5.338 3.324L5.271 3.252L5.214 3.17L5.171 3.081Z" fill="currentColor" stroke="none"/><path d="M8.661 3.5L8.21 3.5L8.309 3.493L8.406 3.471L8.498 3.435L8.584 3.385L8.662 3.324L8.729 3.252L8.786 3.17L8.829 3.081Z" fill="currentColor" stroke="none"/></g>"#,
};

pub static BOLT_SF_F_14: Icon = Icon {
    name: "tiles-bolt-sf-filled-14",
    view: 14.0,
    body: r#"<g fill="none" stroke="currentColor" stroke-width="1" stroke-linecap="round" stroke-linejoin="round"><path d="M7.472 1.735L3.345 7.562Q3.319 7.6 3.263 7.661Q2.959 8 3.593 8L5.882 8Q6.708 8 6.606 8.986L6.211 12.142Q6.125 12.833 6.528 12.265L10.655 6.438Q10.681 6.4 10.737 6.339Q11.041 6 10.407 6L8.118 6Q7.292 6 7.394 5.014L7.789 1.859Q7.875 1.167 7.472 1.735Z" fill="currentColor"/></g>"#,
};

pub static PROMPT_O_14: Icon = Icon {
    name: "tiles-prompt-14",
    view: 14.0,
    body: r#"<g fill="none" stroke="currentColor" stroke-width="1" stroke-linecap="round" stroke-linejoin="round"><path d="M3 2.5L6.433 5.718A0.729 0.729 0 0 1 6.433 6.782L3 10"/><path d="M8 10L12.5 10"/></g>"#,
};

pub static SHIELD_CHECK_O_14: Icon = Icon {
    name: "tiles-shield-check-14",
    view: 14.0,
    body: r#"<g fill="none" stroke="currentColor" stroke-width="1" stroke-linecap="round" stroke-linejoin="round"><path d="M7.264 1.561L11.035 3.028Q11.5 3.208 11.5 3.707L11.5 6.417Q11.5 10.362 7.299 12.401Q7 12.547 6.701 12.401Q2.5 10.362 2.5 6.417L2.5 3.707Q2.5 3.208 2.965 3.028L6.736 1.561Q7 1.458 7.264 1.561Z"/><path d="M5 7L6.056 7.704A0.729 0.729 0 0 0 6.916 7.667L9 6"/></g>"#,
};

static RUN_RING: Icon = Icon {
    name: "tiles-pip-running-ring",
    view: 8.0,
    body: r#"<circle cx="4" cy="4" r="3.25" fill="none" stroke="currentColor" stroke-width="1.5"/>"#,
};

static RUN_ARC: Icon = Icon {
    name: "tiles-pip-running-arc",
    view: 8.0,
    body: r#"<path d="M4 0.75A3.25 3.25 0 0 1 6.815 5.625" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/>"#,
};

static DONE_CHECK: Icon = Icon {
    name: "tiles-pip-done-check",
    view: 8.0,
    body: r#"<path d="M1.4 4.25L3.15 6L6.6 2.2" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/>"#,
};

static UPDATE_RING: Icon = Icon {
    name: "tiles-pip-updated-ring",
    view: 8.0,
    body: r#"<circle cx="4" cy="4" r="2.75" fill="none" stroke="currentColor" stroke-width="1.35"/><circle cx="4" cy="4" r="1.1" fill="currentColor"/>"#,
};

pub fn ring_ink(p: &Pal) -> Color {
    p.text.alpha(if p.dark { 0.17 } else { 0.15 })
}

pub fn tint_ink(p: &Pal) -> Color {
    p.text.alpha(if p.dark { 0.075 } else { 0.06 })
}

pub fn glyph_of(kind: TileKind) -> &'static Icon {
    match kind {
        TileKind::Subagent => &ANTENNA_TWIN_O_14,
        TileKind::Script => &BOLT_SF_F_14,
        TileKind::Shell => &PROMPT_O_14,
        TileKind::Rule => &SHIELD_CHECK_O_14,
    }
}

fn cosine_stops(low: f32, high: f32) -> &'static [(f32, f32)] {
    const N: usize = 36;
    let stops: Vec<(f32, f32)> = (0..=N)
        .map(|k| {
            let x = k as f32 / N as f32;
            let w = 0.5 - 0.5 * (std::f32::consts::TAU * x).cos();
            (x, low + (high - low) * w)
        })
        .collect();
    Box::leak(stops.into_boxed_slice())
}

fn breath_cycle(stagger: usize) -> Cycle {
    static STOPS: OnceLock<&'static [(f32, f32)]> = OnceLock::new();
    let stops = *STOPS.get_or_init(|| cosine_stops(0.14, 1.0));
    Cycle {
        period: BREATH_PERIOD,
        phase: ((stagger % 4) as f32) * 0.22,
        stops,
        still: 0.62,
        fps: Cycle::DISPLAY_RATE,
    }
}

fn dot_cycle(stagger: usize) -> Cycle {
    static STOPS: OnceLock<&'static [(f32, f32)]> = OnceLock::new();
    let stops = *STOPS.get_or_init(|| cosine_stops(0.26, 0.96));
    Cycle {
        period: DOT_PERIOD,
        phase: ((stagger % 4) as f32) * 0.20,
        stops,
        still: 0.72,
        fps: Cycle::DISPLAY_RATE,
    }
}

fn grid_stops() -> &'static [(f32, f32)] {
    static STOPS: OnceLock<&'static [(f32, f32)]> = OnceLock::new();
    *STOPS.get_or_init(|| {
        const N: usize = 40;
        const WIDTH: f32 = 0.42;
        const LOW: f32 = 0.20;
        const HIGH: f32 = 0.96;
        let stops: Vec<(f32, f32)> = (0..=N)
            .map(|k| {
                let x = k as f32 / N as f32;
                let hump = if x < WIDTH {
                    0.5 - 0.5 * (std::f32::consts::TAU * x / WIDTH).cos()
                } else {
                    0.0
                };
                (x, LOW + (HIGH - LOW) * hump)
            })
            .collect();
        Box::leak(stops.into_boxed_slice())
    })
}

fn micro_grid(p: &Pal, stagger: usize, reduced_motion: bool) -> El {
    // Non-rotational diagonal/raster step order (TL -> BR -> TR -> BL) so 4 stacked rows never swirl.
    const ORDER: [(usize, f32, f32, f32); 4] = [
        (0, 0.0, 0.0, 0.78),
        (2, GRID_DOT + GRID_GAP, 0.0, 0.26),
        (3, 0.0, GRID_DOT + GRID_GAP, 0.26),
        (1, GRID_DOT + GRID_GAP, GRID_DOT + GRID_GAP, 0.78),
    ];
    let stops = grid_stops();
    let base_phase = ((stagger % 4) as f32) * 0.22;
    let mut g = el().key("micro-grid").size(GRID_BOX, GRID_BOX).pixel_snap(false);
    for (k, (step, x, y, still)) in ORDER.into_iter().enumerate() {
        let mut px = el()
            .key(format!("g{k}"))
            .absolute(x, y)
            .size(GRID_DOT, GRID_DOT)
            .radius(0.6)
            .fill(p.icon)
            .a11y_hidden();
        px = if reduced_motion {
            px.opacity(still)
        } else {
            px.cycle(Cycle {
                period: GRID_PERIOD,
                phase: (base_phase + step as f32 * 0.25).rem_euclid(1.0),
                stops,
                still,
                fps: Cycle::DISPLAY_RATE,
            })
        };
        g = g.child(px);
    }
    g
}

fn badge_wrap(p: &Pal, top: f32, cx: f32, size: f32, radius: f32, inner: El) -> El {
    let outer = size + HALO * 2.0;
    let half = outer / 2.0;
    el().key("pip")
        .pin(Some(cx - half), Some(top + cx - half), None, None)
        .size(outer, outer)
        .radius(radius)
        .fill(p.bg_base)
        .center()
        .child(inner)
}

fn corner_badge(p: &Pal, opts: TileOpts, kind: TileKind, state: TileState, top: f32) -> Option<El> {
    let dot = |c: Color| {
        badge_wrap(
            p,
            top,
            PIP_CENTER,
            PIP,
            PIP / 2.0 + HALO,
            el().size(PIP, PIP).radius(PIP / 2.0).fill(c),
        )
    };
    match state {
        TileState::Waiting => Some(dot(p.warning)),
        TileState::Failed => Some(dot(p.danger)),
        TileState::Running => match opts.running {
            TileRunning::CornerSpinner => {
                let mut arc = icon(&RUN_ARC, PIP).key("arc").absolute(0.0, 0.0).color(p.icon);
                if !opts.reduced_motion {
                    arc = arc.looping(LoopSpec::rotation(0.9));
                }
                let inner = el()
                    .size(PIP, PIP)
                    .child(icon(&RUN_RING, PIP).key("ring").absolute(0.0, 0.0).color(p.icon).opacity(0.28))
                    .child(arc);
                Some(badge_wrap(p, top, PIP_CENTER, PIP, PIP / 2.0 + HALO, inner))
            }
            TileRunning::SoftDot => {
                let mut d = el()
                    .key("soft-dot")
                    .size(SOFT_DOT, SOFT_DOT)
                    .radius(SOFT_DOT / 2.0)
                    .fill(p.icon)
                    .a11y_hidden();
                d = if opts.reduced_motion {
                    d.opacity(0.72)
                } else {
                    d.cycle(dot_cycle(opts.stagger))
                };
                Some(badge_wrap(p, top, PIP_CENTER, SOFT_DOT, SOFT_DOT / 2.0 + HALO, d))
            }
            TileRunning::MicroGrid => Some(badge_wrap(
                p,
                top,
                GRID_CENTER,
                GRID_BOX,
                2.6,
                micro_grid(p, opts.stagger, opts.reduced_motion),
            )),
            TileRunning::SheenSweep | TileRunning::BorderBreath | TileRunning::Calm => None,
        },
        TileState::Done if opts.status == TileStatus::CheckPip && kind == TileKind::Subagent => {
            let chk = icon(&DONE_CHECK, PIP).key("done-check").color(p.icon).opacity(0.78);
            Some(badge_wrap(p, top, PIP_CENTER, PIP, PIP / 2.0 + HALO, chk))
        }
        TileState::Updated if opts.status == TileStatus::CheckPip && kind == TileKind::Subagent => {
            let upd = icon(&UPDATE_RING, PIP).key("upd-ring").color(p.icon).opacity(0.78);
            Some(badge_wrap(p, top, PIP_CENTER, PIP, PIP / 2.0 + HALO, upd))
        }
        TileState::Stopped if opts.status == TileStatus::CheckPip && kind == TileKind::Subagent => {
            let sq = el().key("stop-sq").size(5.0, 5.0).radius(1.1).fill(p.icon_muted);
            Some(badge_wrap(p, top, PIP_CENTER, 5.0, 2.2, sq))
        }
        TileState::Idle | TileState::Updated | TileState::Done | TileState::Stopped => None,
    }
}

fn sheen_layer(p: &Pal, opts: TileOpts) -> El {
    if opts.reduced_motion {
        let rim = p.text.alpha(if p.dark { 0.16 } else { 0.14 });
        return el().key("sheen-static").absolute(0.0, 0.0).size(SIZE, SIZE).radius(RX).border(1.0, rim).inert().a11y_hidden();
    }
    // Monochrome band: soft white in dark mode; soft neutral ink in light mode so it reads on both
    // Whisper and transparent Border tiles without washing out against white `bg_base`.
    let light = if p.dark {
        Color::WHITE.alpha(0.18)
    } else {
        p.text.alpha(0.11)
    };
    let mut spec = LoopSpec::slide(SHEEN_PERIOD, [-1.0, 0.0], [SIZE / SHEEN_BAND, 0.0])
        .easing(Easing::Piecewise(SHEEN_TRAVEL));
    spec.delay = (opts.stagger % 4) as f64 * SHEEN_STAGGER_S;
    el().key("sheen")
        .absolute(0.0, 0.0)
        .w(SHEEN_BAND)
        .h(SIZE)
        .clip_fade(SHEEN_SOFT, 0.0, SHEEN_SOFT, 0.0)
        .unmirrored()
        .inert()
        .a11y_hidden()
        .looping(spec)
        .child(el().w_full().h_full().fill(light))
}

fn breath_layer(p: &Pal, opts: TileOpts) -> El {
    let peak = p.text.alpha(if p.dark { 0.44 } else { 0.34 });
    let ring = el()
        .key("breath")
        .absolute(0.0, 0.0)
        .size(SIZE, SIZE)
        .radius(RX)
        .border(1.0, peak)
        .inert()
        .a11y_hidden();
    if opts.reduced_motion {
        ring.opacity(0.62)
    } else {
        ring.cycle(breath_cycle(opts.stagger))
    }
}

fn face(p: &Pal, opts: TileOpts, kind: TileKind, state: TileState) -> El {
    let ink = if state.active_ink() { p.icon } else { p.icon_muted };
    let mut t = el().key("tile").size(SIZE, SIZE).radius(RX).center();
    t = match opts.frame {
        TileFrame::Whisper => {
            let t = t.fill(tint_ink(p));
            if p.forced { t.border(1.0, p.border) } else { t }
        }
        TileFrame::Border => t.border(1.0, if p.forced { p.border } else { ring_ink(p) }),
    };
    if state == TileState::Running && opts.running == TileRunning::SheenSweep {
        t = t.clip_rounded(RX).child(sheen_layer(p, opts));
    }
    if state == TileState::Running && opts.running == TileRunning::BorderBreath {
        t = t.child(breath_layer(p, opts));
    }
    t.child(icon(glyph_of(kind), GLYPH).key("glyph").color(ink))
}

/// A `22 pt` squircle tile centred vertically in a `22 x ROW_H` slot with an optional `1.5 pt`
/// page-coloured halo cutout around its bottom-right status pip (which overhangs cleanly by `2 pt`
/// without pushing pip-less titles away).
pub fn slot(p: &Pal, opts: TileOpts, kind: TileKind, state: TileState) -> El {
    let top = TILE_INSET.round();
    el().key("slot")
        .size(SIZE, ROW_H)
        .transition(Transition::none())
        .child(el().pin(Some(0.0), Some(top), None, None).child(face(p, opts, kind, state)))
        .children(corner_badge(p, opts, kind, state, top))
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

fn time_slot_min_w(ms: i64, coarse: bool) -> f32 {
    thread_local! {
        static CACHE: Cell<(u64, [f32; 4])> = const { Cell::new((u64::MAX, [0.0; 4])) };
    }
    let epoch = rune::text::font_epoch();
    let widths = CACHE.with(|c| {
        let (seen, w) = c.get();
        if seen == epoch {
            return w;
        }
        let m = |s: &str| rune::text::measure(s, &[], TIME_FONT, None).0.ceil();
        let next = [m("00s"), m("00m 00s"), m("00h 00m"), m("<10s")];
        c.set((epoch, next));
        next
    });
    if coarse && ms < 10_000 {
        return widths[3].max(widths[0]);
    }
    let idx = if ms < 60_000 { 0 } else if ms < 3_600_000 { 1 } else { 2 };
    widths[idx]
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

/// Right-aligned tabular duration slot whose `min_w` holds steady across live `9s -> 10s -> 59s`
/// ticks and knob switches so adjacent `Explore ·` and `Needs you` labels never jitter
/// horizontally, while settled durations hug their natural width.
pub fn time_slot(p: &Pal, spec: TimeSpec<'_>) -> El {
    let coarse = spec.running && spec.mode == SubagentTimer::Coarse;
    let label = if coarse {
        format_coarse(spec.ms)
    } else {
        format_duration(spec.ms, spec.running)
    };
    let body = if spec.running && spec.mode == SubagentTimer::Rolling && !spec.reduced_motion
        && let Some(key) = spec.key
    {
        let secs = (spec.ms.max(0) / 1000) as f64;
        crate::odometer::odometer_end(key, label, secs, TIME_FONT, p.faint)
    } else {
        text(label).key("time").font(TIME_FONT).color(p.faint)
    };
    let mut slot = row()
        .key("time-slot")
        .justify_end()
        .center_y()
        .child(body);
    if spec.running {
        slot = slot.min_w(time_slot_min_w(spec.ms, coarse));
    }
    slot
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
    let agent = agent.filter(|a| !a.is_empty());
    if word.is_none() && agent.is_none() && time.is_none() {
        return None;
    }
    let hide_time = time.is_some_and(|t| t.running && t.mode == SubagentTimer::Hidden);
    let mut r = row().key("right").gap(6.0).center_y().transition(Transition::none());
    let mut need_dot_before_time = false;
    if let Some(word) = word {
        match word {
            RightWord::Alert(w, ink) => {
                let mut t = text(w.to_owned()).key("word").font(UI).color(ink);
                if agent.is_some() || time.is_some() {
                    t = t.mr(4.0);
                }
                r = r.child(t);
            }
            RightWord::Status(w, ink) => {
                r = r.child(text(w.to_owned()).key("word").font(UI).color(ink));
                if agent.is_some() {
                    r = r.child(text("\u{00b7}").key("word-sep").font(UI).color(p.faint));
                } else if time.is_some() {
                    need_dot_before_time = true;
                }
            }
        }
    }
    if let Some(a) = agent {
        r = r.child(text(a.to_owned()).key("subagent-agent").font(UI).color(p.faint));
        if time.is_some() {
            need_dot_before_time = true;
        }
    }
    if let Some(spec) = time {
        let mut tail = row().key("time-tail").gap(6.0).center_y();
        if need_dot_before_time {
            tail = tail.child(text("\u{00b7}").key("sep").font(UI).color(p.faint));
        }
        tail = tail.child(time_slot(p, spec));
        if hide_time {
            tail = tail.group_opacity(0.0, 1.0);
        }
        r = r.child(tail);
    }
    Some(r)
}

/// Full-width standalone event tile row (`slot` + `left` + flexible spacer + optional `right`).
pub fn row_line(key: &'static str, slot_el: El, left: El, right: Option<El>) -> El {
    let mut r = row()
        .key(key)
        .h(ROW_H)
        .w_full()
        .gap(TILE_GAP)
        .center_y()
        .transition(Transition::none())
        .child(slot_el)
        .child(left.transition(Transition::none()));
    if let Some(right) = right {
        r = r.child(el().grow(1.0)).child(right);
    }
    r
}