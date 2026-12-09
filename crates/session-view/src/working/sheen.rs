//! Monochrome shimmer sweep geometry, velocity-preserving phase-continuous relabel handoff, and
//! outgoing drum-face cooling (`working.rs`).

use rune::{Color, Easing, El, LoopSpec, TextStyle, el, text};

use super::{LINE, Relabel};
use crate::TimelineHost;
use crate::knobs::{
    WORKING_BAND, WORKING_DIRECTION, WORKING_INTENSITY, WORKING_PACE, WORKING_PAUSE, WORKING_PERIOD,
    WORKING_SOFTNESS, WORKING_SPEED, WORKING_UNIT, secs,
};
use crate::palette::Pal;
use crate::style::{UI, UI_MED};

/// "Waiting for shell"'s sweep speed, in points a second.
const WAITING_SPEED: f32 = 190.0;
/// Nominal sample rate for the text shimmer sweep (matches Soft Radar and `AnimRate::DEFAULT_ICON_FPS`).
const SHEEN_FPS: f32 = rune::AnimRate::DEFAULT_ICON_FPS;

/// Where a run is: when it started and the app clock now.
#[derive(Clone, Copy)]
pub struct Run {
    pub since: f64,
    pub now: f64,
}

impl Run {
    /// The delay that starts a loop mounting now in step with the run.
    pub fn delay(self, period: f64) -> f64 {
        let d = (-(self.now - self.since) / period).rem_euclid(1.0) * period;
        if d > period - 1e-6 { 0.0 } else { d }
    }
}

/// A sweep: a band `width` wide whose left edge goes from `x0` to `x1` once a `period`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Band {
    pub width: f32,
    /// The soft part of each edge.
    pub soft: f32,
    pub x0: f32,
    pub x1: f32,
    pub period: f64,
}

/// A label's width at the row's 13 px Inter.
pub fn width(label: &str) -> f32 {
    rune::text::measure(label, &[], UI, None).0
}

/// The sweep over a label `w` wide. The band leaves the label entirely before it comes round;
/// a pause is more travel past the end, out of sight.
pub fn band<S: TimelineHost>(s: &S, w: f32) -> Band {
    band_for(s, w, s.knobs().get(&WORKING_SPEED))
}

/// The status line's sweep over `words`: "Waiting for shell" runs faster than the knob's speed.
pub(super) fn band_of<S: TimelineHost>(s: &S, words: &str) -> Band {
    let waiting = words == opencode_i18n::t!("session.timeline.status.waitingShell");
    band_for(s, width(words), if waiting { WAITING_SPEED } else { s.knobs().get(&WORKING_SPEED) })
}

fn band_for<S: TimelineHost>(s: &S, w: f32, speed: f32) -> Band {
    let k = s.knobs();
    let width = (if k.get(&WORKING_UNIT) > 0.5 { w * k.get(&WORKING_BAND) / 100.0 } else { k.get(&WORKING_BAND) }).max(4.0);
    let span = w + width;
    let pass = if k.get(&WORKING_PACE) > 0.5 { f64::from(span / speed.max(20.0)) } else { secs(k, &WORKING_PERIOD) };
    let period = pass + secs(k, &WORKING_PAUSE);
    let soft = k.get(&WORKING_SOFTNESS) * width / 2.0;
    let x0 = -width;
    let x1 = x0 + span * (period / pass) as f32;
    let (x0, x1) = if k.get(&WORKING_DIRECTION) > 0.5 { (w - x0 - width, w - x1 - width) } else { (x0, x1) };
    Band { width, soft, x0, x1, period }
}

/// How far through its pass a sweep counted from `since` is at `t`, from 0 to 1.
pub(super) fn pass_phase(t: f64, since: f64, period: f64) -> f32 {
    ((t - since) / period).rem_euclid(1.0) as f32
}

