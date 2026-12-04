//! Execute's View code sheet (`ExecuteDetails`): an Editor Sheet (`10 pt` corners, `38 pt` header
//! with exception-only status, continuous `36 pt` left gutter rail with `1, 2…` on code and
//! `→` / `!` on output/error, horizontal scroll with no soft-wrap, independent per-zone scrolling,
//! top-right hover-reveal copy icon with soft backdrop, and passive triple-click-to-copy).
//! Escape or a click outside closes it.

use std::borrow::Cow;
use std::rc::Rc;

use opencode_kit::model::{Message, Part, ToolStatus};
use rune::{
    Color, Cx, Direction, El, GrowthSpec, Shadow, Span, TextStyle, Transition, Tx, col, el, icon,
    row, text,
};

use super::Call;
use super::diff::{Side, expand_tabs, syntax};
use super::log::Excerpt;
use crate::TimelineHost;
use crate::focus::FocusExt;
use crate::palette::{Elevate as _, Pal};
use crate::scroller::{Bar, border_width, native_bar, scroller};
use crate::style::{
    CODE, HOVER_FADE, INSTANT, UI, UI_MED, activity_ring_sized, align_baseline, hover_none,
    readable,
};

const RADIUS: f32 = 10.0;
const HEADER_H: f32 = 38.0;
const GUTTER_MIN_W: f32 = 36.0;
const LINE_H: f32 = 22.0;
const PAD_Y: f32 = 7.0;
const CODE_PL: f32 = 14.0;
const CODE_PR: f32 = 38.0;
const ZONE_SOLO_CAP: f32 = 360.0;

const MAX_JSON_FORMAT_BYTES: usize = 16 * 1024;
const MAX_SYNTAX_BYTES: usize = 32 * 1024;
const MAX_SHAPED_LINE_BYTES: usize = 4096;
const VIRTUAL_LINES: usize = 120;

const TITLE_FONT: TextStyle = TextStyle::new(13.5, 530.0).lh(18.0).tracking(-0.08);
const STATUS_FONT: TextStyle = TextStyle::new(12.0, 530.0).lh(16.0);
const CODE_FONT: TextStyle = CODE.lh(LINE_H);
const GUTTER_FONT: TextStyle = TextStyle::new(12.0, 440.0).mono().lh(LINE_H);

/// The key in [`TimelineHost::expanded`] that holds the dialog open on call `id` of `session`.
pub fn key(session: &str, id: &str) -> String {
    format!("execute-details:{session}:{id}")
}

/// What the dialog shows, read from the call.
struct Details {
    id: String,
    code: String,
    output: String,
    error: Option<String>,
    status: ToolStatus,
}

/// Calibrated Editor Sheet surface tokens across Default (`oc-2`) and custom themes. Every zone
/// and gutter fill is resolved opaque so `sticky_left` rails and hover copy backdrops never bleed.
struct SheetPal {
    scrim: Color,
    bg: Color,
    gutter: Color,
    gutter_rule: Color,
    err_bg: Color,
    err_gutter: Color,
    err_gutter_rule: Color,
    elevation: [Shadow; 4],
}

