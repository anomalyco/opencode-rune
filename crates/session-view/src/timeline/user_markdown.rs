//! Markdown rendering, detection, visual line counting, and row memo stamps for user bubbles.
//!
//! Gated behind the `User message Markdown` (`⌘⇧K` › Timeline, default `On`) knob. Plain human
//! messages with no Markdown syntax (`has_markdown == false`, including multi-paragraph prose,
//! bare URLs, `@` mentions, and `<angle>` text) stay on the plain `text(...)` path so they render
//! pixel-identical to plain mode.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;
use std::rc::Rc;

use opencode_kit::mention::{self, MentionKind};
use rune::{Color, El, LinkPaint, Span, TextStyle, Tx};
use rune_kit::Markdown;
use rune_kit::markdown::{Block, Dialect, parse_cached_with};

use crate::TimelineHost;
use crate::palette::Pal;
use crate::style::{CODE, CODE_LINK, CodeWrap, bubble_font, bubble_headings, user_markdown_style};
use crate::user_parts::{
    recorded_mentions, session_link, session_of_link, session_of_raw_link, short_session_id,
};

/// Parse dialect used to render and index Markdown user bubbles: single newlines become line
/// breaks (matching Shift+Return in the composer) and raw `<tag>` text stays literal.
pub const DIALECT: Dialect = Dialect::new().hard_breaks(true).html_as_text(true);

/// Detection dialect: identical to [`DIALECT`] with bare-URL autolinking off so plain prompts
/// containing a bare `https://…` link keep using the plain-text bubble renderer.
const CHECK_DIALECT: Dialect = Dialect::new().autolink(false).hard_breaks(true).html_as_text(true);

const MENTION_LINK: &str = "opencode-user-mention:";

/// Whether `src` contains Markdown block or inline syntax beyond plain paragraphs and bare URLs.
pub fn has_markdown(src: &str) -> bool {
    if src.trim().is_empty() {
        return false;
    }
    let blocks = parse_cached_with(src, CHECK_DIALECT);
    blocks.iter().any(|b| match b {
        Block::Para(inl) => !inl.spans.is_empty() || !inl.links.is_empty(),
        _ => true,
    })
}

/// Whether `User message Markdown` (`⌘⇧K` › Timeline) is enabled on this UI thread.
#[inline]
pub fn enabled() -> bool {
    opencode_ui::readability::user_markdown()
}

/// Whether `src` should render through [`view`] on this frame.
#[inline]
pub fn active_on(src: &str) -> bool {
    enabled() && has_markdown(src)
}

fn inline_height(text: &str, font: TextStyle, width: f32) -> f32 {
    if text.is_empty() {
        return font.line_px();
    }
    let hard = text.split('\n').count() as f32 * font.line_px();
    let (_, h) = rune::text::measure_with(
        text,
        &[],
        font,
        Some(width.max(1.0)),
        rune::text::RichLayoutOptions::new().wrap_anywhere(),
    );
    h.max(hard)
}

fn block_margins(block: &Block, in_item: bool, is_last: bool) -> (f32, f32) {
    match block {
        Block::Para(_) => (0.0, if in_item && is_last { 0.0 } else { 8.0 }),
        Block::Heading(lvl, _) => match lvl {
            1 => (12.0, 4.0),
            2 => (10.0, 4.0),
            3 => (8.0, 3.0),
            _ => (8.0, 2.0),
        },
        Block::List { .. } => (4.0, 8.0),
        Block::Quote(_) | Block::Code(_) | Block::Diff(_) | Block::Mermaid(_) | Block::Table(_) => (6.0, 8.0),
        Block::Rule => (10.0, 10.0),
        Block::Image { .. } => (8.0, 8.0),
    }
}

