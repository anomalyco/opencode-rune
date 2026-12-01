//! Provenance rendering for user messages with `Origin` metadata:
//! - `Origin::Voice`: keeps the user's right-aligned bubble, adding a quiet muted footer label
//!   and an optional expandable raw transcript beneath it.
//! - `Origin::Session`, `Origin::Automation`, `Origin::External`: renders as a quiet
//!   left-aligned incoming card (`layer1`, 0.5 pt border hairline, 10 pt radius) with a muted
//!   12 pt provenance header so automated or forwarded prompts never impersonate the user.

use opencode_kit::model::Origin;
use rune::{Direction, El, TextStyle, Tx, col, el, icon, row, text};
use rune_theme_opencode::icons as ic;

use crate::TimelineHost;
use crate::focus::FocusExt as _;
use crate::palette::Pal;
use crate::style::{BUBBLE_MAX, INSTANT, readable};

use super::parts::{PROMPT_META, Place, corner_menu, meta_line, meta_room, prompt_body};

/// Disclosure key prefix for expanded Voice transcripts in `TimelineHost::expanded`.
pub const TRANSCRIPT_PREFIX: &str = "origin-transcript:";

/// Raw transcript text style: quiet 12/18 muted copy inside the expanded disclosure box.
const TRANSCRIPT_TEXT: TextStyle = TextStyle::new(12.0, 440.0).lh(18.0);

/// Borrowed view of an incoming (non-Voice) `Origin` for `incoming_card` and `provenance_header`.
#[derive(Clone, Copy)]
pub enum IncomingOrigin<'a> {
    Session { session_id: &'a str },
    Automation { automation_id: &'a str, name: Option<&'a str>, run: Option<u64> },
    External { label: &'a str, url: Option<&'a str> },
}

impl<'a> IncomingOrigin<'a> {
    pub fn from_origin(origin: &'a Origin) -> Option<Self> {
        match origin {
            Origin::Session { session_id } => Some(Self::Session { session_id }),
            Origin::Automation { automation_id, name, run } => Some(Self::Automation {
                automation_id,
                name: name.as_deref(),
                run: *run,
            }),
            Origin::External { label, url } => Some(Self::External { label, url: url.as_deref() }),
            Origin::Voice { .. } => None,
        }
    }
}

/// Disclosure key for message `id`'s Voice transcript.
pub fn transcript_key(id: &str) -> String {
    format!("{TRANSCRIPT_PREFIX}{id}")
}

/// Shortens an opaque id (`ses_…`, `aut_…`) when no human title is loaded yet, preserving
/// the 4-char prefix and 6-char unique tail (`${first_4}…${last_6}`).
pub fn short_id(id: &str) -> String {
    let n = id.chars().count();
    if n > 14 {
        let head: String = id.chars().take(4).collect();
        let tail: String = id.chars().skip(n - 6).collect();
        format!("{head}…{tail}")
    } else {
        id.to_owned()
    }
}

/// Live host-resolved display label for `origin`, also hashed into the user row's memo key so
/// async session title / automation name updates invalidate the cached row.
pub fn resolved_label<S: TimelineHost>(s: &S, origin: &Origin) -> Option<String> {
    IncomingOrigin::from_origin(origin).and_then(|o| resolved_incoming_label(s, o))
}

/// A session's real name: trimmed, and `None` when it's missing or a timestamped fallback
/// (`New session - <ISO>`, `Child session - <ISO>`), as `isFallbackTitle` reads it. The
/// session ref already leaves out archived and active sessions, so nothing else is consulted.
fn real_title(title: &str) -> Option<String> {
    let title = title.trim();
    (!title.is_empty() && !is_fallback_title(title)).then(|| title.to_owned())
}

/// `New session - 2026-07-11T09:20:00.000Z`, as `packages/util/src/session-title-fallback.ts:3`
/// reads a title the server hasn't named yet.
fn is_fallback_title(title: &str) -> bool {
    let Some(stamp) = title.strip_prefix("New session - ").or_else(|| title.strip_prefix("Child session - ")) else {
        return false;
    };
    let b = stamp.as_bytes();
    b.len() == 24 && b.iter().enumerate().all(|(i, c)| match i {
        4 | 7 => *c == b'-',
        10 => *c == b'T',
        13 | 16 => *c == b':',
        19 => *c == b'.',
        23 => *c == b'Z',
        _ => c.is_ascii_digit(),
    })
}

fn resolved_incoming_label<S: TimelineHost>(s: &S, origin: IncomingOrigin<'_>) -> Option<String> {
    match origin {
        IncomingOrigin::Session { session_id } => s.session_ref(session_id).and_then(|r| real_title(&r.title)),
        IncomingOrigin::Automation { automation_id, name, .. } => s
            .automation_name(automation_id)
            .filter(|t| !t.trim().is_empty())
            .or_else(|| name.map(str::to_owned)),
        IncomingOrigin::External { .. } => None,
    }
}