impl SheetPal {
    fn new(p: &Pal) -> Self {
        let hex = |s: &str, fb: Color| rune::color::hex(s).unwrap_or(fb);
        let drop = |y: f32, blur: f32, spread: f32, color: Color| Shadow { y, blur, spread, color, ..Shadow::default() };
        if p.theme > 0 || p.forced {
            let mixer = if p.dark { Color::WHITE } else { Color::BLACK };
            let bg = p.code_bg;
            let gutter = crate::palette::over(bg, mixer, 0.035);
            let gutter_rule = opencode_ui::palette::flat(if p.forced { p.border } else { p.border_muted }, gutter);
            let err_bg = opencode_ui::palette::over(bg, p.danger, if p.dark { 0.10 } else { 0.06 });
            let err_gutter = opencode_ui::palette::over(err_bg, p.danger, if p.dark { 0.08 } else { 0.06 });
            let err_rule = p.danger_border.alpha(if p.forced { 0.80 } else { 0.40 });
            return Self {
                scrim: p.scrim.alpha((p.scrim.a * 0.65).clamp(0.18, 0.45)),
                bg,
                gutter,
                gutter_rule,
                err_bg,
                err_gutter,
                err_gutter_rule: opencode_ui::palette::flat(err_rule, err_gutter),
                elevation: p.overlay,
            };
        }
        if p.dark {
            let (bg, gutter, err_bg) = (hex("#141416", p.code_bg), hex("#19191c", p.layer1), hex("#221213", p.danger_bg));
            let err_gutter = opencode_ui::palette::over(err_bg, hex("#b4282d", p.danger), 0.10);
            Self {
                scrim: Color::BLACK.alpha(0.38),
                bg,
                gutter,
                gutter_rule: opencode_ui::palette::flat(p.border_muted, gutter),
                err_bg,
                err_gutter,
                err_gutter_rule: opencode_ui::palette::flat(p.danger_border.alpha(0.38), err_gutter),
                elevation: [
                    drop(18.0, 40.0, 0.0, Color::BLACK.alpha(0.52)),
                    drop(4.0, 10.0, 0.0, Color::BLACK.alpha(0.38)),
                    drop(0.0, 0.0, 0.5, Color::WHITE.alpha(0.14)),
                    drop(-0.5, 0.0, 0.0, Color::WHITE.alpha(0.08)),
                ],
            }
        } else {
            let (bg, gutter, err_bg) = (hex("#ffffff", p.bg_base), hex("#f5f5f7", p.layer1), hex("#fdf3f2", p.danger_bg));
            let err_gutter = opencode_ui::palette::over(err_bg, hex("#b4282d", p.danger), 0.10);
            Self {
                scrim: Color::BLACK.alpha(0.20),
                bg,
                gutter,
                gutter_rule: opencode_ui::palette::flat(p.border_muted, gutter),
                err_bg,
                err_gutter,
                err_gutter_rule: opencode_ui::palette::flat(p.danger_border.alpha(0.55), err_gutter),
                elevation: [
                    drop(18.0, 38.0, 0.0, Color::BLACK.alpha(0.11)),
                    drop(4.0, 10.0, 0.0, Color::BLACK.alpha(0.07)),
                    drop(0.0, 0.0, 0.5, Color::BLACK.alpha(0.11)),
                    Shadow::default(),
                ],
            }
        }
    }
}