fn blocks_height(blocks: &[Block], width: f32, list_depth: usize, in_item: bool) -> f32 {
    let body_font = bubble_font(true);
    let headings = bubble_headings();
    let avail = width.max(1.0);
    let mut total = 0.0f32;
    let mut prev_bot: Option<f32> = None;
    for (idx, block) in blocks.iter().enumerate() {
        let (top_m, bot_m) = block_margins(block, in_item, idx + 1 == blocks.len());
        if let Some(pb) = prev_bot {
            total += pb.max(top_m);
        }
        prev_bot = Some(bot_m);
        total += match block {
            Block::Para(inl) => inline_height(&inl.text, body_font, avail),
            Block::Heading(lvl, inl) => {
                let font = headings[(*lvl as usize).clamp(1, 4) - 1];
                inline_height(&inl.text, font, avail)
            }
            Block::Code(code) | Block::Diff(code) => {
                let lines = code.trim_end_matches('\n').split('\n').count().max(1);
                lines as f32 * CODE.line_px() + 17.0
            }
            Block::Mermaid(_) => 180.0,
            Block::List { start, items } => {
                let indent = if list_depth == 0 {
                    20.0
                } else if start.is_some() {
                    22.0
                } else {
                    14.0
                };
                let item_w = (avail - indent).max(1.0);
                items.iter().enumerate().fold(0.0, |acc, (k, item)| {
                    acc + (if k > 0 { 3.0 } else { 0.0 }) + blocks_height(item, item_w, list_depth + 1, true)
                })
            }
            Block::Quote(inner) => blocks_height(inner, (avail - 8.5).max(1.0), list_depth, false),
            Block::Table(t) => 41.0 + (t.rows.len() as f32) * 36.0,
            Block::Rule => 1.0,
            Block::Image { .. } => 160.0,
        };
    }
    total
}

/// Estimated rendered height (in points) of Markdown `src` laid out at `width` inside a user bubble.
pub fn visual_height(src: &str, width: f32) -> f32 {
    if src.trim().is_empty() {
        return 0.0;
    }
    let blocks = parse_cached_with(src, DIALECT);
    blocks_height(&blocks, width, 0, false)
}

/// Visual line count of Markdown `src` at `width` in units of [`bubble_font`]'s line height.
pub fn visual_lines(src: &str, width: f32) -> usize {
    let lh = bubble_font(true).line_px().max(1.0);
    (visual_height(src, width) / lh).round() as usize
}

fn escape_label(t: &str) -> String {
    let mut out = String::with_capacity(t.len());
    for c in t.chars() {
        if matches!(c, '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '#' | '~' | '|' | '!' | '(' | ')') {
            out.push('\\');
        }
        out.push(if c == '\n' { ' ' } else { c });
    }
    out
}

/// Byte spans in `src` occupied by fenced code blocks, inline backtick spans, or `[...](...)` links,
/// where `@` mentions must not be rewritten into synthetic Markdown links.
fn protected_spans(src: &str) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut fence: Option<(u8, usize, usize)> = None;
    let mut line_start = 0usize;
    for line in src.split_inclusive('\n') {
        let at = line_start;
        line_start += line.len();
        let trimmed = line.trim_start_matches(' ');
        let indent = line.len() - trimmed.len();
        let bytes = trimmed.as_bytes();
        let run = |ch: u8| bytes.iter().take_while(|&&b| b == ch).count();
        if let Some((ch, n, start)) = fence {
            if indent < 4 && run(ch) >= n && trimmed[run(ch)..].trim().is_empty() {
                out.push(start..line_start);
                fence = None;
            }
            continue;
        }
        if indent < 4 && (run(b'`') >= 3 || run(b'~') >= 3) {
            let ch = if run(b'`') >= 3 { b'`' } else { b'~' };
            fence = Some((ch, run(ch), at));
            continue;
        }
        let b = src.as_bytes();
        let mut i = at;
        while i < line_start {
            match b[i] {
                b'\\' => i += 2,
                b'`' => {
                    let n = b[i..line_start].iter().take_while(|&&c| c == b'`').count();
                    let ticks = &src[i..i + n];
                    if let Some(close) = src[i + n..line_start].find(ticks).map(|c| i + n + c) {
                        out.push(i..close + n);
                        i = close + n;
                    } else {
                        i += n;
                    }
                }
                b'[' => {
                    if let Some(close_b) = src[i + 1..line_start].find(']').map(|c| i + 1 + c)
                        && b.get(close_b + 1) == Some(&b'(')
                        && let Some(close_p) = src[close_b + 2..line_start].find(')').map(|c| close_b + 2 + c)
                    {
                        out.push(i..close_p + 1);
                        i = close_p + 1;
                        continue;
                    }
                    i += 1;
                }
                _ => i += 1,
            }
        }
    }
    if let Some((_, _, start)) = fence {
        out.push(start..src.len());
    }
    out
}

