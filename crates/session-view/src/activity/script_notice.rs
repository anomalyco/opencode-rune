//! Expandable finished background Code Mode script notice rows (`NoticeKind::Job` with
//! `script: Some(outcome)`), both tiled (`Timeline icon tiles` ON) and classic (OFF / grouped).
//!
//! When either the originating `execute` call's code/output or the synthetic completion notice's
//! `<background-result>` body is available, the row becomes an interactive disclosure with a quiet
//! `▸`/`▾` chevron and instant row hover highlight. Opening folds in [`crate::tools::script_console`]
//! (reusing `ConsoleOutput`'s card, scroll viewport, and copy buttons with JS/JSON syntax highlight
//! and JSON pretty-printing from `tools::details`) inside a collapsible nested rail.

use std::borrow::Cow;

use opencode_kit::model::{Message, Notice, NoticeKind, Outcome, Part, ToolPayload, ToolStatus, Transcript};
use rune::{El, Transition, col, el, row, text};

use super::event_row::{self, Mark};
use super::tiles::{self, TileKind, TileOpts};
use crate::TimelineHost;
use crate::focus::FocusExt;
use crate::palette::Pal;
use crate::style::{INSTANT, NESTED_GAP, UI, UI_MED, align_baseline, arrow, hover_none, nested_collapsible, readable};

struct ScriptSummary {
    first_line: Option<String>,
    has_code: bool,
    has_call_result: bool,
}

fn outcome_label(outcome: Outcome) -> String {
    match outcome {
        Outcome::Error => opencode_i18n::t!("ui.sessionTimeline.notice.failed", actor = "Script"),
        Outcome::Cancelled => opencode_i18n::t!("ui.sessionTimeline.notice.cancelled", actor = "Script"),
        Outcome::Completed => opencode_i18n::t!("ui.sessionTimeline.notice.finished", actor = "Script"),
    }
}

/// Matches the server's backgrounded `execute` call placeholder (`packages/core/src/codemode/job.ts:30`).
fn is_backgrounded_placeholder(job_id: &str, trimmed: &str) -> bool {
    !job_id.is_empty()
        && trimmed
            .strip_prefix("Script ")
            .and_then(|r| r.strip_prefix(job_id))
            .is_some_and(|r| r.starts_with(" is still running;"))
}