/// The open dialog, over the whole window: a scrim, and the Editor Sheet dialog.
pub fn overlay<S: TimelineHost>(s: &S, p: &Pal, cx: &Cx<S>) -> Vec<El> {
    let Some(open) = s.expanded().iter().find(|k| k.starts_with("execute-details:")).cloned() else { return Vec::new() };
    let Some((session, id)) = open.trim_start_matches("execute-details:").split_once(':') else { return Vec::new() };
    let Some(d) = s.with_transcript(session, |t| find(t, id)).flatten() else { return Vec::new() };
    let [win_w, win_h] = cx.layout_size("window").unwrap_or([1280.0, 820.0]);
    let size = crate::dialog::DialogSize::Large;
    let (w, max_dialog_h) = (size.width(win_w), size.height(win_h));
    let (sp, hairline) = (SheetPal::new(p), border_width(0.5));
    let close = move |s: &mut S| s.expanded_mut().retain(|k| !k.starts_with("execute-details:"));

    let (formatted_out, json_bytes) = if d.error.is_none() && !d.output.is_empty() && d.output.len() <= MAX_JSON_FORMAT_BYTES {
        format_execute_output(&d.output)
    } else {
        (String::new(), None)
    };
    let shown_out = if formatted_out.is_empty() { d.output.as_str() } else { formatted_out.as_str() };
    let has_second_zone = d.error.is_some() || !shown_out.is_empty();

    let count_lines = |t: &str| t.bytes().filter(|&b| b == b'\n').count() + 1;
    let code_lines = count_lines(&d.code);
    let second_lines = match &d.error {
        Some(e) => count_lines(e),
        None if !shown_out.is_empty() => match Excerpt::new(shown_out) {
            Excerpt::Whole(t) => count_lines(t),
            Excerpt::Ends { .. } => 4,
        },
        None => 0,
    };

    // One shared gutter width across Code and Output/Error (`>= 36 pt`) so the vertical divider
    // runs in a single unbroken column from header to bottom edge.
    let digits = code_lines.max(second_lines).to_string().len();
    let gutter_ch = rune::text::measure("0", &[], GUTTER_FONT, None).0;
    let gutter_w = (12.0 + gutter_ch * digits.max(1) as f32).max(GUTTER_MIN_W);

    // Independent per-zone scroll budgets: short zones shrink to fit while freeing height for a
    // long sibling; when both zones are tall, they split `avail` cleanly so neither clips.
    let natural_h = |lines: usize| 2.0 * PAD_Y + lines as f32 * LINE_H;
    let (code_max_h, out_max_h) = if !has_second_zone {
        ((max_dialog_h - HEADER_H - hairline).max(LINE_H + 2.0 * PAD_Y), 0.0)
    } else {
        let avail = (max_dialog_h - HEADER_H - 2.0 * hairline).max(2.0 * (LINE_H + 2.0 * PAD_Y));
        let (half, cn, on) = ((avail * 0.5).floor(), natural_h(code_lines), natural_h(second_lines));
        if cn <= half {
            (cn, (avail - cn).min(ZONE_SOLO_CAP))
        } else if on <= half {
            ((avail - on).min(ZONE_SOLO_CAP), on)
        } else {
            (half, avail - half)
        }
    };

    let mut sheet = col()
        .key("execute-dialog")
        .role("dialog")
        .label_static(opencode_i18n::t!("ui.tool.execute"))
        .w(w)
        .max_h(max_dialog_h)
        .radius(RADIUS)
        .fill(sp.bg)
        .elevate(sp.elevation)
        .clip_rounded(RADIUS)
        .transition(Transition::none())
        .modal(true, close)
        .child(build_header(p, &sp, &d, close))
        .child(el().key("head-rule").w_full().h(hairline).fill(p.border))
        .child(zone(
            s,
            p,
            &sp,
            ZoneSpec {
                dialog_w: w, max_h: code_max_h, gutter_w, hairline, id: &d.id, part: "code",
                region_label: opencode_i18n::t!("ui.tool.execute.code"), copy_text: &d.code,
                copy_label: opencode_i18n::t!("ui.tool.execute.copyCode"), lead_glyph: None, is_error: false,
            },
            ZoneContent::Text { raw: &d.code, lang: (d.code.len() <= MAX_SYNTAX_BYTES).then_some(("js", d.code.len())), ink: None },
        ));

    if let Some(err) = &d.error {
        sheet = sheet.child(el().key("zone-rule").w_full().h(hairline).fill(p.border)).child(zone(
            s,
            p,
            &sp,
            ZoneSpec {
                dialog_w: w, max_h: out_max_h, gutter_w, hairline, id: &d.id, part: "error",
                region_label: opencode_i18n::t!("ui.tool.execute.error"), copy_text: err,
                copy_label: opencode_i18n::t!("ui.toolErrorCard.copyError"), lead_glyph: Some("!"), is_error: true,
            },
            ZoneContent::Text { raw: err, lang: None, ink: Some(p.danger) },
        ));
    } else if !shown_out.is_empty() {
        let content = match Excerpt::new(shown_out) {
            Excerpt::Whole(whole) => {
                let short_scalar = json_bytes.is_none() && second_lines <= 2 && whole.len() <= 64;
                let lang = json_bytes.filter(|&n| n <= MAX_SYNTAX_BYTES).map(|n| ("json", n));
                ZoneContent::Text { raw: whole, lang, ink: short_scalar.then_some(p.term_fg) }
            }
            Excerpt::Ends { first, last, bytes } => ZoneContent::Oversized {
                session: session.to_owned(), call_id: id.to_owned(), preview: format!("{first}\n…\n{last}"), bytes,
            },
        };
        sheet = sheet.child(el().key("zone-rule").w_full().h(hairline).fill(p.border)).child(zone(
            s,
            p,
            &sp,
            ZoneSpec {
                dialog_w: w, max_h: out_max_h, gutter_w, hairline, id: &d.id, part: "output",
                region_label: opencode_i18n::t!("ui.tool.execute.output"), copy_text: shown_out,
                copy_label: opencode_i18n::t!("ui.tool.execute.copyOutput"), lead_glyph: Some("→"), is_error: false,
            },
            content,
        ));
    }

    let scrim = el().key("execute-scrim").absolute(0.0, 0.0).w_full().h_full().fill(sp.scrim).transition(Transition::none());
    let modal = col().key("execute-modal").absolute(0.0, 0.0).w_full().h_full().items_center().pt(size.top(win_h)).transition(Transition::none()).child(sheet).raise();
    vec![scrim, modal]
}