/// Computes a velocity-preserving finishing pass when the status words change from `old` to `new`
/// at `clock`: preserves both exact sub-pixel band position `here` at `LoopTrack`'s current phase
/// `p` and `new`'s natural sweep velocity (never accelerating to supersonic speeds when `p` is near
/// `1.0`).
pub(super) fn relabel_band<S: TimelineHost>(
    s: &S,
    prev: Relabel,
    since: f64,
    old: &'static str,
    new: &str,
    clock: f64,
) -> Relabel {
    let (p, here) = match prev {
        Relabel::Finishing { band: cur, phase_at, at, end } if clock + 1e-6 < end => {
            let p = (phase_at + ((clock - at) / cur.period.max(1e-3)) as f32).rem_euclid(1.0);
            (p, cur.x0 + p * (cur.x1 - cur.x0))
        }
        _ => {
            let was = band_of(s, old);
            let p = pass_phase(clock, since, was.period);
            (p, was.x0 + p * (was.x1 - was.x0))
        }
    };
    let target = band_of(s, new);
    if !(0.005..0.995).contains(&p) {
        return Relabel::Steady;
    }
    let v_target = ((target.x1 - target.x0).abs() / target.period.max(1e-3) as f32).max(20.0);
    let ltr = target.x1 >= target.x0;
    let (w_old, w_new) = (width(old), width(new));
    // Keep `x0` at or beyond `target.x0` (off-screen) and ensure `end_x` clears both `target.x1`
    // and outgoing `w_old` so wide-to-narrow relabels never snap the outgoing face's sweep off early.
    let x1_keep_x0 = target.x0 + (here - target.x0) / p;
    let (x1, rem_dist) = if ltr {
        let clear_old = w_old + (target.x1 - w_new).max(2.0);
        let end_x = target.x1.max(clear_old).max(here + 2.0).max(x1_keep_x0);
        (end_x, end_x - here)
    } else {
        let end_x = target.x1.min(-target.width - 2.0).min(here - 2.0).min(x1_keep_x0);
        (end_x, here - end_x)
    };
    let left = 1.0 - p;
    let rem_secs = f64::from(rem_dist / v_target);
    let period = rem_secs / f64::from(left);
    let slope = if ltr { rem_dist / left } else { -rem_dist / left };
    let band = Band {
        width: target.width,
        soft: target.soft,
        x0: here - p * slope,
        x1,
        period,
    };
    Relabel::Finishing { band, phase_at: p, at: clock, end: clock + rem_secs }
}

/// The label in its ink, with a phase-continuous sweep on the live drum face and a finite 1-shot
/// cooling finish on an outgoing drum face (`!is_live`) whenever the highlight band currently
/// overlaps it (so lit letters never snap dark on frame 0 of a roll).
pub(super) fn label_str<S: TimelineHost>(
    s: &S,
    p: &Pal,
    session: &str,
    on: bool,
    is_live: bool,
    words: &str,
) -> El {
    let (weak, strong) = colors(p);
    let reduced_active = on && is_live && s.reduced_motion();
    let (font, ink) = if reduced_active { (UI_MED, strong) } else if on { (UI, weak) } else { (UI, p.muted) };
    let base = rune::row().key("label").w_full().h(LINE).child(text(words.to_owned()).key("a").font(font).color(ink));
    if !on || words.is_empty() || s.reduced_motion() {
        return base;
    }
    let w_state = s.working_state();
    let clock = w_state.anim_clock();
    let since = w_state.shimmer_since(session).unwrap_or(clock);
    let lit = weak.mix(strong, s.knobs().get(&WORKING_INTENSITY));
    let w = width(words);
    let relabeled = if s.active_session_id() == Some(session) { w_state.relabeled } else { Relabel::Steady };
    let (b, cur_phase) = match relabeled {
        Relabel::Finishing { band, phase_at, at, end } if clock + 1e-6 < end => {
            let ph = (phase_at + ((clock - at) / band.period.max(1e-3)) as f32).clamp(0.0, 1.0);
            (band, ph)
        }
        _ => {
            let steady_b = band_of(s, words);
            (steady_b, pass_phase(clock, since, steady_b.period))
        }
    };
    if !is_live {
        if let Some(out_sheen) = sheen_outgoing(words, UI, lit, b, w, cur_phase) {
            return base.child(out_sheen);
        }
        return base;
    }
    let run = Run { since: clock - f64::from(cur_phase) * b.period, now: clock };
    base.child(sheen(run, words, UI, lit, b))
}

