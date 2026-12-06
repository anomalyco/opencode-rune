//! Resting-height seeds are opt-in per row. Prose and settled user prompts dominate remount
//! cost; folding tool, footer and Working rows deliberately use Rune's estimate until laid out.
//! Never key a historical row on the transcript revision or another tab's disclosures.
use std::cell::{Cell, RefCell};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::num::NonZeroU64;
use opencode_kit::model::{Message, Part, Transcript};
use crate::{TimelineHost, palette::Pal};
use super::lru::SessionLru;
use super::{RowContent, RowSpec, TurnRowKind};

pub(super) const FLAG_UI: u16 = 1 << 0;
pub(super) const FLAG_MERMAID: u16 = 1 << 1;
pub(super) const FLAG_FENCE: u16 = 1 << 2;
pub(super) const FLAG_MATH: u16 = 1 << 3;
pub(super) const FLAG_IMG: u16 = 1 << 4;
pub(super) const FLAG_LINK: u16 = 1 << 5;
pub(super) const FLAG_SES: u16 = 1 << 6;
pub(super) const FLAG_TICK: u16 = 1 << 7;
pub(super) const FLAG_VIDEO: u16 = 1 << 8;

/// Cached content-flag bitmask and full-body hash for a `Part::Text`.
#[derive(Clone, Copy)]
pub(super) struct TextScan {
    pub(super) flags: u16,
    pub(super) hash: u64,
}

impl TextScan {
    #[inline]
    pub(super) fn has(self, bit: u16) -> bool {
        self.flags & bit != 0
    }

    fn compute(body: &str) -> Self {
        let has_fence = body.contains("```") || body.contains("~~~");
        let mut flags = 0u16;
        if has_fence { flags |= FLAG_FENCE; }
        if has_fence && crate::genui::may_have_ui(body, false) { flags |= FLAG_UI; }
        if body.contains("mermaid") { flags |= FLAG_MERMAID; }
        if rune_kit::math::may_have_math(body) { flags |= FLAG_MATH; }
        if body.contains("![") { flags |= FLAG_IMG; }
        if body.contains("://") { flags |= FLAG_LINK; }
        if body.contains("ses_") { flags |= FLAG_SES; }
        if body.contains('`') { flags |= FLAG_TICK; }
        if opencode_kit::path::mentions_video(body) { flags |= FLAG_VIDEO; }
        let mut h = DefaultHasher::new();
        body.hash(&mut h);
        Self { flags, hash: h.finish() }
    }
}

const TEXT_SCAN_KEPT: usize = 512;

thread_local! {
    static TEXT_SCANS: RefCell<SessionLru<NonZeroU64, TextScan, TEXT_SCAN_KEPT>> = RefCell::new(SessionLru::new());
    static LIVE_SCAN: Cell<Option<(NonZeroU64, TextScan)>> = const { Cell::new(None) };
}

/// Returns cached content flags and body hash keyed by authoritative `Assistant::part_gen`.
/// Streaming (`live`) updates stay in a single-slot cell so per-token writes never evict settled
/// rows from the 512-entry LRU, then promote once the part stops streaming.
pub(super) fn text_scan(part_gen: Option<NonZeroU64>, body: &str, live: bool) -> TextScan {
    let Some(g) = part_gen else { return TextScan::compute(body) };
    if live {
        if let Some((prev, scan)) = LIVE_SCAN.get() && prev == g {
            return scan;
        }
        let scan = TextScan::compute(body);
        LIVE_SCAN.set(Some((g, scan)));
        return scan;
    }
    if let Some((prev, scan)) = LIVE_SCAN.get() && prev == g {
        LIVE_SCAN.set(None);
        TEXT_SCANS.with_borrow_mut(|m| { m.insert_or_evict(g, scan); });
        return scan;
    }
    TEXT_SCANS.with_borrow_mut(|m| *m.get_or_insert_with(g, || TextScan::compute(body)).0)
}

/// Clamps and buckets a timeline viewport width inside `layout_with` so resizing side chrome
/// while the chat pane stays at least `content_w + sides` wide produces zero region rebuilds.
/// Narrower panes round to 4 pt buckets to keep resting-height seeds close while cutting drag churn.
fn col_bucket(r: [f32; 4]) -> u32 {
    let max_w = crate::style::content_w().max(0.0);
    let w = (r[2] - crate::style::sides()).clamp(0.0, max_w);
    if w >= max_w { u32::MAX } else { (w / 4.0).round() as u32 }
}