fn build_header<S: TimelineHost>(p: &Pal, sp: &SheetPal, d: &Details, close: impl Fn(&mut S) + 'static) -> El {
    let exception = if d.error.is_some() {
        Some(
            row().key("status-failed").gap(5.0).center_y()
                .child(el().size(6.0, 6.0).radius(3.0).fill(p.danger))
                .child(text(opencode_i18n::t!("ui.toolErrorCard.failed")).font(STATUS_FONT).color(p.danger)),
        )
    } else if matches!(d.status, ToolStatus::Running | ToolStatus::Pending) {
        Some(
            row().key("status-running").gap(5.0).center_y()
                .child(activity_ring_sized(p, 13.0))
                .child(text(opencode_i18n::t!("ui.tool.execute.running")).font(STATUS_FONT).color(p.muted)),
        )
    } else {
        None
    };

    row()
        .key("header").w_full().h(HEADER_H).pl(12.0).pr(9.0).gap(8.0).center_y().fill(sp.gutter)
        .child(text(opencode_i18n::t!("ui.tool.execute")).key("title").font(TITLE_FONT).color(p.text))
        .children(exception)
        .child(el().grow(1.0))
        .child(
            row()
                .key("close").role("button").label_static(opencode_i18n::t!("ui.common.close"))
                .help(opencode_i18n::t!("ui.common.close")).size(20.0, 20.0).center().radius(4.0)
                .focus_default(p).hover_group_focus().hover(p.hover).press(p.pressed).hover_motion(INSTANT, INSTANT)
                .on_press_tx(move |s: &mut S, tx: &mut Tx| {
                    tx.instant();
                    close(s);
                })
                .child(icon(&rune_theme_opencode::icons::CLOSE, 16.0).color(p.icon_muted).group_color(p.icon)),
        )
}

struct ZoneSpec<'a> {
    dialog_w: f32,
    max_h: f32,
    gutter_w: f32,
    hairline: f32,
    id: &'a str,
    part: &'static str,
    region_label: &'static str,
    copy_text: &'a str,
    copy_label: &'static str,
    lead_glyph: Option<&'static str>,
    is_error: bool,
}

enum ZoneContent<'a> {
    Text { raw: &'a str, lang: Option<(&'static str, usize)>, ink: Option<Color> },
    Oversized { session: String, call_id: String, preview: String, bytes: usize },
}

