//! Settled-prefix Markdown memoization for streaming `TurnText` rows.
//!
//! While an assistant reply streams (`tick.stream` or `line_reveal` pacing), splitting `src` at the
//! last safe top-level CommonMark blank-line boundary lets the entire settled prefix live inside a
//! single `rune::memo("{row_key}-md-prefix", ...)` boundary. Subsequent streaming deltas skip
//! re-parsing, rebuilding, flattening, and applying all earlier blocks and only render the active
//! trailing block. When any construct that can cross blank lines or interact globally is present
//! (open fences, link reference definitions, display math, raw HTML blocks, active Find hits,
//! multi-block images, or active code-block copy/wrap overrides across split fences), this module
//! falls back cleanly to single-pass rendering.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;

use rune::{El, col};
use rune_kit::markdown::StreamSourceKey;

use super::row_height::{FLAG_MATH, TextScan};
use crate::TimelineHost;
use crate::palette::Pal;
use crate::style::{CodeWrap, MarkdownHints};

/// Minimum settled prefix byte length before splitting pays for a dedicated memo boundary.
const MIN_PREFIX_BYTES: usize = 64;

/// Explicit CommonMark / GFM line-scanner state machine.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ScanState {
    Normal,
    InFence { ch: u8, len: usize },
    InHtmlComment,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    Para,
    Heading(u8),
    Code,
    List,
    Quote,
    Rule,
    Table,
}

pub(super) struct StreamSplit {
    pub(super) split: usize,
    pub(super) seam_mt: f32,
    pub(super) settled_fences: usize,
    pub(super) settled_has_img: bool,
    pub(super) settled_has_link: bool,
    pub(super) tail_has_fence: bool,
    pub(super) tail_has_img: bool,
    pub(super) tail_hints: MarkdownHints,
    pub(super) tail_dir: Option<rune::Direction>,
}

#[inline]
fn table_margin() -> [f32; 2] {
    if opencode_ui::readability::table_look() == opencode_ui::readability::TableLook::LegacyTray {
        [12.0, 16.0]
    } else {
        [16.0, 16.0]
    }
}

/// Top/bottom margins matching `rune-kit-core/src/markdown/style.rs:244-249` and
/// `crates/opencode-ui/src/style.rs:438, 525`.
#[inline]
fn block_margins(kind: BlockKind, tbl: [f32; 2]) -> (f32, f32) {
    match kind {
        BlockKind::Para => (0.0, 12.0),
        BlockKind::Heading(1) => (28.0, 12.0),
        BlockKind::Heading(2) => (24.0, 10.0),
        BlockKind::Heading(_) => (20.0, 8.0),
        BlockKind::Code => (12.0, 24.0),
        BlockKind::List => (8.0, 12.0),
        BlockKind::Quote => (16.0, 16.0),
        BlockKind::Rule => (20.0, 20.0),
        BlockKind::Table => (tbl[0], tbl[1]),
    }
}

/// Exact collapsed vertical margin at a top-level block seam, matching
/// `rune-kit-core/src/markdown/render/blocks/stack.rs:211-217`.
#[inline]
fn seam_margin(prev: BlockKind, next: BlockKind, tbl: [f32; 2]) -> f32 {
    let (_, prev_mb) = block_margins(prev, tbl);
    let (next_mt, _) = block_margins(next, tbl);
    match next {
        BlockKind::Heading(_) | BlockKind::Rule => next_mt.max(prev_mb),
        _ if matches!(prev, BlockKind::Heading(_)) => prev_mb,
        _ => next_mt.max(prev_mb),
    }
}

fn leading_indent(line: &str) -> (usize, &str) {
    let bytes = line.as_bytes();
    let mut cols = 0usize;
    let mut i = 0usize;
    while i < bytes.len() && cols < 4 {
        match bytes[i] {
            b' ' => {
                cols += 1;
                i += 1;
            }
            b'\t' => {
                cols = 4;
                i += 1;
            }
            _ => break,
        }
    }
    (cols, &line[i..])
}