/// Plain snapshot of layout inputs used by [`estimate`] so cold-row height estimation never
/// adds per-row host trait calls or extra `Tracked` reads inside `virtual_row_heights`.
#[derive(Clone, Copy)]
pub(super) struct EstimateCtx {
    pub(super) layout: u64,
    col_w: f32,
    sides: f32,
    wrap_code: bool,
    fold_user: bool,
    detail: crate::detail::Detail,
}

pub(super) fn layout<S: TimelineHost>(s: &S, p: &Pal, scroll_key: &str) -> EstimateCtx {
    let max_w = crate::style::content_w();
    let sides = crate::style::sides();
    // Read the persistent host frame when provided (e.g. `"session"`, which matches
    // `scroll-{id}`'s width via full-width ancestors and overlay scrollbars) so switching tabs
    // never registers an uncached per-session `scroll-{id}` key that forces a second view pass.
    // Fall back to `scroll_key` only for embedders with no `timeline_frame`.
    let bucket = match s.timeline_frame() {
        Some(frame) => rune::memo::layout_with(frame, col_bucket),
        None => rune::memo::layout_with(scroll_key, col_bucket),
    };
    let col_w = match bucket {
        None | Some(u32::MAX) => max_w,
        Some(b) => ((b as f32) * 4.0).clamp(160.0, max_w.max(160.0)),
    };
    let detail = s.timeline_detail();
    let wrap_code = s.wrap_code_blocks();
    let fold_user = s.fold_user_messages();
    let mut h = DefaultHasher::new();
    (
        s.transcript_source_id(),
        s.content_width().to_bits(),
        max_w.to_bits(),
        sides.to_bits(),
        bucket,
        crate::scroller::device_scale().to_bits(),
        p.generation,
        p.readable,
        opencode_ui::readability::stamp(),
        opencode_i18n::locale().id(),
        detail,
        wrap_code,
    )
        .hash(&mut h);
    for (key, value) in &s.knobs().values { (key, value.to_bits()).hash(&mut h); }
    EstimateCtx { layout: h.finish(), col_w, sides, wrap_code, fold_user, detail }
}

thread_local! {
    /// UI-thread `Tracked` cell touched when `crate::poll_math` reports a finished LaTeX render,
    /// so `VirtualList::sync_known_heights_checked` invalidates cached scans for timelines with
    /// resting math rows even while the enclosing `timeline-fade` region is reused.
    static MATH_GEN: rune::Tracked<()> = rune::Tracked::new(());
}

/// Records that at least one background display-math render finished on this thread.
pub(crate) fn note_math_changed() {
    MATH_GEN.with(rune::Tracked::touch);
}

#[inline]
fn record_math_read() {
    MATH_GEN.with(|m| rune::Tracked::token(m).record());
}

#[inline]
fn math_version() -> u64 {
    MATH_GEN.with(rune::Tracked::version)
}

/// Version stamp for `El::virtual_row_heights_version`.
///
/// Pauses `Tracked` recording so reading version inputs never subscribes the enclosing
/// `timeline-fade` region to extra cells (`media_store`, `speech`, etc.). Covers every
/// non-`Tracked` / session-wide input read inside `.virtual_row_heights(...)`,
/// `Marks::height_for`, `layout`, and `shape` so steady-state commits (composer keystrokes,
/// `plugin:perf` ticks, warm tab returns) skip scanning `0..specs.len()`.
///
/// `Tracked` cells read by `shape` (`expanded`, `code_wrap_overrides`, `working_state`,
/// `line_hold`, `diagrams`, `media_store`, `user_status_version`, `user_glow_at`,
/// and `MATH_GEN`) are captured per-scan by Rune's `tracked_reads` inside
/// `sync_known_heights_checked` (including across warm `RecentVirtuals` restores), avoiding both
/// `timeline-fade` over-invalidation and `O(disclosures)` scans on streaming deltas.
pub(super) fn heights_version<S: TimelineHost>(
    s: &S,
    session: &str,
    transcript_ver: u64,
    specs: &super::Projection,
    marks: &crate::recall::Marks,
    layout: u64,
) -> u64 {
    let _paused = rune::tracked::Paused::new();
    let media = s.media_store();
    let mut h = DefaultHasher::new();
    (
        (session, transcript_ver, specs.generation, specs.content_generation, specs.len()),
        (layout, marks.resting_stamp(), [crate::style::narrow(), s.fold_user_messages(), s.assistive()]),
        (opencode_kit::model::prompt_extras_generation(), crate::diagram::shown_id()),
        (media.markdown.version(), media.videos.version(), math_version()),
    )
        .hash(&mut h);
    h.finish()
}

