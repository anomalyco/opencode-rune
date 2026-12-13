//! Band-coalesced rendering for contiguous unwrapped inline diff lines (`tools::diff`).
//!
//! Coalesces runs of up to [`BAND_LINES`] (`16`) contiguous pure-ASCII diff/context lines proven
//! to fit within the measured timeline card width into:
//! - ONE multi-line right-aligned gutter `El::text` (`1` `parley::Layout<Ink>` instead of `16`),
//! - ONE multi-line syntax/word-highlighted code `El::text` (`1` `parley::Layout<Ink>` instead of
//!   `16`),
//! - Coalesced add/del background and 2 px left-bar rects per contiguous same-tone sub-run.
//!
//! Any long line (exceeding the conservative unwrapped column budget) or non-ASCII line stays on
//! its own per-row `.wrap_anywhere()` layout so soft-wrapped lines never misalign with gutter
//! numbers.

use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::rc::Rc;

use rune::{Align, Color, ColorSpan, El, Span, col, el, row, text};
use rune_kit::diff::{FileDiff, LineKind};
use rune_kit::syntax::{Highlight, Paint, SyntaxTheme};
use rustc_hash::FxHasher;

use super::super::diff_cache::{Item, PreparedDiff};
use super::keys::fmt_line_no;
use super::{Look, ROW, TAB, TabStops, expand_tabs};
use crate::TimelineHost;
use crate::style::readable;

/// Maximum logical lines coalesced into one unwrapped inline diff band (matches
/// `tools/console.rs` and `opencode-code-view/src/prepared.rs`).
pub(super) const BAND_LINES: usize = 16;

/// Conservative horizontal inset inside `"timeline"` covering card borders and nested
/// tool-group/subagent indentation so coalesced bands never wrap at the actual card width.
const CARD_INSET: f32 = 48.0;

#[derive(Clone, Copy)]
pub(super) enum DiffEntry {
    Single(usize),
    Band { start: usize, len: usize },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RowTone {
    Neutral,
    Added,
    Removed,
}

/// Conservative ASCII column budget guaranteed to fit on a single visual line inside `"timeline"`
/// without wrapping. Reads `"timeline"` width in 32-pt floored buckets via `memo::layout_with` so
/// window resizes crossing a bucket boundary cleanly re-plan bands.
pub(super) fn max_unwrapped_cols<S: TimelineHost>(s: &S, look: &Look) -> usize {
    if look.ch <= 0.0 || !look.ch.is_finite() {
        return 0;
    }
    let max_w = crate::style::content_w().min(s.content_width());
    let sides = crate::style::sides();
    if !max_w.is_finite() || max_w <= 0.0 || !sides.is_finite() {
        return 0;
    }
    let bucket = move |r: [f32; 4]| -> u32 {
        if !r[2].is_finite() {
            return 0;
        }
        let raw = (r[2] - sides).max(0.0).min(max_w);
        (raw / 32.0).floor().max(0.0) as u32
    };
    let measured = rune::memo::layout_with("timeline", bucket)
        .or_else(|| s.timeline_frame().and_then(|f| rune::memo::layout_with(f, bucket)));
    let avail_w = match measured {
        Some(0) => 0.0,
        Some(b) => (b as f32) * 32.0,
        None => max_w,
    };
    let code_w = (avail_w - CARD_INSET - look.numbers - 3.0 * look.ch).max(0.0);
    if code_w <= 2.0 * look.ch {
        0
    } else {
        ((code_w / look.ch).floor() as usize).saturating_sub(2)
    }
}

/// True iff `raw` is pure printable ASCII (plus `'\t'`) whose tab-expanded width fits strictly
/// within `max_cols`, guaranteeing fixed `1 * ROW` height in fixed-pitch monospace.
#[inline]
fn line_fits_unwrapped(raw: &str, max_cols: usize) -> bool {
    if max_cols == 0 {
        return false;
    }
    let mut cols = 0usize;
    for b in raw.bytes() {
        if b == b'\t' {
            cols += TAB.len();
        } else if (0x20..=0x7e).contains(&b) {
            cols += 1;
        } else {
            return false;
        }
        if cols > max_cols {
            return false;
        }
    }
    true
}

#[inline]
fn item_text<'a>(item: Item, fd: &'a FileDiff, prepared: &PreparedDiff) -> Option<&'a str> {
    match item {
        Item::Line(hi, li) => Some(fd.hunks[hi].lines[li].text.as_str()),
        Item::GapLine(gi, off) => {
            let gap = prepared.gaps()[gi];
            let (old_no, new_no) = (
                gap.old_start.saturating_add(off as u32),
                gap.new_start.saturating_add(off as u32),
            );
            Some(fd.context_line(old_no, new_no).unwrap_or(""))
        }
        Item::Separator(_) | Item::Gap(_) | Item::GapCollapse(_) => None,
    }
}