/// Quiet muted footer under a `Origin::Voice` bubble: `Voice` (or `Voice · <label>`) plus an
/// optional subtle `Transcript` toggle that expands/collapses the raw transcript.
pub fn voice_footer<S: TimelineHost>(
    s: &S,
    p: &Pal,
    id: &str,
    label: Option<&str>,
    transcript: Option<&str>,
    spaced: bool,
) -> El {
    let tag = match label {
        Some(lbl) => opencode_i18n::t!("rune.origin.voiceLabel", label = lbl),
        None => opencode_i18n::t!("rune.origin.voice").to_owned(),
    };
    let raw = transcript.map(str::trim).filter(|t| !t.is_empty());
    let key = transcript_key(id);
    let open = raw.is_some() && s.expanded().contains(&key);

    let mut line = row()
        .key("voice-meta")
        .h(20.0)
        .mt(if spaced { 8.0 } else { 0.0 })
        .gap(6.0)
        .center_y()
        .child(text(tag).key("voice-label").font(PROMPT_META).color(p.faint));

    if raw.is_some() {
        let toggle_key = key.clone();
        let row_key = format!("u-{id}");
        let toggle_label = opencode_i18n::t!("rune.origin.transcript");
        let chevron = icon(&ic::CHEVRON_DOWN, 12.0)
            .color(p.icon_faint)
            .group_color(p.icon_muted)
            .rotate(if open { std::f32::consts::PI } else { 0.0 })
            .rotate_motion(INSTANT);
        let toggle = row()
            .key("voice-transcript-toggle")
            .role("button")
            .label(toggle_label)
            .expanded(open)
            .focusable(true)
            .h(20.0)
            .gap(2.0)
            .center_y()
            .px(4.0)
            .mx(-4.0)
            .radius(4.0)
            .focus_inset(p)
            .hover_group_focus()
            .hover(p.hover)
            .press(p.pressed)
            .hover_motion(INSTANT, INSTANT)
            .instant_changes()
            .on_press_tx(move |s: &mut S, tx: &mut Tx| {
                let opening = crate::disclosure::toggle_expanded(s, &toggle_key);
                tx.keep_on_screen(if opening {
                    row_key.clone()
                } else {
                    format!("{row_key}/voice-footer/voice-meta/voice-transcript-toggle")
                });
            })
            .child(text(toggle_label).font(PROMPT_META).color(p.faint).group_color(p.muted))
            .child(chevron);
        line = line
            .child(text("·").key("voice-sep").font(PROMPT_META).color(p.faint).a11y_hidden())
            .child(toggle);
    }

    let mut wrap = col().key("voice-footer").w_full().items_end().child(line);
    if open && let Some(raw) = raw {
        let body = readable(
            p,
            text(raw.to_owned())
                .key(format!("transcript-{id}"))
                .font(TRANSCRIPT_TEXT)
                .color(p.muted)
                .wrap_anywhere(),
        )
        .dir_by_paragraph();
        let box_el = col()
            .key("voice-transcript")
            .max_w(BUBBLE_MAX)
            .shrink()
            .mt(6.0)
            .mb(10.0)
            .px(12.0)
            .py(8.0)
            .corners([8.0; 4])
            .fill(p.layer1)
            .box_shadow(Pal::ring_in(p.border))
            .child(body);
        wrap = wrap.child(box_el);
    }
    row().w_full().justify_end().child(row().w_frac(0.82).justify_end().child(wrap))
}

/// Subtle left-aligned incoming/triggered card for `Origin::Session`, `Origin::Automation`,
/// and `Origin::External` messages (both delivered and pending steers).
#[allow(clippy::too_many_arguments)]
pub fn incoming_card<S: TimelineHost>(
    s: &S,
    p: &Pal,
    session: &str,
    id: &str,
    body: &str,
    origin: IncomingOrigin<'_>,
    place: Place,
    glow: f32,
    steer: Option<&str>,
    quotes: Option<El>,
    meta: &[(String, bool)],
) -> El {
    let pending = steer.is_some();
    let menu = s.user_menu(p, session, id, body, pending);
    let open = s.user_menu_open_on(id);
    let fill = p.layer1;
    let mut card = col()
        .key("bubble")
        .max_w(BUBBLE_MAX)
        .shrink()
        .px(12.0)
        .py(8.0)
        .corners([10.0; 4])
        .fill(fill)
        .box_shadow(Pal::ring_in(p.border))
        .hover_group_focus()
        .hover_motion(INSTANT, INSTANT);

    if glow > 0.0 {
        card = card.child(
            el().key("glow")
                .absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .corners([10.0; 4])
                .fill(p.lift.alpha(0.1))
                .opacity(glow)
                .opacity_motion(INSTANT),
        );
    }

    let (_shown, body_els) = prompt_body(s, p, id, body, pending, place.fold, quotes);
    let header = provenance_header(s, p, origin, !body_els.is_empty());
    card = card.child(header).children(body_els);

    if let Some(button) = menu {
        let rtl = opencode_i18n::direction() == opencode_i18n::Direction::Rtl;
        card = card.child(corner_menu(fill, rtl, button, open));
    }

    let mut face = crate::images::menu::on_message::<S>(card, session, id);
    let status = s.user_status(p, id);
    let smooth = s.smooth_timeline();
    if status.is_none() && !place.below && (smooth || !meta.is_empty() || pending) {
        face = face.child(meta_line(p, meta, pending, open, smooth, true));
    }

    let c = col()
        .w_full()
        .pt(place.top)
        .child(row().w_full().justify_start().child(row().w_frac(0.82).justify_start().child(face)));
    match status {
        Some(status) => c.child(row().key("actions").w_full().h(20.0).mt(8.0).justify_start().child(status)),
        None => c.child(meta_room(p, id, steer, place.below, smooth, true)),
    }
}

