//! The MCP elicitation dock: Desktop's `session-elicitation-dock.tsx` in the composer's place.
//! An MCP server can ask a person to do something outside the conversation, most often to
//! connect its account: a `url` elicitation carries no answers, only a link to visit, so the
//! card names the server's ask and opens the link, then Submit (the server retries its tool
//! call) or Dismiss. Without this the form sat open with nothing to click, while the status
//! line said the session waited on an answer.
//!
//! The question dock keeps every form with answers (the question tool's and an elicitation's
//! fields are answered the same way); this one takes the forms whose only fields are `external`
//! links, which `parse_form` keeps out of `fields`.

use opencode_kit::model::Pending;
use rune::{El, TextStyle, Tx, col, row, spacer, text};

use super::{DockHost, Variant, button, face_transition, morph};
use crate::palette::{Elevate as _, Pal};

/// `question-header-title`: 13 px at 530 on the compact line height.
const TITLE: TextStyle = TextStyle::new(13.0, 530.0).lh(16.0).tracking(-0.04);
/// The server's message under the title (`permission-message`).
const HINT: TextStyle = TextStyle::new(13.0, 440.0).lh(20.0).tracking(-0.04);
/// A link's own title, `elicitation-title` in `session-elicitation-dock.css`.
const LINK_TITLE: TextStyle = TextStyle::new(13.0, 530.0).lh(16.0).tracking(-0.04);
/// A link's description, 12 px muted (`elicitation-description`).
const LINK_DESC: TextStyle = TextStyle::new(12.0, 440.0).lh(16.0);
/// The URL itself: `elicitation-url` is 12 px mono, wrapping anywhere and selectable.
const URL: TextStyle = TextStyle::new(12.0, 440.0).lh(16.0).mono();

/// The card's key, which takes focus when the elicitation arrives.
pub const FOCUS: &str = "elicitation-card";

/// The elicitation the open page waits on: a form with only external links, addressed by the
/// rendition's directory when it belongs to the Location rather than a session
/// (`session-elicitation-dock.tsx`, `metadata.kind === "mcp-elicitation"`).
pub fn asked<S: DockHost>(s: &S) -> Option<Pending> {
    let id = s.active_session_id()?;
    // A subagent's page has no composer for the dock to stand in.
    if s.dock_parent(id).is_some() {
        return None;
    }
    s.dock_pending(id)
        .into_iter()
        .find(|p| matches!(p, Pending::Form { fields, links, secret: None, .. } if fields.is_empty() && !links.is_empty()))
}

pub fn id<S: DockHost>(s: &S) -> Option<String> {
    asked(s).map(|p| p.id().to_owned())
}

fn submit<S: DockHost>(s: &mut S, id: &str, tx: &mut Tx) {
    s.dock_submit_form(id);
    closed_if_gone(s, id, tx);
}

fn dismiss<S: DockHost>(s: &mut S, id: &str, tx: &mut Tx) {
    s.dock_dismiss_form(id);
    closed_if_gone(s, id, tx);
}

fn closed_if_gone<S: DockHost>(s: &mut S, id: &str, tx: &mut Tx) {
    if !s.dock_waiting(id) {
        morph(s, tx);
    }
}

/// A key while the elicitation shows: Esc dismisses it and Cmd/Ctrl+Enter submits it
/// (`session-elicitation-dock.tsx`'s `onKeyDown`). Official scopes that to the dock's node; here
/// keys run window-wide, so only while focus sits in the card (or nowhere, as right after it opens).
pub fn key<S: DockHost>(s: &mut S, ev: &rune::KeyEvent, tx: &mut Tx) -> bool {
    // A secret's dock stands in front of the card (`dock::shown`), so the keys are its own.
    if super::secret::id(s).is_some() {
        return false;
    }
    let Some(id) = id(s) else { return false };
    if tx.focused().is_some() && !tx.focus_within(FOCUS) {
        return false;
    }
    let m = ev.mods;
    let escape = ev.key == rune::Key::Escape && !(m.cmd || m.ctrl || m.alt);
    let enter = ev.key == rune::Key::Enter && (m.cmd || m.ctrl) && !m.alt;
    if !escape && !enter {
        return false;
    }
    if !s.dock_busy(&id) {
        if escape { dismiss(s, &id, tx) } else { submit(s, &id, tx) }
    }
    true
}