/// Zero-alloc order-independent stamp of `quote-open:{id}:*` disclosures; `None` while any
/// matching quote card is still springing shut.
fn quote_open_stamp(expanded: &crate::disclosure::Disclosures, id: &str) -> Option<u64> {
    if expanded.none_touched() {
        return Some(0);
    }
    let mut sum = 0u64;
    for (k, _) in expanded.touched() {
        let matched = k
            .strip_prefix("quote-open:")
            .and_then(|rest| rest.strip_prefix(id))
            .is_some_and(|rest| rest.starts_with(':'));
        if !matched {
            continue;
        }
        let Some(state) = expanded.get(k) else { continue };
        if matches!(state, crate::disclosure::Disclosure::Shutting { .. }) {
            return None;
        }
        let mut h = DefaultHasher::new();
        (k, std::mem::discriminant(&state)).hash(&mut h);
        sum = sum.wrapping_add(h.finish());
    }
    Some(sum)
}

pub(super) fn shape<S: TimelineHost>(s: &S, t: &Transcript, r: &RowSpec, layout: u64) -> Option<u64> {
    if let RowContent::User { message, above, below, top } = &r.content {
        let Message::User { id, text, .. } = t.messages.get(*message)? else { return None };
        if s.user_glow_at(id).is_some()
            || !opencode_kit::model::user_comments(id).is_empty()
            || !opencode_kit::mention::user_mentions(id).is_empty()
            || text.contains("ses_")
        {
            return None;
        }
        let expanded = s.expanded();
        let prompt_state = expanded.get_prefixed(crate::fold::KEY_PREFIX, id);
        if matches!(prompt_state, Some(crate::disclosure::Disclosure::Shutting { .. })) {
            return None;
        }
        let open = prompt_state == Some(crate::disclosure::Disclosure::Open);
        let fold_user = s.fold_user_messages();
        // `fold::is_past` only selects the click-to-collapse scroll anchor (`fold::toggle`),
        // never rendered height; `row_build` still keys its row memo on it.
        let viewport = if fold_user && crate::fold::needs_viewport(text) {
            crate::fold::viewport(s, &t.session)
        } else {
            crate::fold::default_viewport()
        };
        let quotes = quote_open_stamp(expanded, id)?;
        let mut h = DefaultHasher::new();
        (
            layout, &t.session, &r.key, id.as_str(), text.as_str(),
            [*above, *below, fold_user, open, s.assistive()],
            [top.to_bits(), viewport.to_bits(), r.room_under(s).to_bits()],
            quotes, s.user_status_version(id),
        )
            .hash(&mut h);
        return Some(h.finish());
    }
    let RowContent::TurnText { message, part, live: false, pt } = &r.content else { return None };
    if r.streaming || crate::disclosure::is_shutting(s, &r.key) { return None; }
    let Message::Assistant(a) = t.messages.get(*message)? else { return None };
    if s.line_hold().paced(&t.session, &a.id, *part).is_some() { return None; }
    // The current turn may still be landing after the final token. Older turns keep
    // their seeds while it does so.
    if let Some(prompt) = t.messages[..*message].iter().rev().find(|m| matches!(m, Message::User { .. }))
        && s.working_state().is_settling(&t.session, prompt.id()) { return None; }
    let Part::Text { text: body } = a.parts.get(*part)? else { return None };
    let scan = text_scan(a.part_gen(*part), body, false);
    let mut h = DefaultHasher::new();
    (layout, &t.session, &r.key, &a.id, part, scan.hash, body.len(), pt.to_bits(), r.room_under(s).to_bits(),
        s.diagrams().hidden_in(body), s.expanded().stamp(&r.key)).hash(&mut h);
    // Same row-local keys as the Markdown element memo, without sorting/copying strings.
    super::group_hash::code_wrap_stamp(s.code_wrap_overrides(), &r.key).hash(&mut h);
    // Async media/math can resize text without a transcript edit.
    let math_ver = if scan.has(FLAG_MATH) {
        record_math_read();
        rune_kit::math::version(&r.key)
    } else {
        0
    };
    (s.media_store().markdown.version(), s.media_store().videos.version(), math_ver).hash(&mut h);
    Some(h.finish())
}