fn fence_open(rest: &str) -> Option<(u8, usize)> {
    let b = rest.as_bytes();
    let ch = *b.first()?;
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let len = b.iter().take_while(|&&c| c == ch).count();
    if len < 3 {
        return None;
    }
    if ch == b'`' && b[len..].contains(&b'`') {
        return None;
    }
    Some((ch, len))
}

fn fence_close(rest: &str, ch: u8, len: usize) -> bool {
    let b = rest.as_bytes();
    let run = b.iter().take_while(|&&c| c == ch).count();
    run >= len && b[run..].iter().all(|&c| c == b' ' || c == b'\t')
}

fn atx_heading_level(rest: &str) -> Option<u8> {
    let b = rest.as_bytes();
    let hashes = b.iter().take_while(|&&c| c == b'#').count();
    if (1..=6).contains(&hashes) && b.get(hashes).is_none_or(|&c| c == b' ' || c == b'\t') {
        Some(hashes.min(4) as u8)
    } else {
        None
    }
}

fn setext_level(rest: &str) -> Option<u8> {
    let trimmed = rest.trim_end_matches([' ', '\t']);
    let b = trimmed.as_bytes();
    let ch = *b.first()?;
    if (ch == b'=' || ch == b'-') && b.iter().all(|&c| c == ch) {
        Some(if ch == b'=' { 1 } else { 2 })
    } else {
        None
    }
}

fn is_thematic_break(rest: &str) -> bool {
    let b = rest.as_bytes();
    let mut marker = 0u8;
    let mut count = 0usize;
    for &c in b {
        match c {
            b' ' | b'\t' => {}
            b'-' | b'*' | b'_' => {
                if marker == 0 {
                    marker = c;
                } else if c != marker {
                    return false;
                }
                count += 1;
            }
            _ => return false,
        }
    }
    count >= 3
}

fn is_list_marker(rest: &str) -> bool {
    let b = rest.as_bytes();
    if let Some(&first) = b.first()
        && matches!(first, b'-' | b'*' | b'+')
        && b.get(1).is_some_and(|&c| c == b' ' || c == b'\t')
    {
        return true;
    }
    let digits = b.iter().take_while(|c| c.is_ascii_digit()).count();
    (1..=9).contains(&digits)
        && b.get(digits).is_some_and(|&c| c == b'.' || c == b')')
        && b.get(digits + 1).is_some_and(|&c| c == b' ' || c == b'\t')
}

fn is_table_delimiter(rest: &str) -> bool {
    let t = rest.trim_matches([' ', '\t']);
    if t.is_empty() || !t.contains('-') || !t.contains('|') {
        return false;
    }
    t.bytes().all(|b| matches!(b, b'|' | b'-' | b':' | b' ' | b'\t'))
}

fn starts_with_html_block(rest: &str) -> bool {
    if !rest.starts_with('<') {
        return false;
    }
    let b = rest.as_bytes();
    const TAGS: &[&[u8]] = &[b"<pre", b"<script", b"<style", b"<div", b"<table", b"<details"];
    TAGS.iter().any(|tag| {
        b.len() >= tag.len()
            && b[..tag.len()].eq_ignore_ascii_case(tag)
            && b.get(tag.len()).is_none_or(|&c| matches!(c, b' ' | b'\t' | b'>' | b'/'))
    })
}

fn scan_hints(s: &str) -> MarkdownHints {
    let b = s.as_bytes();
    let has_pipe = b.contains(&b'|');
    let has_img = s.contains("![");
    let has_link = has_img || b.contains(&b'[') || s.contains("://") || s.contains("www.");
    let has_ses_raw = s.contains("session-raw:");
    let has_fence = s.contains("```") || s.contains("~~~");
    MarkdownHints { has_pipe, has_img, has_link, has_ses_raw, has_fence }
}