fn zone<S: TimelineHost>(s: &S, p: &Pal, sp: &SheetPal, spec: ZoneSpec<'_>, content: ZoneContent<'_>) -> El {
    let band_bg = if spec.is_error { sp.err_bg } else { sp.bg };
    let rail_bg = if spec.is_error { sp.err_gutter } else { sp.gutter };
    let rail_rule = if spec.is_error { sp.err_gutter_rule } else { sp.gutter_rule };
    let num_ink = if spec.is_error { p.danger } else { p.faint };
    let layout = LineLayout {
        dialog_w: spec.dialog_w, gutter_w: spec.gutter_w, hairline: spec.hairline,
        rail_bg, rail_rule, num_ink, lead_glyph: spec.lead_glyph,
    };

    let copy_key = format!("copy-execute-{}-{}", spec.id, spec.part);
    let done = crate::copied::is_copied(s, &copy_key);
    let tip = if done { opencode_i18n::t!("ui.message.copied") } else { spec.copy_label };

    let rail_underlay = el()
        .key("rail-bg").pin(Some(0.0), Some(0.0), None, Some(0.0)).w(spec.gutter_w).fill(rail_bg).inert()
        .child(el().pin(None, Some(0.0), Some(0.0), Some(0.0)).w(spec.hairline).fill(rail_rule).inert());

    let scroll_body = match content {
        ZoneContent::Text { raw, lang, ink } => build_lines::<S>(p, raw, lang, ink, layout),
        ZoneContent::Oversized { session, call_id, preview, bytes } => build_oversized::<S>(p, &session, &call_id, &preview, bytes, layout),
    };

    let viewport = col()
        .w_full().max_h(spec.max_h).shrink().min_h(0.0)
        .focusable(true).tab_index(-1).no_focus_ring().role("region").label_static(spec.region_label)
        .on_any_press({
            let (copy_key, copied) = (copy_key.clone(), spec.copy_text.to_owned());
            move |s: &mut S, btn, pe, tx| {
                let inside = (0.0..=pe.w).contains(&pe.x) && (0.0..=pe.h).contains(&pe.y);
                let on_copy_btn = pe.x >= pe.w - 33.0 && pe.y <= 32.0;
                if !inside || on_copy_btn {
                    tx.live_only();
                    return;
                }
                crate::copied::observe_zone_press(s, &copy_key, btn, [pe.window_x, pe.window_y], &copied, tx);
            }
        });

    let scroll_key = format!("execute-scroll-{}-{}", spec.id, spec.part);
    let scrolled = scroller(scroll_key).scroll_xy().bar(Bar::Styled(native_bar(p))).build::<S>(p, viewport, scroll_body);

    let copied = spec.copy_text.to_owned();
    let button = row()
        .key("copy").role("button").label(tip).help(tip).help_above().help_open(done)
        .size(24.0, 24.0).center().radius(6.0)
        .focus_default(p).hover_group_focus().hover(p.hover).press(p.pressed).hover_motion(INSTANT, INSTANT)
        .on_press_tx({
            let copy_key = copy_key.clone();
            move |s: &mut S, tx: &mut Tx| {
                tx.copy(copied.clone());
                crate::copied::mark_copied(s, copy_key.clone(), tx);
            }
        })
        .child(crate::copied::glyph(s, &copy_key, 14.0, if done { p.success } else { p.icon_muted }));

    let backdrop = el()
        .key("copy-bg").pin(Some(-28.0), Some(-6.0), Some(-7.0), Some(-6.0))
        .clip_fade_linear(28.0, 0.0, 0.0, 6.0).inert()
        .child(el().w_full().h_full().fill(band_bg));
    let idle = if done || hover_none() { 1.0 } else { 0.0 };
    let copy_holder = el().key("copy-holder").size(24.0, 24.0).pin(None, Some(6.0), Some(7.0), None).group_opacity(idle, 1.0).child(backdrop).child(button);

    col()
        .key(spec.part).dir(Direction::Ltr).w_full().fill(band_bg)
        .hover_group_focus().hover_motion(HOVER_FADE, HOVER_FADE)
        .child(rail_underlay).child(scrolled).child(copy_holder)
}

#[derive(Clone, Copy)]
struct LineLayout {
    dialog_w: f32,
    gutter_w: f32,
    hairline: f32,
    rail_bg: Color,
    rail_rule: Color,
    num_ink: Color,
    lead_glyph: Option<&'static str>,
}

fn gutter_cell(layout: LineLayout, n: usize) -> El {
    let mark: Cow<'static, str> = match (n, layout.lead_glyph) {
        (0, Some(g)) => Cow::Borrowed(g),
        _ => Cow::Owned((n + 1).to_string()),
    };
    let label = align_baseline(text(mark.into_owned()).font(GUTTER_FONT).color(layout.num_ink), CODE_FONT, GUTTER_FONT);
    row()
        .key("g").w(layout.gutter_w).h(LINE_H).pr(8.0).justify_end().center_y()
        .fill(layout.rail_bg).sticky_left(0.0).child(label)
        .child(el().pin(None, Some(0.0), Some(0.0), Some(0.0)).w(layout.hairline).fill(layout.rail_rule).inert())
}