/// Clean 12 pt muted provenance header at the top of an incoming card.
fn provenance_header<S: TimelineHost>(s: &S, p: &Pal, origin: IncomingOrigin<'_>, has_body: bool) -> El {
    let content = match origin {
        IncomingOrigin::Session { session_id } => {
            let resolved = resolved_incoming_label(s, origin);
            let full_name = resolved.clone().unwrap_or_else(|| session_id.to_owned());
            let name = resolved.unwrap_or_else(|| short_id(session_id));
            let label = opencode_i18n::t!("rune.origin.fromSession", session = name);
            let tip = opencode_i18n::t!("rune.origin.fromSession", session = full_name);
            if s.can_open_session() {
                let sid = session_id.to_owned();
                header_link::<S>(p, label, Some(tip), move |s, tx| s.open_session(&sid, tx))
            } else {
                header_plain(p, label, Some(tip))
            }
        }
        IncomingOrigin::Automation { automation_id, run, .. } => {
            let resolved = resolved_incoming_label(s, origin);
            let full_name = resolved.clone().unwrap_or_else(|| automation_id.to_owned());
            let name = resolved.unwrap_or_else(|| short_id(automation_id));
            let fmt = |n: &str| match run {
                Some(r) => opencode_i18n::t!(
                    "rune.origin.automationRun",
                    name = n,
                    run = opencode_i18n::integer(r as i64)
                ),
                None => opencode_i18n::t!("rune.origin.automation", name = n),
            };
            let label = fmt(&name);
            let tip = fmt(&full_name);
            if s.can_open_automation() {
                let aid = automation_id.to_owned();
                header_link::<S>(p, label, Some(tip), move |s, tx| s.open_automation(&aid, tx))
            } else {
                header_plain(p, label, Some(tip))
            }
        }
        IncomingOrigin::External { label, url } => match url {
            Some(href) => {
                let target = href.to_owned();
                header_link::<S>(p, label.to_owned(), Some(href.to_owned()), move |s, tx| {
                    s.open_link(&target, tx);
                })
            }
            None => header_plain(p, label.to_owned(), Some(label.to_owned())),
        },
    };
    let mut header = row()
        .key("origin-header")
        .min_w(0.0)
        .min_h(18.0)
        .pr(24.0)
        .center_y()
        .child(content);
    if has_body {
        header = header.mb(2.0);
    }
    header
}

fn header_plain(p: &Pal, label: String, tooltip: Option<String>) -> El {
    let mut el = text(label)
        .key("origin-label")
        .font(PROMPT_META)
        .color(p.faint)
        .truncate()
        .dir(Direction::Auto);
    if let Some(tip) = tooltip {
        el = el.help(tip);
    }
    el
}

fn header_link<S: TimelineHost>(
    p: &Pal,
    label: String,
    tooltip: Option<String>,
    on_open: impl Fn(&mut S, &mut Tx) + 'static,
) -> El {
    let mut btn = row()
        .key("origin-link")
        .role("button")
        .label(label.clone())
        .focusable(true)
        .min_w(0.0)
        .shrink()
        .h(18.0)
        .gap(3.0)
        .center_y()
        .px(4.0)
        .mx(-4.0)
        .radius(4.0)
        .focus_inset(p)
        .hover_group_focus()
        .hover(p.hover)
        .press(p.pressed)
        .hover_motion(INSTANT, INSTANT)
        .on_press_tx(move |s: &mut S, tx: &mut Tx| {
            if crate::plain_click(tx) {
                on_open(s, tx);
            }
        })
        .child(
            text(label)
                .font(PROMPT_META)
                .color(p.muted)
                .group_color(p.text)
                .truncate()
                .dir(Direction::Auto),
        )
        .child(icon(&ic::OUTLINE_ARROW_UP_RIGHT, 12.0).color(p.icon_faint).group_color(p.icon_muted));
    if let Some(tip) = tooltip {
        btn = btn.help(tip);
    }
    btn
}