/// Finds the last strong directional character (LTR or RTL) in `s` so neutral paragraphs right
/// after a split seam inherit direction identically to single-pass rendering.
fn last_strong_dir(s: &str) -> Option<rune::Direction> {
    if s.is_ascii() {
        return s.bytes().any(|b| b.is_ascii_alphabetic()).then_some(rune::Direction::Ltr);
    }
    for ch in s.chars().rev() {
        let cp = ch as u32;
        if (0x0590..=0x08FF).contains(&cp) || (0xFB1D..=0xFEFC).contains(&cp) {
            return Some(rune::Direction::Rtl);
        }
        if ch.is_alphabetic() {
            return Some(rune::Direction::Ltr);
        }
    }
    None
}

/// Scans `src` in one linear pass and returns the last safe top-level split boundary before the
/// trailing block, or `None` when single-pass rendering should be used.
pub(super) fn find_stream_split(src: &str) -> Option<StreamSplit> {
    if src.len() < MIN_PREFIX_BYTES + 2 {
        return None;
    }
    let tbl = table_margin();
    let mut lines: Vec<(usize, &str)> = Vec::new();
    let mut pos = 0usize;
    for raw in src.split_inclusive('\n') {
        let stripped = raw.strip_suffix('\n').unwrap_or(raw);
        let clean = stripped.strip_suffix('\r').unwrap_or(stripped);
        lines.push((pos, clean));
        pos += raw.len();
    }
    if lines.len() < 3 {
        return None;
    }

    let mut state = ScanState::Normal;
    let mut saw_blank = false;
    let mut prev_block: Option<BlockKind> = None;
    let mut prev_indent = 0usize;
    let mut prev_has_nested_fence = false;
    let mut fences_closed = 0usize;
    let mut candidate: Option<(usize, f32, usize)> = None;

    for (idx, &(line_start, line)) in lines.iter().enumerate() {
        let (indent, rest) = leading_indent(line);
        let is_blank = rest.is_empty();

        match state {
            ScanState::InFence { ch, len } => {
                if indent <= 3 && fence_close(rest, ch, len) {
                    state = ScanState::Normal;
                    fences_closed += 1;
                    if prev_block.is_some_and(|k| matches!(k, BlockKind::List | BlockKind::Quote)) {
                        prev_has_nested_fence = true;
                    } else {
                        prev_block = Some(BlockKind::Code);
                    }
                }
                continue;
            }
            ScanState::InHtmlComment => {
                if line.contains("-->") {
                    state = ScanState::Normal;
                }
                continue;
            }
            ScanState::Normal => {}
        }

        if is_blank {
            saw_blank = true;
            continue;
        }

        // CommonMark §4.7 link reference definitions can resolve links across the whole document.
        if indent <= 3 && rest.starts_with('[') && rest.contains("]:") {
            return None;
        }
        // Display math and multi-line HTML blocks fall back cleanly to single-pass.
        if indent <= 3 && (rest.starts_with("$$") || starts_with_html_block(rest)) {
            return None;
        }
        if indent <= 3 && rest.starts_with("<!--") {
            if !rest.contains("-->") {
                state = ScanState::InHtmlComment;
            }
            saw_blank = false;
            continue;
        }

        if indent <= 3 && let Some((ch, len)) = fence_open(rest) {
            if saw_blank
                && indent == 0
                && prev_indent < 4
                && !prev_has_nested_fence
                && line_start >= MIN_PREFIX_BYTES
                && let Some(prev) = prev_block
            {
                candidate = Some((line_start, seam_margin(prev, BlockKind::Code, tbl), fences_closed));
            }
            state = ScanState::InFence { ch, len };
            saw_blank = false;
            prev_block = Some(BlockKind::Code);
            prev_indent = indent;
            prev_has_nested_fence = false;
            continue;
        }

        let next_rest = lines.get(idx + 1).map(|(_, l)| leading_indent(l).1);
        let is_list = indent <= 3 && is_list_marker(rest);
        let is_quote = indent <= 3 && rest.starts_with('>');
        let is_rule = indent <= 3 && is_thematic_break(rest);
        let atx = (indent <= 3).then(|| atx_heading_level(rest)).flatten();

        if saw_blank {
            let cur_kind = if let Some(lvl) = atx {
                BlockKind::Heading(lvl)
            } else if is_rule {
                BlockKind::Rule
            } else if is_quote {
                BlockKind::Quote
            } else if is_list {
                BlockKind::List
            } else if next_rest.is_some_and(is_table_delimiter) {
                BlockKind::Table
            } else if let Some(lvl) = next_rest.and_then(setext_level) {
                BlockKind::Heading(lvl)
            } else {
                BlockKind::Para
            };
            let safe_start = indent == 0
                && prev_indent < 4
                && !prev_has_nested_fence
                && !is_list
                && !is_quote
                && !rest.starts_with("![")
                && line_start >= MIN_PREFIX_BYTES;
            if safe_start && let Some(prev) = prev_block {
                candidate = Some((line_start, seam_margin(prev, cur_kind, tbl), fences_closed));
            }
            saw_blank = false;
            if indent > 0 && prev_block == Some(BlockKind::List) {
                if indent >= 4 {
                    prev_indent = indent;
                }
            } else {
                prev_block = Some(cur_kind);
                prev_indent = indent;
                prev_has_nested_fence = false;
            }
        } else {
            if let Some(lvl) = atx {
                prev_block = Some(BlockKind::Heading(lvl));
            } else if prev_block == Some(BlockKind::Para) && indent <= 3 {
                if let Some(lvl) = setext_level(rest) {
                    prev_block = Some(BlockKind::Heading(lvl));
                } else if is_table_delimiter(rest) {
                    prev_block = Some(BlockKind::Table);
                }
            } else if is_rule {
                prev_block = Some(BlockKind::Rule);
            } else if is_quote {
                prev_block = Some(BlockKind::Quote);
            } else if is_list {
                prev_block = Some(BlockKind::List);
            } else if prev_block.is_none() {
                prev_block = Some(BlockKind::Para);
            }
            if indent >= 4 {
                prev_indent = indent;
            }
        }
    }

    let (split, seam_mt, settled_fences) = candidate?;
    if split == 0 || split >= src.len() {
        return None;
    }
    let settled = &src[..split];
    let tail = &src[split..];
    if tail.trim().is_empty() {
        return None;
    }
    let settled_hints = scan_hints(settled);
    let tail_hints = scan_hints(tail);
    Some(StreamSplit {
        split,
        seam_mt,
        settled_fences,
        settled_has_img: settled_hints.has_img,
        settled_has_link: settled_hints.has_link,
        tail_has_fence: tail_hints.has_fence,
        tail_has_img: tail_hints.has_img,
        tail_hints,
        tail_dir: last_strong_dir(settled),
    })
}