/// Partitions `items` into coalesced unwrapped bands (`2..=BAND_LINES`) and single-row items
/// (gaps, separators, wrapped/non-ASCII lines, and isolated 1-line runs).
pub(super) fn plan_entries(
    items: &[Item],
    fd: &FileDiff,
    prepared: &PreparedDiff,
    max_cols: usize,
) -> Vec<DiffEntry> {
    if max_cols == 0 {
        return (0..items.len()).map(DiffEntry::Single).collect();
    }
    let mut out = Vec::with_capacity(items.len().div_ceil(4).max(1));
    let mut i = 0;
    while i < items.len() {
        let fits = |idx: usize| {
            item_text(items[idx], fd, prepared).is_some_and(|raw| line_fits_unwrapped(raw, max_cols))
        };
        if !fits(i) {
            out.push(DiffEntry::Single(i));
            i += 1;
            continue;
        }
        let limit = (i + BAND_LINES).min(items.len());
        let mut end = i + 1;
        while end < limit && fits(end) {
            end += 1;
        }
        let len = end - i;
        if len >= 2 {
            out.push(DiffEntry::Band { start: i, len });
            i = end;
        } else {
            out.push(DiffEntry::Single(i));
            i += 1;
        }
    }
    out
}

/// Whether `highlights` over a `len`-byte line can be emitted as compact 24-byte [`ColorSpan`]s
/// (ordered, disjoint, in-bounds, and carrying no font-weight override under `theme`).
pub(super) fn is_color_span_eligible(theme: &SyntaxTheme, len: usize, highlights: &[Highlight]) -> bool {
    if u32::try_from(len).is_err() {
        return false;
    }
    let check_weights = theme.has_weights();
    let mut prev_end = 0usize;
    for (r, paint) in highlights {
        if r.start > r.end || r.end > len || r.start < prev_end {
            return false;
        }
        if check_weights
            && let Paint::Kind(k) = *paint
            && theme.weight(k).is_some()
        {
            return false;
        }
        prev_end = r.end;
    }
    true
}

/// Appends tab-expanded `raw` into `out_text` and pushes shifted compact [`ColorSpan`]s for
/// `highlights` directly into `out_spans` with zero intermediate per-line allocations.
pub(super) fn push_expanded_color_spans(
    raw: &str,
    highlights: &[Highlight],
    theme: &SyntaxTheme,
    out_text: &mut String,
    out_spans: &mut Vec<ColorSpan>,
) {
    let base = out_text.len();
    if !raw.contains('\t') {
        out_text.push_str(raw);
        for (r, paint) in highlights {
            if r.start < r.end {
                out_spans.push(ColorSpan::new(
                    (base + r.start) as u32,
                    (base + r.end) as u32,
                    theme.paint(*paint),
                ));
            }
        }
        return;
    }
    let mut stops = TabStops::new();
    let mut last = 0;
    for (t, _) in raw.match_indices('\t') {
        out_text.push_str(&raw[last..t]);
        out_text.push_str(TAB);
        stops.push(t as u32);
        last = t + 1;
    }
    out_text.push_str(&raw[last..]);
    let tabs = stops.as_slice();
    let shift = |at: usize| -> u32 {
        let at32 = at as u32;
        (base + at) as u32 + (TAB.len() as u32 - 1) * tabs.partition_point(|&t| t < at32) as u32
    };
    for (r, paint) in highlights {
        if r.start < r.end {
            let s = shift(r.start);
            let e = shift(r.end);
            if s < e {
                out_spans.push(ColorSpan::new(s, e, theme.paint(*paint)));
            }
        }
    }
}

/// Hashes all content inputs of a virtualized band for `rune::memo` invalidation.
pub(super) fn band_memo_hash(
    items: &[Item],
    fd: &FileDiff,
    prepared: &PreparedDiff,
) -> u64 {
    let mut h = FxHasher::default();
    let gaps = prepared.gaps();
    for &item in items {
        match item {
            Item::Line(hi, li) => {
                let l = &fd.hunks[hi].lines[li];
                let num = if l.kind == LineKind::Removed { l.old } else { l.new };
                (0u8, hi, li, num, l.changes.as_slice()).hash(&mut h);
            }
            Item::GapLine(gi, off) => {
                (2u8, gi, off, gaps[gi].new_start.saturating_add(off as u32)).hash(&mut h);
            }
            _ => {}
        }
    }
    h.finish()
}