/// Uniform fallback estimate passed to `El::virtual_rows` in `timeline::timeline`.
pub(super) const DEFAULT_ESTIMATE: f32 = 80.0;
/// Cap cold estimates well above a single viewport so multi-megabyte replies terminate scanning
/// after a few kilobytes while still preventing off-screen sibling rows from mounting eagerly.
const MAX_ESTIMATE: f32 = 4096.0;

fn is_fence_delim(trimmed: &str) -> bool {
    let b = trimmed.as_bytes();
    b.len() >= 3
        && ((b[0] == b'`' && b[1] == b'`' && b[2] == b'`')
            || (b[0] == b'~' && b[1] == b'~' && b[2] == b'~'))
}

fn is_table_sep(trimmed: &str) -> bool {
    trimmed.contains('-')
        && trimmed.bytes().all(|b| matches!(b, b'|' | b'-' | b':' | b' ' | b'\t'))
}

/// Early-exit conservative lower bound on rendered visual lines for Markdown `body`.
/// Uses 60% of raw line bytes to discount Markdown syntax markers, ignores wrapping on lines
/// containing URLs (`[short](https://...)`), keeps unwrapped fenced code lines at 1 line each,
/// and stops immediately once `max_lines` is reached.
fn estimate_markdown_lines(body: &str, chars_per_line: usize, wrap_code: bool, max_lines: usize) -> usize {
    let cpl = chars_per_line.max(16);
    let mut lines = 0usize;
    let mut in_fence = false;
    for raw in body.split('\n') {
        let trimmed = raw.trim();
        if is_fence_delim(trimmed) {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            lines += 1;
            if wrap_code && raw.len() > cpl {
                lines += (raw.len() - 1) / cpl;
            }
        } else {
            if trimmed.is_empty() || is_table_sep(trimmed) {
                continue;
            }
            lines += 1;
            if !trimmed.contains("://") {
                let effective = (trimmed.len() * 60) / 100;
                lines += effective / cpl;
            }
        }
        if lines >= max_lines {
            return max_lines;
        }
    }
    lines
}

fn estimate_plain_lines(body: &str, chars_per_line: usize, max_lines: usize) -> usize {
    let cpl = chars_per_line.max(16);
    let mut lines = 0usize;
    for raw in body.trim_end().split('\n') {
        let trimmed = raw.trim();
        lines += 1;
        if trimmed.len() > cpl && !trimmed.contains("://") {
            let effective = (trimmed.len() * 70) / 100;
            lines += effective / cpl;
        }
        if lines >= max_lines {
            return max_lines;
        }
    }
    lines
}

fn above_default(h: f32) -> Option<f32> {
    let h = h.min(MAX_ESTIMATE).round();
    (h > DEFAULT_ESTIMATE).then_some(h)
}