/// Attempts to render a streaming Markdown reply as a memoized settled prefix plus an active
/// trailing block. Returns `None` whenever single-pass rendering is required for exact parity.
#[allow(clippy::too_many_arguments)]
pub(super) fn try_render_split<S: TimelineHost>(
    s: &S,
    p: &Pal,
    session: &str,
    row_key: &str,
    src: &str,
    fade: f32,
    message: Option<&str>,
    prompt: Option<rune::Direction>,
    scan: Option<TextScan>,
    tips: &[(String, String)],
    stream_key: Option<StreamSourceKey>,
    style: &rune_kit::MarkdownStyle,
    bool_code_ov: bool,
    row_max_w: f32,
    row_pl: f32,
    msg_rc: Option<&Rc<str>>,
    make_media: &impl Fn() -> Option<crate::images::markdown::MdMedia>,
) -> Option<El> {
    if scan.is_some_and(|sc| sc.has(FLAG_MATH)) || S::rewrite_markdown(src).is_some() {
        return None;
    }
    let info = find_stream_split(src)?;
    if info.settled_has_img && info.tail_has_img {
        return None;
    }
    let copied = crate::copied::current(s);
    if info.settled_fences > 0
        && info.tail_has_fence
        && (!copied.is_empty() || s.code_wrap_overrides().is_some_and(|m| !m.is_empty()))
    {
        return None;
    }

    let settled = &src[..info.split];
    let tail = &src[info.split..];
    let overflow_frame = bool_code_ov.then(|| crate::genui::column_frame_key(s)).flatten();
    let prefix_key = format!("{row_key}-md-prefix");
    let prefix_ver = {
        let mut h = DefaultHasher::new();
        (
            (p.theme, p.generation, p.dark, p.forced, p.readable, opencode_ui::readability::stamp()),
            opencode_i18n::locale().id(),
            crate::scroller::device_scale().to_bits(),
            crate::style::hover_none(),
            (
                row_max_w.to_bits(),
                row_pl.to_bits(),
                bool_code_ov,
                crate::style::content_w().to_bits(),
                overflow_frame.as_deref(),
            ),
            (prompt, message, session, row_key, tips, S::reply_link_help_version()),
        )
            .hash(&mut h);
        match stream_key {
            Some(k) if k.len == src.len() => (1u8, k.source_id, k.epoch, info.split).hash(&mut h),
            _ => (0u8, settled).hash(&mut h),
        }
        if info.settled_fences > 0 {
            (
                crate::copied::stamp(s),
                s.wrap_code_blocks(),
                super::group_hash::code_wrap_stamp(s.code_wrap_overrides(), row_key),
                crate::genui::width(s).to_bits(),
                crate::genui::diagram_width(s).to_bits(),
                crate::diagram::shown_id(),
                s.diagrams().hidden_in(settled),
            )
                .hash(&mut h);
        }
        if info.settled_has_img || info.settled_has_link {
            let m = s.media_store();
            (
                m.markdown.version(),
                m.viewing.as_ref().map(|v| v.id.as_str()),
                s.session_directory(session),
            )
                .hash(&mut h);
        }
        h.finish()
    };

    let prefix_el = rune::memo(prefix_key.as_str(), prefix_ver, || {
        let wrap = CodeWrap::of(s, row_key).with_overflow_frame(overflow_frame.clone());
        let settled_hints = scan_hints(settled);
        crate::style::markdown_styled_wrap_scanned::<S, (&[std::ops::Range<usize>], rune_kit::Highlight)>(
            p,
            settled,
            0.0,
            false,
            style.clone(),
            Vec::new(),
            copied.clone(),
            msg_rc.cloned(),
            make_media,
            tips,
            prompt,
            None,
            wrap,
            Some(settled_hints),
            None,
        )
        .key(prefix_key.clone())
    });

    // Derive a tail-scoped verified `StreamSourceKey` sharing `source_id` so `VerifiedCache`
    // reuses a single slot per streaming row and resets cleanly via `EpochMismatch` when `split` advances.
    let tail_stream_key = stream_key.filter(|k| k.len == src.len()).map(|k| {
        let mixed_epoch = k.epoch.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ (info.split as u64);
        StreamSourceKey::new(k.source_id, mixed_epoch, tail.len())
    });
    let tail_wrap = CodeWrap::of(s, row_key).with_overflow_frame(overflow_frame);
    let tail_el = crate::style::markdown_styled_wrap_scanned::<S, (&[std::ops::Range<usize>], rune_kit::Highlight)>(
        p,
        tail,
        fade,
        true,
        style.clone(),
        Vec::new(),
        copied,
        msg_rc.cloned(),
        make_media,
        tips,
        info.tail_dir.or(prompt),
        None,
        tail_wrap,
        Some(info.tail_hints),
        tail_stream_key,
    )
    .key("md-tail");
    let tail_el = if info.seam_mt > 0.0 { tail_el.mt(info.seam_mt) } else { tail_el };
    Some(col().w_full().child(prefix_el).child(tail_el))
}