fn mention_tag(kind: MentionKind) -> &'static str {
    match kind {
        MentionKind::File => "file",
        MentionKind::Image => "image",
        MentionKind::Directory => "dir",
        MentionKind::Agent => "agent",
        MentionKind::Skill => "skill",
        MentionKind::Session => "session",
    }
}

/// Rewrites recorded composer `@` mentions and `@session:ses_<id>` tokens outside code/links into
/// styled Markdown links when Find is not highlighting raw offsets.
fn rewrite_mentions<S: TimelineHost>(s: &S, id: &str, body: &str) -> (Option<String>, Vec<(String, String)>, bool) {
    let mentions = mention::user_mentions(id);
    let has_session_tok = body.contains("@session:ses_");
    if mentions.is_empty() && !has_session_tok {
        return (None, Vec::new(), false);
    }
    let protected = protected_spans(body);
    let overlaps = |r: &Range<usize>| protected.iter().any(|p| p.start < r.end && r.start < p.end);

    enum Token<'a> {
        Mention(Range<usize>, MentionKind),
        Session(Range<usize>, &'a str),
    }

    let mut tokens: Vec<Token<'_>> = recorded_mentions(body, &mentions)
        .filter(|m| !overlaps(&m.range))
        .map(|m| Token::Mention(m.range.clone(), m.kind))
        .collect();
    for (r, sid) in mention::session_tokens(body) {
        if !overlaps(&r) {
            tokens.push(Token::Session(r, sid));
        }
    }
    if tokens.is_empty() {
        return (None, Vec::new(), false);
    }
    tokens.sort_by_key(|t| match t {
        Token::Mention(r, _) | Token::Session(r, _) => r.start,
    });

    let mut out = String::with_capacity(body.len() + 32);
    let mut tips = Vec::new();
    let mut has_mention = false;
    let mut at = 0usize;
    for tok in tokens {
        match tok {
            Token::Mention(r, kind) => {
                if r.start < at {
                    continue;
                }
                out.push_str(&body[at..r.start]);
                let raw = &body[r.clone()];
                let label = raw.strip_prefix('@').filter(|x| !x.is_empty()).unwrap_or(raw);
                out.push_str(&format!("[{}]({}{})", escape_label(label), MENTION_LINK, mention_tag(kind)));
                has_mention = true;
                at = r.end;
            }
            Token::Session(r, sid) => {
                if r.start < at {
                    continue;
                }
                out.push_str(&body[at..r.start]);
                let info = s.session_ref(sid);
                let title = info
                    .as_ref()
                    .map(|i| i.title.as_str())
                    .filter(|t| !t.trim().is_empty())
                    .map(str::to_owned)
                    .or_else(|| s.session_title(sid));
                let shown = title.as_deref().unwrap_or_else(|| short_session_id(sid));
                let url = session_link(sid);
                tips.push((url.clone(), crate::user_parts::session_tip(sid, title.as_deref())));
                out.push_str(&format!("[@{}]({url})", escape_label(shown)));
                at = r.end;
            }
        }
    }
    out.push_str(&body[at..]);
    (Some(out), tips, has_mention)
}

/// Auxiliary memo stamp for Markdown-specific host state on a user row (`Some(0)` for plain rows).
pub fn memo_aux<S: TimelineHost>(s: &S, session: &str, row_key: &str, body: &str) -> u64 {
    if !active_on(body) {
        return 0;
    }
    let mut h = DefaultHasher::new();
    let has_fence = body.contains("```") || body.contains("~~~");
    s.wrap_code_blocks().hash(&mut h);
    crate::timeline::group_hash::code_wrap_stamp(s.code_wrap_overrides(), row_key).hash(&mut h);
    if has_fence {
        crate::copied::stamp(s).hash(&mut h);
    }
    if body.contains('`') {
        (s.session_directory(session), s.code_links_version()).hash(&mut h);
    }
    if has_fence && crate::timeline::group_hash::has_mermaid_fence(body) {
        (crate::diagram::shown_id(), s.diagrams().open_id(), s.diagrams().hidden_in(body)).hash(&mut h);
    }
    if body.contains("![") {
        let m = s.media_store();
        (m.markdown.version(), m.viewing.as_ref().map(|v| v.id.as_str())).hash(&mut h);
    }
    if rune_kit::math::may_have_math(body) {
        crate::timeline::row_height::math_version_tracked().hash(&mut h);
        rune_kit::math::version(row_key).hash(&mut h);
    }
    if body.contains("ses_") {
        crate::session_chips::version(s, body).hash(&mut h);
    }
    h.finish().max(1)
}