/// Fast conservative lower-bound height for an unmeasured row (when `Recall::height_for` has no
/// resting geometry yet: cold tab switch, hibernated return, or LRU eviction). Keeps short rows
/// at `None` (uniform 80 pt estimate) and never estimates live/streaming rows or reads
/// `s.expanded()`, so fold springs and live token streams are completely unaffected.
pub(super) fn estimate(t: &Transcript, r: &RowSpec, cx: EstimateCtx) -> Option<f32> {
    if r.streaming {
        return None;
    }
    match &r.content {
        RowContent::TurnText { message, part, live: false, pt } => {
            let Message::Assistant(a) = t.messages.get(*message)? else { return None };
            let Part::Text { text: body } = a.parts.get(*part)? else { return None };
            // Short replies cannot exceed DEFAULT_ESTIMATE (80 pt) once discounted conservatively.
            if body.len() < 120 && body.bytes().filter(|&b| b == b'\n').take(4).count() < 3 {
                return None;
            }
            let cpl = (cx.col_w / 6.5).max(24.0) as usize;
            let max_lines = (MAX_ESTIMATE / 17.5).ceil() as usize;
            let lines = estimate_markdown_lines(body, cpl, cx.wrap_code, max_lines);
            above_default(*pt + lines as f32 * 17.5 + r.under)
        }
        RowContent::User { message, top, .. } => {
            let Message::User { text, .. } = t.messages.get(*message)? else { return None };
            if text.len() < 120 && text.bytes().filter(|&b| b == b'\n').take(4).count() < 3 {
                return None;
            }
            let bw = crate::fold::text_width(cx.col_w + cx.sides, false).max(120.0);
            let cpl = (bw / 6.8).max(16.0) as usize;
            let max_lines = if cx.fold_user {
                crate::fold::OVER + 1
            } else {
                (MAX_ESTIMATE / 18.0).ceil() as usize
            };
            let lines = estimate_plain_lines(text, cpl, max_lines);
            let body_h = if cx.fold_user && lines > crate::fold::OVER {
                // Folded long prompt: SHOW (8) * 20 pt + 24 pt Read more toggle (below 194 pt real).
                crate::fold::SHOW as f32 * 20.0 + 24.0
            } else {
                lines as f32 * 18.0
            };
            above_default(*top + 16.0 + body_h + r.under)
        }
        RowContent::Turn { start, kind, pt, group: Some(at), live: false, .. } => match kind {
            TurnRowKind::Thought { .. } if cx.detail.expanded(crate::detail::Category::Thinking) => {
                let cpl = ((cx.col_w - 24.0).max(120.0) / 6.5) as usize;
                let max_lines = (MAX_ESTIMATE / 16.0).ceil() as usize;
                let mut lines = 0usize;
                for loc in at.iter() {
                    let Some(m) = t.messages.get(*start + loc.entry as usize) else { continue };
                    let a = match m { Message::Assistant(a) => a, Message::Note { step, .. } => step, _ => continue };
                    if let Some(Part::Reasoning { text, .. }) = a.parts.get(loc.part as usize) {
                        lines += estimate_markdown_lines(text, cpl, cx.wrap_code, max_lines - lines);
                        if lines >= max_lines { break; }
                    }
                }
                above_default(*pt + 28.0 + lines as f32 * 16.0 + r.under)
            }
            TurnRowKind::Calls { kind: crate::turns::Calls::Files, .. } if cx.detail.expanded(crate::detail::Category::Edit) => {
                let mut h = *pt + r.under;
                for loc in at.iter() {
                    let Some(m) = t.messages.get(*start + loc.entry as usize) else { continue };
                    let a = match m { Message::Assistant(a) => a, Message::Note { step, .. } => step, _ => continue };
                    let Some(Part::Tool { metadata, .. }) = a.parts.get(loc.part as usize) else { continue };
                    if let Some(files) = metadata["files"].as_array() {
                        for f in files {
                            let lines = crate::activity::rules::count(&f["additions"])
                                .saturating_add(crate::activity::rules::count(&f["deletions"]))
                                .min(200);
                            h += 32.0 + lines as f32 * 18.0;
                            if h >= MAX_ESTIMATE { return Some(MAX_ESTIMATE); }
                        }
                    }
                }
                above_default(h)
            }
            TurnRowKind::Calls { kind: crate::turns::Calls::One, .. } if cx.detail.expanded(crate::detail::Category::Shell) => {
                let loc = at.first()?;
                let m = t.messages.get(*start + loc.entry as usize)?;
                let a = match m { Message::Assistant(a) => a, Message::Note { step, .. } => step, _ => return None };
                let Some(Part::Tool { name, metadata, .. }) = a.parts.get(loc.part as usize) else { return None };
                if !matches!(name.as_str(), "shell" | "bash") {
                    return None;
                }
                let out = metadata["output"].as_str().unwrap_or("");
                if out.is_empty() { return None; }
                let lines = out.bytes().filter(|&b| b == b'\n').take(14).count() + 1;
                above_default(*pt + 28.0 + (lines as f32 * 18.0).min(240.0) + r.under)
            }
            _ => None,
        },
        RowContent::UserImages { pt, .. } => above_default(*pt + 160.0 + r.under),
        RowContent::ToolImages { .. } => above_default(160.0 + r.under),
        _ => None,
    }
}