fn shape_line(
    p: &Pal,
    raw_line: &str,
    range: std::ops::Range<usize>,
    paint: Option<(&Side, &rune_kit::syntax::SyntaxTheme, usize)>,
    ink: Option<Color>,
    layout: LineLayout,
    n: usize,
) -> El {
    let clipped = raw_line.len() > MAX_SHAPED_LINE_BYTES;
    let slice = if clipped { &raw_line[..raw_line.floor_char_boundary(MAX_SHAPED_LINE_BYTES)] } else { raw_line };
    let spans: Vec<Span> = match (ink, paint) {
        (None, Some((side, theme, limit))) if range.start < limit => {
            theme.spans(&side.within(range.start..(range.start + slice.len()).min(limit)), 0)
        }
        _ => Vec::new(),
    };
    let (mut shown, spans) = expand_tabs(slice, spans);
    if clipped {
        shown.push('…');
    }
    let base_ink = ink.unwrap_or(p.syntax.parameter);
    row()
        .key(format!("l-{n}")).h(LINE_H).items_start()
        .child(gutter_cell(layout, n))
        .child(row().key("c").h(LINE_H).pl(CODE_PL).pr(CODE_PR).center_y().child(readable(p, text(shown).font(CODE_FONT).color(base_ink).spans(spans).nowrap())))
}