/// Renders `body` as compact user-bubble Markdown (`rune_kit::Markdown`) with `bubble_font`,
/// scaled-down headings, readable inline-code fill on `p.layer2` / `p.layer1`, clickable links,
/// session chips, inline-code file links, Find highlights, and original-Markdown source copy.
#[allow(clippy::too_many_arguments)]
pub fn view<S: TimelineHost>(
    s: &S,
    p: &Pal,
    session: &str,
    id: &str,
    body: &str,
    pending: bool,
    ink: Color,
    width: f32,
) -> El {
    let row_key = format!("u-{id}");
    let hits = (!pending).then(|| s.find_row_hits(&row_key)).flatten();
    let (mention_src, mut tips, has_mention_links) = if hits.is_none() {
        rewrite_mentions(s, id, body)
    } else {
        (None, Vec::new(), false)
    };
    let after_mentions = mention_src.as_deref().unwrap_or(body);
    let chip_src = if hits.is_none() {
        let c = crate::session_chips::chips(s, after_mentions);
        if c.is_some() {
            tips.extend(crate::session_chips::tips(s, after_mentions));
        }
        c
    } else {
        None
    };
    let md_src = chip_src.as_deref().unwrap_or(after_mentions);
    let rewritten = mention_src.is_some() || chip_src.is_some();

    let style = user_markdown_style(p, ink, width.max(1.0)).math_scale(crate::scroller::device_scale());
    let full_style = Rc::new(style.clone());
    let pal = *p;
    let code_links = s.code_links(md_src, false);
    let code_click = code_links.clone();
    let code_help = code_links.clone();
    let code_menu = code_links.clone();
    let code_wrap = CodeWrap::of(s, &row_key);
    let wrap_default = code_wrap.default;
    let wrap_scope = code_wrap.scope.clone();
    let copied = crate::copied::current(s);
    let highlights = if !pending { s.find_markdown_highlights(p, &row_key) } else { Vec::new() };
    let has_session_refs = !tips.is_empty() || md_src.contains("session-raw:") || md_src.contains("session:");
    let msg_session = (!session.is_empty()).then(|| session.to_owned());
    let msg_id = id.to_owned();
    let media = crate::images::markdown::MdMedia {
        message: Some(Rc::from(id)),
        scope: Some(Rc::from(row_key.as_str())),
        ..crate::images::md_media(s)
    };

    let mut md = Markdown::new(md_src)
        .dialect(DIALECT)
        .style(style)
        .highlights(highlights)
        .selectable(true)
        .copy_source(!rewritten)
        .scroll_wide(true)
        .wrap_anywhere(true)
        .wrap_code(wrap_default)
        .diagram_frame(move |card, d| crate::diagram::frame::<S>(&pal, card, d, &full_style))
        .diagram_frame_key((
            pal.theme,
            pal.generation,
            pal.dark,
            pal.forced,
            pal.readable,
            opencode_ui::readability::stamp(),
            opencode_i18n::locale().id(),
            crate::diagram::shown_id(),
        ))
        .code_frame_key((
            pal.theme,
            pal.generation,
            pal.dark,
            pal.forced,
            pal.readable,
            opencode_ui::readability::stamp(),
            opencode_i18n::locale().id(),
            &copied,
            wrap_default,
            &wrap_scope,
            crate::scroller::device_scale().to_bits(),
        ))
        .code_frame(move |card, c| crate::style::code_card::<S>(&pal, card, c, &copied, wrap_default, &wrap_scope, None))
        .on_link_tx(move |s: &mut S, url: &str, tx: &mut Tx| {
            if url.starts_with(MENTION_LINK) {
                return;
            }
            match session_of_link(url) {
                Some(_) if tx.button() == rune::PointerButton::Middle => {}
                Some(sid) => {
                    if s.can_open_session() {
                        s.open_session(sid, tx);
                    }
                }
                None if session_of_raw_link(url).is_some() => {}
                None if url
                    .strip_prefix(CODE_LINK)
                    .is_some_and(|code| !code_click.as_ref().is_some_and(|f| f.contains_key(code))) => {}
                None => {
                    tx.instant();
                    s.open_link(url, tx);
                }
            }
        })
        .link_help(move |url| {
            if url.starts_with(MENTION_LINK) || session_of_raw_link(url).is_some() {
                return None;
            }
            if let Some(code) = url.strip_prefix(CODE_LINK)
                && let Some(tip) = code_help.as_ref().and_then(|f| f.get(code))
            {
                return tip.clone();
            }
            tips.iter()
                .find(|(l, _)| l == url)
                .map(|(_, t)| t.clone())
                .or_else(|| S::reply_link_help(url))
        });

    if !has_mention_links {
        md = md.link_targets(|url| !url.starts_with(MENTION_LINK));
    }
    if has_session_refs || has_mention_links {
        let mention_fill = p.text.alpha(if p.dark { 0.075 } else { 0.065 });
        md = md.link_style(move |url| {
            if has_mention_links && url.starts_with(MENTION_LINK) {
                let rest = Span::new(0, 0).color(ink).bg(mention_fill, 4.0);
                return Some((rest, LinkPaint::new().color(ink)));
            }
            crate::session_chips::look(&pal, url)
        });
        if has_mention_links && p.forced {
            let border = p.border;
            md = md.link_ring(move |url| url.starts_with(MENTION_LINK).then_some((border, 0.5)));
        }
    }
    if let Some(overrides) = code_wrap.overrides {
        let scope = code_wrap.scope;
        let mut scoped: Vec<(&str, bool)> = overrides
            .iter()
            .filter_map(|(k, &v)| k.strip_prefix(&*scope).filter(|r| r.starts_with(':')).map(|r| (r, v)))
            .collect();
        scoped.sort_unstable_by_key(|(k, _)| *k);
        md = md
            .code_wrap_key((wrap_default, &scoped))
            .code_wrap(move |index, _| overrides.get(&format!("{scope}:{index}")).copied().unwrap_or(wrap_default));
    }
    if let Some(found) = code_links {
        md = md.code_link(p.v2.text_code_path, move |code| {
            found.contains_key(code).then(|| format!("{CODE_LINK}{code}"))
        });
    }
    md = md.on_link_secondary(move |s: &mut S, url: &str, press, tx: &mut Tx| {
        if let Some(sid) = session_of_link(url).or_else(|| session_of_raw_link(url)) {
            s.session_chip_menu(sid, press, tx);
        } else if url.starts_with(MENTION_LINK)
            || url
                .strip_prefix(CODE_LINK)
                .is_some_and(|code| !code_menu.as_ref().is_some_and(|f| f.contains_key(code)))
            || !s.reply_link_menu(url, press, tx)
        {
            let at = crate::images::menu::MenuAt {
                session: msg_session.clone().or_else(|| s.active_session_id().map(str::to_owned)),
                message: Some(msg_id.clone()),
                image: None,
            };
            s.context_menu(at, press, tx);
        }
    });

    let build_el = || {
        let mut root = crate::images::markdown_pictures::<S>(p, md, media)
            .build(crate::palette::kit(p))
            .selection_group(false)
            .key(format!("text-{id}"));
        if rewritten {
            let raw: Rc<str> = Rc::from(body);
            root = root.selection_copy(move |sel| {
                (sel.texts().iter().any(rune::SelectedText::is_selected)
                    && sel.texts().iter().all(|t| t.is_whole() || t.is_empty()))
                .then(|| raw.to_string())
            });
        }
        root
    };
    if rune_kit::math::may_have_math(body) {
        rune_kit::math::collect(&row_key, build_el)
    } else {
        build_el()
    }
}