/// Another running label in the Working label's light (Desktop's `TextShimmer`).
pub fn shimmer<S: TimelineHost>(s: &S, p: &Pal, words: &str, font: TextStyle) -> El {
    let (weak, strong) = colors(p);
    if s.reduced_motion() {
        let active_font = if font == UI { UI_MED } else { font };
        return rune::row().child(text(words.to_owned()).key("label").font(active_font).color(strong));
    }
    let base = text(words.to_owned()).key("label").font(font).color(weak);
    let lit = weak.mix(strong, s.knobs().get(&WORKING_INTENSITY));
    let w = rune::text::measure(words, &[], font, None).0;
    sweep(Run { since: 0.0, now: 0.0 }, words, font, base, lit, band(s, w))
}

fn sweep(run: Run, words: &str, font: TextStyle, base: El, lit: Color, b: Band) -> El {
    rune::row().child(base).child(sheen(run, words, font, lit, b))
}

fn sheen(run: Run, words: &str, font: TextStyle, lit: Color, b: Band) -> El {
    let w = b.width;
    let delay = run.delay(b.period);
    let spec = |a: f32, c: f32| LoopSpec {
        delay,
        ..LoopSpec::slide(b.period, [a, 0.0], [c, 0.0]).easing(Easing::LINEAR).fps(SHEEN_FPS)
    };
    let copy = el()
        .key("lit")
        .absolute(0.0, 0.0)
        .w(w)
        .h_full()
        .looping(spec(-b.x0 / w, -b.x1 / w))
        .child(text(words.to_owned()).font(font).color(lit).absolute(0.0, 0.0));
    el().key("sheen").absolute(0.0, 0.0).w(w).h_full().clip_fade_x(b.soft).looping(spec(b.x0 / w, b.x1 / w)).child(copy)
}

/// Finite one-shot glide carrying an active shimmer band cleanly off an outgoing drum face (`!is_live`)
/// from its exact instantaneous sub-pixel position `here`, resting with zero active tracks once clear.
fn sheen_outgoing(words: &str, font: TextStyle, lit: Color, b: Band, word_w: f32, at: f32) -> Option<El> {
    let bw = b.width;
    let here = b.x0 + at * (b.x1 - b.x0);
    if here >= word_w || here + bw <= 0.0 {
        return None;
    }
    let vel = f64::from(b.x1 - b.x0) / b.period.max(1e-3);
    let (end_x, dur) = if vel >= 0.0 {
        let end = word_w;
        (end, (f64::from(end - here) / vel.max(20.0)).max(0.04))
    } else {
        let end = -bw;
        (end, (f64::from(here - end) / (-vel).max(20.0)).max(0.04))
    };
    let spec = |a: f32, c: f32| LoopSpec::slide(dur, [a, 0.0], [c, 0.0]).easing(Easing::LINEAR).fps(SHEEN_FPS);
    let copy = el()
        .key("lit")
        .absolute(0.0, 0.0)
        .w(bw)
        .h_full()
        .looping(spec(-here / bw, -end_x / bw))
        .loop_times(1)
        .child(text(words.to_owned()).font(font).color(lit).absolute(0.0, 0.0));
    Some(
        el()
            .key("sheen")
            .absolute(0.0, 0.0)
            .w(bw)
            .h_full()
            .clip_fade_x(b.soft)
            .looping(spec(here / bw, end_x / bw))
            .loop_times(1)
            .child(copy),
    )
}

/// Semantic resting and peak shimmer inks (`p.muted` sweeping to `p.text`).
pub fn colors(p: &Pal) -> (Color, Color) {
    (p.muted, p.text)
}