fn clean_text(raw: &str, job_id: &str) -> Option<String> {
    let cleaned = crate::tools::plain::clean(raw);
    let norm = if cleaned.contains('\r') {
        Cow::Owned(cleaned.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        cleaned
    };
    let trimmed = norm.trim_matches('\n').trim_end();
    let check = trimmed.trim();
    if check.is_empty() || check == "undefined" || is_backgrounded_placeholder(job_id, check) {
        return None;
    }
    Some(trimmed.to_owned())
}

fn has_clean_text(raw: Option<&str>, job_id: &str) -> bool {
    let Some(raw) = raw else { return false };
    let check = raw.trim();
    if check.is_empty() || check == "undefined" || is_backgrounded_placeholder(job_id, check) {
        return false;
    }
    clean_text(raw, job_id).is_some()
}

fn with_script_call<R>(
    t: &Transcript,
    job_id: &str,
    f: impl FnOnce(&str, &ToolStatus, &ToolPayload) -> R,
) -> Option<R> {
    if job_id.is_empty() {
        return None;
    }
    t.messages
        .iter()
        .rev()
        .filter_map(|m| match m {
            Message::Assistant(a) => Some(&a.parts),
            Message::Note { step, .. } => Some(&step.parts),
            _ => None,
        })
        .flat_map(|parts| parts.iter().rev())
        .find_map(|p| match p {
            Part::Tool { id, name, status, payload, .. }
                if name == "execute" && payload.summary().job_id_str() == Some(job_id) =>
            {
                Some((id.as_str(), status, payload))
            }
            _ => None,
        })
        .map(|(id, status, payload)| f(id, status, payload))
}

/// First non-blank line and availability flags for the `execute` call that started script job
/// `id`, without parsing `input` JSON while the notice stays collapsed.
fn script_summary<S: TimelineHost>(s: &S, session: &str, id: &str) -> ScriptSummary {
    s.with_transcript(session, |t| {
        with_script_call(t, id, |cid, status, payload| {
            let sum = payload.summary();
            let first_line = sum.input.code_first_line().map(crate::tools::plain::one_line);
            let call = crate::tools::Call::from_payload(cid, "execute", status, payload);
            let has_err = call.summary().error().is_some_and(|e| !e.is_empty()) && *status == ToolStatus::Error;
            let has_call_result = has_err || has_clean_text(Some(crate::tools::output(&call)), id);
            ScriptSummary { first_line, has_code: sum.input.has_code, has_call_result }
        })
    })
    .flatten()
    .unwrap_or(ScriptSummary { first_line: None, has_code: false, has_call_result: false })
}

fn script_code<S: TimelineHost>(s: &S, session: &str, id: &str) -> Option<String> {
    s.with_transcript(session, |t| {
        with_script_call(t, id, |_, _, payload| {
            let inp = payload.input();
            let raw = inp["code"].as_str()?;
            let norm = raw.replace("\r\n", "\n").replace('\r', "\n");
            let trimmed = norm.trim_matches('\n').trim_end();
            (!trimmed.trim().is_empty()).then(|| trimmed.to_owned())
        })
        .flatten()
    })
    .flatten()
}

fn script_result<S: TimelineHost>(
    s: &S,
    session: &str,
    job_id: &str,
    outcome: Outcome,
    notice_body: Option<&str>,
) -> Option<(String, bool)> {
    let is_err = outcome == Outcome::Error;
    if let Some(body) = notice_body.and_then(|b| clean_text(b, job_id)) {
        return Some((body, is_err));
    }
    s.with_transcript(session, |t| {
        with_script_call(t, job_id, |cid, status, payload| {
            let call = crate::tools::Call::from_payload(cid, "execute", status, payload);
            if *status == ToolStatus::Error
                && let Some(err) = call.summary().error().and_then(|e| clean_text(e, job_id))
            {
                return Some((err, true));
            }
            let out = crate::tools::script_output_text(&call);
            clean_text(&out, job_id).map(|t| (t, is_err))
        })
        .flatten()
    })
    .flatten()
}

fn notice_body_lookup<S: TimelineHost>(s: &S, session: &str, notice_id: &str) -> Option<String> {
    let from_msg = s
        .with_transcript(session, |t| {
            t.messages.iter().rev().find_map(|m| match m {
                Message::Notice(Notice { id, kind: NoticeKind::Job { body: Some(b), .. } })
                    if id == notice_id =>
                {
                    Some(b.to_string())
                }
                _ => None,
            })
        })
        .flatten();
    if from_msg.is_some() {
        return from_msg;
    }
    s.inbox_for(session).and_then(|inbox| {
        inbox.waiting_notices().find_map(|n| match &n.kind {
            NoticeKind::Job { body: Some(b), .. } if n.id == notice_id => Some(b.to_string()),
            _ => None,
        })
    })
}

fn disclosure_arrow(p: &Pal, open: bool, h: f32) -> El {
    let a = el()
        .key("arrow")
        .w(16.0)
        .h(h)
        .center()
        .transition(Transition::none())
        .child(arrow(p, open));
    if open || hover_none() { a } else { a.group_opacity(0.0, 1.0) }
}

#[allow(clippy::too_many_arguments)]
fn disclosure_body<S: TimelineHost>(
    s: &S,
    p: &Pal,
    session: &str,
    notice_id: &str,
    job_id: &str,
    outcome: Outcome,
    notice_body: Option<&str>,
    key: String,
    hold: String,
    shutting: bool,
) -> El {
    let code = script_code(s, session, job_id);
    let result = script_result(s, session, job_id, outcome, notice_body);
    let (sess_c, job_c) = (session.to_owned(), job_id.to_owned());
    let copy_code = move |s: &mut S| script_code(s, &sess_c, &job_c);
    let (sess_r, nid_r, job_r) = (session.to_owned(), notice_id.to_owned(), job_id.to_owned());
    let copy_result = move |s: &mut S| {
        let nb = notice_body_lookup(s, &sess_r, &nid_r);
        script_result(s, &sess_r, &job_r, outcome, nb.as_deref()).map(|(t, _)| t)
    };
    let card = crate::tools::script_console(
        s,
        p,
        session,
        notice_id,
        code.as_deref(),
        result.as_ref().map(|(t, err)| (t.as_str(), *err)),
        copy_code,
        copy_result,
    );
    let collapse = crate::disclosure::collapse::<S>(key, false, hold);
    let body = crate::disclosure::reveal(s.knobs(), nested_collapsible(p, NESTED_GAP, card, collapse));
    crate::disclosure::body_slot(body, shutting)
}

/// Tiled finished background Code Mode script notice (`Timeline icon tiles` ON).
#[allow(clippy::too_many_arguments)]
pub(crate) fn tile<S: TimelineHost>(
    s: &S,
    p: &Pal,
    opts: TileOpts,
    session: &str,
    n: &Notice,
    id: &str,
    outcome: Outcome,
    notice_body: Option<&str>,
) -> El {
    let pres = tiles::present_script(p, outcome, opts.status);
    let full_label = outcome_label(outcome);
    let sum = script_summary(s, session, id);
    let expandable = sum.has_code || has_clean_text(notice_body, id) || sum.has_call_result;
    let key = format!("ev-{}", n.id);
    let open = expandable && s.expanded().contains(&key);
    let shutting = expandable && crate::disclosure::is_shutting(s, &key);
    let words = sum.first_line.as_ref().map_or_else(|| full_label.clone(), |c| format!("{full_label} {c}"));
    let title_el = if let Some(c) = sum.first_line {
        let code_font = tiles::CODE_LINE;
        let line = text(c).key("command").dir(rune::Direction::Ltr).font(code_font).color(p.text).truncate_fade();
        let line = if expandable { line.shrink().min_w(0.0) } else { readable(p, line).shrink().min_w(0.0) };
        align_baseline(line, UI, code_font)
    } else {
        let fallback = if pres.inline_verb.is_some() || pres.right_word.is_some() {
            opencode_i18n::t!("ui.timeline.script.title").to_owned()
        } else {
            full_label
        };
        text(fallback).key("label").font(UI).color(p.muted).truncate_fade().shrink().min_w(0.0)
    };
    let mut left = row()
        .key("left")
        .gap(6.0)
        .center_y()
        .shrink()
        .min_w(0.0)
        .children(pres.inline_verb.map(|v| text(v).key("verb").font(UI).color(p.muted)))
        .child(title_el);
    if expandable {
        left = left.child(disclosure_arrow(p, open, 24.0));
    }
    let slot_el = tiles::slot(p, opts, TileKind::Script, pres.tile_state);
    let right = tiles::right_meta(p, pres.right_word, None, None);
    if !expandable {
        return tiles::row_line("notice-tile", slot_el, left, right).role("status").label(words);
    }
    let hold = format!("n-{}/trigger", n.id);
    let trigger = tiles::hoverable_row_line(p, "trigger", slot_el, left, right)
        .role("button")
        .label(words)
        .expanded(open)
        .on_press_tx(crate::disclosure::set::<S>(key.clone(), false, hold.clone()));
    let c = col().w_full().child(trigger);
    if !open && !shutting {
        return c;
    }
    c.child(disclosure_body(s, p, session, &n.id, id, outcome, notice_body, key, hold, shutting))
}

/// Classic bare-mark finished background Code Mode script notice (`Timeline icon tiles` OFF, or
/// nested inside an expanded `ContextGroup`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn classic<S: TimelineHost>(
    s: &S,
    p: &Pal,
    session: &str,
    n: &Notice,
    id: &str,
    outcome: Outcome,
    notice_body: Option<&str>,
    grouped: bool,
) -> El {
    let (label, m, ink) = match outcome {
        Outcome::Error => (outcome_label(outcome), Mark::Failed, p.danger),
        Outcome::Cancelled => (outcome_label(outcome), Mark::Stopped, p.cancelled),
        Outcome::Completed => (outcome_label(outcome), Mark::Completed, p.v2.text_code_accent),
    };
    let sum = script_summary(s, session, id);
    let expandable = sum.has_code || has_clean_text(notice_body, id) || sum.has_call_result;
    let key = format!("ev-{}", n.id);
    let open = expandable && s.expanded().contains(&key);
    let shutting = expandable && crate::disclosure::is_shutting(s, &key);
    let words = sum.first_line.as_ref().map_or_else(|| label.clone(), |c| format!("{label} {c}"));
    // The label keeps its width; a long command gives way, cut by its fade.
    let mut kids = vec![text(label).key("label").font(UI_MED).color(ink)];
    if let Some(c) = sum.first_line {
        let code_font = tiles::CODE_LINE;
        let c = text(c).key("command").dir(rune::Direction::Ltr).font(code_font).color(p.text).truncate_fade();
        let c = if expandable { c.shrink().min_w(0.0) } else { readable(p, c).shrink().min_w(0.0) };
        kids.push(align_baseline(c, UI_MED, code_font));
    }
    if !expandable {
        return row()
            .key("notice")
            .w_full()
            .gap(8.0)
            .center_y()
            .min_h(16.0)
            .transition(Transition::none())
            .role("status")
            .label(words.clone())
            .child(event_row::mark(p, m, &words))
            .children(kids);
    }
    kids.push(disclosure_arrow(p, open, 16.0));
    let hold = if grouped {
        format!("notice-{}/trigger", n.id)
    } else {
        format!("n-{}/trigger", n.id)
    };
    // Symmetric `-4 pt` vertical overhang gives a `24 pt` hover pill while preserving the `16 pt`
    // classic notice layout height measured by `rhythm.rs`.
    let trigger = row()
        .key("trigger")
        .gap(8.0)
        .center_y()
        .min_h(16.0)
        .self_start()
        .shrink()
        .min_w(0.0)
        .ml(-6.0)
        .px(6.0)
        .my(-4.0)
        .py(4.0)
        .radius(4.0)
        .hover(p.hover)
        .hover_group_focus()
        .hover_motion(INSTANT, INSTANT)
        .focus_default(p)
        .transition(Transition::none())
        .role("button")
        .label(words.clone())
        .expanded(open)
        .on_press_tx(crate::disclosure::set::<S>(key.clone(), false, hold.clone()))
        .child(event_row::mark(p, m, &words))
        .children(kids);
    let c = col().w_full().child(trigger);
    if !open && !shutting {
        return c;
    }
    c.child(disclosure_body(s, p, session, &n.id, id, outcome, notice_body, key, hold, shutting))
}