fn build_lines<S: TimelineHost>(p: &Pal, raw: &str, lang: Option<(&'static str, usize)>, ink: Option<Color>, layout: LineLayout) -> El {
    let theme = syntax(p);
    let paint = lang.map(|(l, limit)| {
        let prefix = &raw[..raw.floor_char_boundary(limit.min(raw.len()))];
        (Side(rune_kit::syntax::highlight(Some(l), prefix)), limit)
    });

    let mut offsets: Vec<(usize, usize)> = Vec::new();
    let (mut max_cols, mut at) = (0usize, 0usize);
    for line in raw.split('\n') {
        let end = at + line.len();
        offsets.push((at, end));
        max_cols = max_cols.max(line.len().min(MAX_SHAPED_LINE_BYTES) + line.bytes().filter(|&b| b == b'\t').count());
        at = end + 1;
    }

    let code_ch = rune::text::measure("0", &[], CODE_FONT, None).0;
    let min_w = layout.dialog_w.max(layout.gutter_w + CODE_PL + code_ch * max_cols as f32 + CODE_PR);
    let list = col().key("rows").dir(Direction::Ltr).min_w(min_w).py(PAD_Y).selection_group(true);

    if offsets.len() <= VIRTUAL_LINES {
        let mut list = list;
        let paint_ref = paint.as_ref().map(|(side, limit)| (side, &theme, *limit));
        for (n, &(start, end)) in offsets.iter().enumerate() {
            list = list.child(shape_line(p, &raw[start..end], start..end, paint_ref, ink, layout, n));
        }
        return list;
    }

    let (count, raw_rc, offsets, pal) = (offsets.len(), Rc::<str>::from(raw), Rc::new(offsets), *p);
    let version = (raw.len(), count, pal.theme, pal.generation, pal.dark, ink.is_some());
    list.growth(GrowthSpec::default())
        .virtual_rows(count, LINE_H, move |_: &S, n| Cow::Owned(format!("l-{n}")), move |_: &S, n| {
            let (start, end) = offsets[n];
            let paint_ref = paint.as_ref().map(|(side, limit)| (side, &theme, *limit));
            shape_line(&pal, &raw_rc[start..end], start..end, paint_ref, ink, layout, n)
        })
        .virtual_rows_version(version)
}

fn build_oversized<S: TimelineHost>(p: &Pal, session: &str, call_id: &str, preview: &str, bytes: usize, layout: LineLayout) -> El {
    let (session, call_id) = (session.to_owned(), call_id.to_owned());
    let save = opencode_i18n::t!("rune.scale.save");
    let notice = opencode_i18n::t!("rune.scale.tooLarge", size = format!("{} B", opencode_i18n::integer(bytes as i64)));
    let banner = row()
        .key("oversized-banner").gap(8.0).pl(layout.gutter_w + CODE_PL).pr(CODE_PR).pb(4.0).center_y()
        .child(text(notice).font(UI).color(p.muted))
        .child(
            row()
                .key("save-raw").role("button").focusable(true).focus_default(p).label_static(save)
                .px(8.0).min_h(24.0).center().radius(5.0).fill(p.layer2).hover(p.hover)
                .on_press_tx(move |s: &mut S, tx| s.save_tool_output(&session, &call_id, tx))
                .child(text(save).font(UI_MED).color(p.text)),
        );
    let mut rows = col().key("rows").dir(Direction::Ltr).min_w(layout.dialog_w).py(PAD_Y).child(banner);
    for (n, line) in preview.split('\n').enumerate() {
        rows = rows.child(shape_line(p, line, 0..line.len(), None, None, layout, n));
    }
    rows
}

/// Pretty-prints compact JSON results from Code Mode `execute` output while preserving any
/// trailing `Warnings:` / `Logs:` section (`packages/util/src/execute-output.ts`), returning
/// the byte length of the JSON prefix when valid JSON was formatted.
fn format_execute_output(output: &str) -> (String, Option<usize>) {
    let split_at = output.find("\n\nWarnings:\n").into_iter().chain(output.find("\n\nLogs:\n")).min();
    let (result, rest) = match split_at {
        Some(at) => (&output[..at], Some(output[at..].trim())),
        None => (output, None),
    };
    let pretty = (result.starts_with('{') || result.starts_with('['))
        .then(|| serde_json::from_str::<serde_json::Value>(result).ok())
        .flatten()
        .and_then(|v| serde_json::to_string_pretty(&v).ok());
    let json_len = pretty.as_ref().map(String::len);
    let head = pretty.as_deref().unwrap_or(result);
    let text = match rest {
        Some(r) => format!("{head}\n\n{r}"),
        None => head.to_owned(),
    };
    (text, json_len)
}

/// Whether parent `execute` call `id` has finished streaming non-empty code (`canViewExecuteCode`,
/// `packages/session-ui/src/timeline-next/tools/script.tsx:52-56`, `opencode#67515`).
pub(super) fn can_view_code(t: &opencode_kit::model::Transcript, id: &str) -> bool {
    t.messages.iter().any(|m| {
        let a = match m {
            Message::Assistant(a) => a,
            Message::Note { step, .. } => step,
            _ => return false,
        };
        a.parts.iter().any(|part| match part {
            Part::Tool { id: i, name, status, input, .. } if i == id && name == "execute" => {
                *status != ToolStatus::Pending && !input["code"].as_str().unwrap_or("").trim_end().is_empty()
            }
            _ => false,
        })
    })
}

/// Call `id` of the transcript, as the dialog shows it.
fn find(t: &opencode_kit::model::Transcript, id: &str) -> Option<Details> {
    let norm = |s: &str| s.replace("\r\n", "\n").replace('\r', "\n");
    t.messages.iter().find_map(|m| {
        let a = match m {
            Message::Assistant(a) => a,
            Message::Note { step, .. } => step,
            _ => return None,
        };
        a.parts.iter().find_map(|part| match part {
            Part::Tool { id: i, name, status, input, metadata, .. } if i == id => {
                let c = Call { id, name, status, input, metadata };
                let error = super::execute::error(&c).map(|e| norm(&e));
                let output = if *status != ToolStatus::Completed || error.is_some() {
                    String::new()
                } else {
                    let t = norm(&super::plain::clean(super::output(&c))).trim_end().to_owned();
                    if t.is_empty() || t == "undefined" { String::new() } else { t }
                };
                let code = norm(input["code"].as_str().unwrap_or("")).trim_end().to_owned();
                Some(Details { id: id.to_owned(), code, output, error, status: status.clone() })
            }
            _ => None,
        })
    })
}