/// Renders a contiguous band of `2..=BAND_LINES` unwrapped `Item::Line` / `Item::GapLine` rows
/// using ONE coalesced gutter `Layout<Ink>`, ONE coalesced code `Layout<Ink>`, and merged
/// per-run add/del backgrounds and left bars.
pub(super) fn band_el(
    look: &Look,
    fd: &FileDiff,
    prepared: &PreparedDiff,
    slice: &[Item],
    bottom_r: f32,
) -> El {
    let p = &look.p;
    let len = slice.len().min(BAND_LINES);
    let slice = &slice[..len];
    let band_h = len as f32 * ROW;

    let mut tones = [RowTone::Neutral; BAND_LINES];
    let mut num_buf = String::with_capacity(len * 6);
    let mut num_spans: Vec<ColorSpan> = Vec::new();
    let mut active_num: Option<(u32, u32, Color)> = None;
    let mut tmp_num = [0u8; 16];
    let mut code_cap = len;
    let mut use_color_spans = true;

    for (j, &item) in slice.iter().enumerate() {
        if j > 0 {
            num_buf.push('\n');
        }
        let line_start = num_buf.len() as u32;
        let (tone, number, raw, highlights, has_word_changes) = match item {
            Item::Line(hi, li) => {
                let h = &fd.hunks[hi];
                let l = &h.lines[li];
                let hl = prepared.hunk_line_highlights(hi, h, li);
                let (tone, number, has_word) = match l.kind {
                    LineKind::Added if look.plain_add => (RowTone::Neutral, l.new, false),
                    LineKind::Added => (RowTone::Added, l.new, !l.changes.is_empty()),
                    LineKind::Removed => (RowTone::Removed, l.old, !l.changes.is_empty()),
                    _ => (RowTone::Neutral, l.new, false),
                };
                (tone, number, l.text.as_str(), hl, has_word)
            }
            Item::GapLine(gi, off) => {
                let gap = prepared.gaps()[gi];
                let (old_no, new_no) = (
                    gap.old_start.saturating_add(off as u32),
                    gap.new_start.saturating_add(off as u32),
                );
                let hl = prepared.gap_line_highlights(gi, fd, off);
                (
                    RowTone::Neutral,
                    Some(new_no),
                    fd.context_line(old_no, new_no).unwrap_or(""),
                    hl,
                    false,
                )
            }
            _ => (RowTone::Neutral, None, "", &[][..], false),
        };
        tones[j] = tone;
        code_cap += raw.len();
        if use_color_spans && (has_word_changes || !is_color_span_eligible(&look.theme, raw.len(), highlights)) {
            use_color_spans = false;
        }
        match number {
            Some(n) => num_buf.push_str(fmt_line_no(n, &mut tmp_num)),
            None => num_buf.push(' '),
        }
        let line_end = num_buf.len() as u32;
        let ink = match tone {
            RowTone::Added => Some(p.diff.add_bar),
            RowTone::Removed => Some(p.diff.del_bar),
            RowTone::Neutral => None,
        };
        match (ink, active_num) {
            (Some(c), Some((s0, _, cur))) if c == cur => active_num = Some((s0, line_end, cur)),
            (Some(c), prev) => {
                if let Some((s0, e0, cur)) = prev
                    && s0 < e0
                {
                    num_spans.push(ColorSpan::new(s0, e0, cur));
                }
                active_num = Some((line_start, line_end, c));
            }
            (None, prev) => {
                if let Some((s0, e0, cur)) = prev
                    && s0 < e0
                {
                    num_spans.push(ColorSpan::new(s0, e0, cur));
                }
                active_num = None;
            }
        }
    }
    if let Some((s0, e0, cur)) = active_num
        && s0 < e0
    {
        num_spans.push(ColorSpan::new(s0, e0, cur));
    }

    let mut code_buf = String::with_capacity(code_cap);
    let code_txt = if use_color_spans {
        let mut cspans: Vec<ColorSpan> = Vec::new();
        for (j, &item) in slice.iter().enumerate() {
            if j > 0 {
                code_buf.push('\n');
            }
            let (raw, highlights) = match item {
                Item::Line(hi, li) => {
                    let h = &fd.hunks[hi];
                    (h.lines[li].text.as_str(), prepared.hunk_line_highlights(hi, h, li))
                }
                Item::GapLine(gi, off) => {
                    let gap = prepared.gaps()[gi];
                    let (old_no, new_no) = (
                        gap.old_start.saturating_add(off as u32),
                        gap.new_start.saturating_add(off as u32),
                    );
                    (
                        fd.context_line(old_no, new_no).unwrap_or(""),
                        prepared.gap_line_highlights(gi, fd, off),
                    )
                }
                _ => ("", &[][..]),
            };
            push_expanded_color_spans(raw, highlights, &look.theme, &mut code_buf, &mut cspans);
        }
        let t = if cspans.is_empty() {
            text(code_buf)
        } else {
            text(code_buf).color_spans_shared(Rc::from(cspans))
        };
        t.font(look.font).color(p.syntax.parameter)
    } else {
        let mut spans: Vec<Span> = Vec::new();
        for (j, &item) in slice.iter().enumerate() {
            if j > 0 {
                code_buf.push('\n');
            }
            let base = code_buf.len() as u32;
            let (raw, highlights, changes, word): (&str, &[Highlight], &[Range<usize>], Option<(Color, Color)>) =
                match item {
                    Item::Line(hi, li) => {
                        let h = &fd.hunks[hi];
                        let l = &h.lines[li];
                        let word = match l.kind {
                            LineKind::Added if !look.plain_add => Some((p.diff.add_word, p.diff.add_word_text)),
                            LineKind::Removed => Some((p.diff.del_word, p.diff.del_word_text)),
                            _ => None,
                        };
                        (
                            l.text.as_str(),
                            prepared.hunk_line_highlights(hi, h, li),
                            l.changes.as_slice(),
                            word,
                        )
                    }
                    Item::GapLine(gi, off) => {
                        let gap = prepared.gaps()[gi];
                        let (old_no, new_no) = (
                            gap.old_start.saturating_add(off as u32),
                            gap.new_start.saturating_add(off as u32),
                        );
                        (
                            fd.context_line(old_no, new_no).unwrap_or(""),
                            prepared.gap_line_highlights(gi, fd, off),
                            &[],
                            None,
                        )
                    }
                    _ => ("", &[], &[], None),
                };
            let mut line_spans = look.theme.spans(highlights, 0);
            if let Some(word) = word {
                line_spans.extend(changes.iter().map(|r| Span::new(r.start, r.end).bg(word.0, 0.0).color(word.1)));
            }
            let (shown, shifted) = expand_tabs(raw, line_spans);
            code_buf.push_str(&shown);
            spans.extend(shifted.into_iter().map(|mut sp| {
                sp.start = sp.start.saturating_add(base);
                sp.end = sp.end.saturating_add(base);
                sp
            }));
        }
        text(code_buf)
            .font(look.font)
            .color(p.syntax.parameter)
            .spans(spans)
            .span_radius(3.0)
    };

    let mut gutter_txt = text(num_buf)
        .font(look.font)
        .color(p.faint)
        .w_full()
        .wrap()
        .align(Align::End);
    if !num_spans.is_empty() {
        gutter_txt = gutter_txt.color_spans_shared(Rc::from(num_spans));
    }
    let gutter_col = col()
        .key("n")
        .w(look.numbers)
        .h(band_h)
        .inert()
        .child(gutter_txt);

    let mut band = row().w_full().h(band_h).items_start();
    // Coalesced per-run add/del fills and 2 px left bars painted strictly behind gutter & code.
    let mut run_start = 0usize;
    while run_start < len {
        let tone = tones[run_start];
        let mut run_end = run_start + 1;
        while run_end < len && tones[run_end] == tone {
            run_end += 1;
        }
        if let Some((fill, bar)) = match tone {
            RowTone::Added => Some((p.diff.add_line, p.diff.add_bar)),
            RowTone::Removed => Some((p.diff.del_line, p.diff.del_bar)),
            RowTone::Neutral => None,
        } {
            let run_y = run_start as f32 * ROW;
            let run_h = (run_end - run_start) as f32 * ROW;
            let round_here = run_end == len && bottom_r > 0.0;
            let mut bg = el().absolute(0.0, run_y).w_full().h(run_h).fill(fill).inert();
            if round_here {
                bg = bg.corners([0.0, 0.0, bottom_r, bottom_r]);
            }
            let bar_h = if round_here {
                (run_h - bottom_r * 0.5).max(0.0)
            } else {
                run_h
            };
            band = band
                .child(bg)
                .child(el().absolute(0.0, run_y).w(2.0).h(bar_h).fill(bar).inert());
        }
        run_start = run_end;
    }

    band = band
        .child(gutter_col)
        .child(readable(p, code_txt).key("c").grow(1.0).min_w(0.0).pl(2.0 * look.ch).pr(look.ch));
    if bottom_r > 0.0 {
        band.corners([0.0, 0.0, bottom_r, bottom_r])
    } else {
        band
    }
}