/// The elicitation's face of the composer surface: the server's ask, its links, then Dismiss and
/// Submit.
pub fn face<S: DockHost>(s: &S, p: &Pal) -> Option<Vec<El>> {
    let Some(Pending::Form { id, title, message, links, .. }) = asked(s) else { return None };
    let live = !s.dock_busy(&id);
    let fade = || face_transition(s.knobs());
    let said = [title.as_str(), message.as_str()]
        .into_iter()
        .chain(links.iter().map(|link| link.url.as_str()))
        .filter(|w| !w.trim().is_empty())
        .collect::<Vec<_>>()
        .join(". ");

    let head = text(title.clone()).key("elicitation-title").font(TITLE).color(p.text).wrap_anywhere();
    let message = (!message.is_empty()).then(|| text(message.clone()).key("elicitation-message").font(HINT).color(p.muted).wrap());
    let links = links.iter().enumerate().map(|(i, link)| {
        let url = link.url.clone();
        let open = button(p, &format!("elicitation-open-{i}"), opencode_i18n::t!("common.open"), Variant::Neutral, None, live);
        let open = if live { open.on_press(move |s: &mut S, tx: &mut Tx| s.dock_open_external(&url, tx)) } else { open };
        col()
            .key(format!("elicitation-link-{i}"))
            .w_full()
            .gap(6.0)
            .min_w(0.0)
            .children((!link.title.is_empty()).then(|| {
                text(link.title.clone()).key("title").font(LINK_TITLE).color(p.text).wrap_anywhere()
            }))
            .children((!link.description.is_empty()).then(|| {
                text(link.description.clone()).key("description").font(LINK_DESC).color(p.muted).wrap()
            }))
            .child(
                row()
                    .key("external")
                    .w_full()
                    .gap(8.0)
                    .center_y()
                    .child(
                        text(link.url.clone())
                            .key("url")
                            .font(URL)
                            .color(p.text)
                            .wrap_anywhere()
                            .selectable(true)
                            .shrink()
                            .min_w(0.0),
                    )
                    .child(spacer().min_w(0.0))
                    .child(open),
            )
    });

    let answer = |key: &str, label: &str, variant: Variant| {
        let id = id.clone();
        let b = button(p, key, label, variant, None, live);
        if live { b.on_press(move |s: &mut S, tx: &mut Tx| submit(s, &id, tx)) } else { b }
    };
    let footer = row()
        .key("elicitation-footer")
        .w_full()
        .padding(8.0)
        .center_y()
        .child({
            let id = id.clone();
            let b = button(p, "elicitation-dismiss", opencode_i18n::t!("ui.common.dismiss"), Variant::GhostMuted, None, live)
                .help(opencode_i18n::t!("ui.common.dismiss"))
                .help_keys([opencode_i18n::t!("common.key.esc")])
                .help_above();
            if live { b.on_press(move |s: &mut S, tx: &mut Tx| dismiss(s, &id, tx)) } else { b }
        })
        .child(spacer())
        .child(answer("elicitation-submit", opencode_i18n::t!("ui.common.submit"), Variant::Submit));

    let card = col()
        .key(FOCUS)
        .role("region")
        .labelled_by("elicitation-title")
        .description(said)
        .focusable(true)
        .tab_index(-1)
        .w_full()
        .radius(crate::composer::RADIUS)
        .fill(crate::composer::composer_fill(p))
        .box_shadow(Pal::ring_out(p.bg_base))
        .elevate(p.raised)
        .transition(fade())
        .child(
            col()
                .key("elicitation")
                .w_full()
                .px(16.0)
                .pt(14.0)
                .gap(12.0)
                .child(head)
                .children(message)
                .child(col().key("elicitation-links").w_full().gap(12.0).children(links)),
        )
        .child(footer);
    Some(vec![card])
}
