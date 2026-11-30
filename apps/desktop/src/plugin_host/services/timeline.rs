//! The `Timeline` window-half service: ordered session turn summaries, active visible message
//! anchor tracking, and programmatic scroll-to-message navigation with history paging, sticky
//! header clearance, and optional pulse highlight.

use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::time::Duration;

use mlua::{FromLua, Lua, Table, Value};
use opencode_kernel::Slot;
use opencode_kit::model::{Message, Part, Transcript};
use opencode_plugin_spec as spec;
use rune::Tx;
use rune_luau::Data;
use session_view::timeline::RowContent;

use super::{lazy_signals, method, with_app};
use crate::App;
use crate::plugin_host::cx::{self, Dep, Request};
use crate::plugin_host::vm::Vmx;

/// Duration of the subtle row pulse highlight after `Timeline:ScrollToMessage({ highlight = true })`.
const PULSE_SECS: f64 = 1.5;
/// Maximum older history pages fetched automatically while searching for an unloaded message.
const MAX_HISTORY_PAGES: usize = 20;

/// Explicit state machine for programmatic timeline scroll-to-message paging and pulse highlight.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum TimelineNavState {
    #[default]
    Idle,
    Paging {
        session: String,
        message_id: String,
        highlight: bool,
        pages_loaded: usize,
        last_len: usize,
    },
    Pulsing {
        session: String,
        row_key: String,
        until: f64,
    },
}

pub enum TimelineNavEvent {
    BeginPaging {
        session: String,
        message_id: String,
        highlight: bool,
        last_len: usize,
    },
    Pulse {
        session: String,
        row_key: String,
        now: f64,
    },
    Tick {
        now: f64,
    },
    Clear,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TimelineNavEffect {
    WakeAt(f64),
}

pub fn step(state: &mut TimelineNavState, event: TimelineNavEvent) -> Option<TimelineNavEffect> {
    match event {
        TimelineNavEvent::BeginPaging { session, message_id, highlight, last_len } => {
            *state = TimelineNavState::Paging {
                session,
                message_id,
                highlight,
                pages_loaded: 1,
                last_len,
            };
            None
        }
        TimelineNavEvent::Pulse { session, row_key, now } => {
            let until = now + PULSE_SECS;
            *state = TimelineNavState::Pulsing { session, row_key, until };
            Some(TimelineNavEffect::WakeAt(until))
        }
        TimelineNavEvent::Tick { now } => match state {
            TimelineNavState::Pulsing { until, .. } if now + 1e-3 >= *until => {
                *state = TimelineNavState::Idle;
                None
            }
            _ => None,
        },
        TimelineNavEvent::Clear => {
            *state = TimelineNavState::Idle;
            None
        }
    }
}

#[derive(Default)]
pub struct TimelineNavSlot {
    pub state: TimelineNavState,
}

/// Kernel-registered slot owning plugin timeline scroll paging and pulse highlight state.
pub(crate) static TIMELINE_NAV: Slot<TimelineNavSlot> = Slot::new();

/// Builds the `Timeline` Luau service table.
pub fn build(lua: &Lua, vmx: &Rc<Vmx>, t: &Table) -> mlua::Result<()> {
    let plugin = vmx.half.id.clone();
    method(lua, t, "Turns", |lua, session_id: Option<String>| {
        if session_id.is_none() {
            cx::read(Dep::Routed);
        }
        let turns = with_app("Timeline:Turns", |app| {
            let sid = session_id.as_deref().or_else(|| app.active_session_id()).unwrap_or_default();
            if sid.is_empty() {
                return Ok(Vec::new());
            }
            cx::read(Dep::Session(sid.to_owned()));
            Ok(collect_turns(app, sid))
        })?;
        let out = lua.create_table_with_capacity(turns.len(), 0)?;
        for (idx, turn) in turns.into_iter().enumerate() {
            let row = lua.create_table_with_capacity(0, 7)?;
            row.raw_set("id", turn.id)?;
            row.raw_set("messageId", turn.message_id)?;
            row.raw_set("role", turn.role.as_str())?;
            row.raw_set("text", turn.text)?;
            row.raw_set("timestamp", turn.timestamp)?;
            row.raw_set("steps", turn.steps)?;
            row.raw_set("completed", turn.completed)?;
            out.raw_set(idx + 1, row)?;
        }
        Ok(out)
    })?;
    method(lua, t, "ActiveMessage", |_, ()| {
        cx::read(Dep::Routed);
        cx::read(Dep::TimelineActive);
        with_app("Timeline:ActiveMessage", |app| Ok(active_message(app)))
    })?;
    method(lua, t, "ScrollToMessage", move |lua, (session_id, message_id, opts): (String, String, Option<Value>)| {
        let highlight = match opts {
            Some(v) if !v.is_nil() => {
                let decoded: TimelineScrollOptions = Data::from_lua(v, lua)?
                    .decode()
                    .map_err(|e| mlua::Error::runtime(format!("TimelineScrollOptions: {e}")))?;
                decoded.highlight.unwrap_or(false)
            }
            _ => false,
        };
        if !message_id.is_empty() {
            cx::ask(&plugin, Request::ScrollToMessage { session_id, message_id, highlight });
        }
        Ok(())
    })?;
    lazy_signals(lua, vmx, t, "Timeline", &["Changed", "ActiveMessageChanged"])
}

#[derive(Clone, Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct TimelineScrollOptions {
    highlight: Option<bool>,
}

/// Ordered turn summary returned by `Timeline:Turns`.
pub struct TurnSummary {
    pub id: String,
    pub message_id: String,
    pub role: spec::TurnRole,
    pub text: String,
    pub timestamp: f64,
    pub steps: i64,
    pub completed: bool,
}

/// Ordered user and assistant turn summaries for session `sid`.
pub fn collect_turns(app: &App, sid: &str) -> Vec<TurnSummary> {
    let Some(t) = app.transcripts.get(sid) else {
        return Vec::new();
    };
    let revert = app.session(sid).and_then(|i| i.revert.as_deref());
    let busy = app.busy(sid);
    let mut out = Vec::new();
    struct PendingAssistant {
        id: String,
        timestamp: f64,
        steps: i64,
        all_settled: bool,
        texts: Vec<String>,
    }
    let mut cur: Option<PendingAssistant> = None;
    let flush = |cur: &mut Option<PendingAssistant>, out: &mut Vec<TurnSummary>, is_tail: bool| {
        if let Some(a) = cur.take() {
            out.push(TurnSummary {
                id: a.id.clone(),
                message_id: a.id,
                role: spec::TurnRole::Assistant,
                text: a.texts.join("\n\n"),
                timestamp: a.timestamp,
                steps: a.steps,
                completed: a.all_settled && !(is_tail && busy),
            });
        }
    };

    for msg in &t.messages {
        match msg {
            Message::User { id, text } => {
                if revert.is_some_and(|r| id.as_str() >= r) {
                    break;
                }
                flush(&mut cur, &mut out, false);
                let ts = opencode_kit::model::user_created(id).unwrap_or(0) as f64;
                out.push(TurnSummary {
                    id: id.clone(),
                    message_id: id.clone(),
                    role: spec::TurnRole::User,
                    text: text.clone(),
                    timestamp: ts,
                    steps: 1,
                    completed: true,
                });
            }
            Message::Assistant(a) => {
                if revert.is_some_and(|r| a.id.as_str() >= r) {
                    break;
                }
                let entry = cur.get_or_insert_with(|| {
                    let ts = if a.created > 0 { a.created } else { a.completed.unwrap_or(0) };
                    PendingAssistant {
                        id: a.id.clone(),
                        timestamp: ts as f64,
                        steps: 0,
                        all_settled: true,
                        texts: Vec::new(),
                    }
                });
                entry.steps += 1;
                entry.all_settled &= a.completed.is_some() || a.error.is_some();
                if entry.timestamp == 0.0 {
                    let ts = if a.created > 0 { a.created } else { a.completed.unwrap_or(0) };
                    if ts > 0 {
                        entry.timestamp = ts as f64;
                    }
                }
                for part in &a.parts {
                    if let Part::Text { text } = part {
                        let trimmed = text.trim();
                        if !trimmed.is_empty() {
                            entry.texts.push(trimmed.to_owned());
                        }
                    }
                }
            }
            Message::Note { id, .. } => {
                if revert.is_some_and(|r| id.as_str() >= r) {
                    break;
                }
                flush(&mut cur, &mut out, false);
            }
            Message::Notice(_) | Message::Compaction(_) => {}
        }
    }
    flush(&mut cur, &mut out, true);
    out
}

/// Fast version hash for `Timeline.Changed` on the active session.
pub fn turns_version(app: &App) -> u64 {
    let mut h = std::hash::DefaultHasher::new();
    let Some(sid) = app.active_session_id() else {
        return 0;
    };
    sid.hash(&mut h);
    let revert = app.session(sid).and_then(|i| i.revert.as_deref());
    revert.hash(&mut h);
    app.busy(sid).hash(&mut h);
    if let Some(t) = app.transcripts.get(sid) {
        t.messages.len().hash(&mut h);
        for msg in &t.messages {
            match msg {
                Message::User { id, text } => {
                    (0u8, id.as_str(), text.len()).hash(&mut h);
                }
                Message::Assistant(a) => {
                    let text_len: usize = a.parts.iter().map(|p| match p {
                        Part::Text { text } => text.len(),
                        _ => 0,
                    }).sum();
                    (1u8, a.id.as_str(), a.completed.is_some(), a.error.is_some(), text_len).hash(&mut h);
                }
                _ => {}
            }
        }
    }
    h.finish()
}

/// Returns the message id currently anchored or visible at the top of the active session timeline.
pub fn active_message(app: &App) -> Option<String> {
    let sid = app.active_session_id()?;
    if let crate::message_nav::Cursor::Selected {
        session,
        prompt,
        seek: crate::message_nav::Seek::Revealing
            | crate::message_nav::Seek::Placing
            | crate::message_nav::Seek::Fresh { .. },
        ..
    } = &app.kernel.slots.untracked(&crate::message_nav::MESSAGE_NAV).cursor
        && session == sid
    {
        return Some(prompt.clone());
    }
    let (row_key, _) = app.timeline_fx.ends.recall.place(sid)?;
    if let Some(id) = row_key.strip_prefix("u-").or_else(|| row_key.strip_prefix("uimg-")) {
        return Some(id.to_owned());
    }
    let t = rune::Tracked::untracked(&app.transcripts).get(sid)?;
    let rows = session_view::timeline::rows(app, t);
    let idx = (0..rows.len()).find(|&i| rows.get(i).is_some_and(|r| r.key == row_key))?;
    row_message_id(t, &rows, idx)
}

fn turn_first_assistant_id(t: &Transcript, idx: usize) -> Option<String> {
    let from = t.messages[..=idx.min(t.messages.len().saturating_sub(1))]
        .iter()
        .rposition(|m| matches!(m, Message::User { .. } | Message::Note { .. }))
        .map_or(0, |i| i + 1);
    t.messages.get(from..=idx)?.iter().find_map(|m| match m {
        Message::Assistant(a) => Some(a.id.clone()),
        _ => None,
    })
}

fn message_id_at(t: &Transcript, idx: usize) -> Option<String> {
    match t.messages.get(idx)? {
        Message::User { id, .. } | Message::Note { id, .. } => Some(id.clone()),
        Message::Assistant(_) => turn_first_assistant_id(t, idx),
        Message::Compaction(c) => Some(c.id.clone()),
        Message::Notice(n) => Some(n.id.clone()),
    }
}

fn row_message_id(t: &Transcript, rows: &session_view::timeline::Projection, idx: usize) -> Option<String> {
    for i in (0..=idx).rev() {
        let Some(r) = rows.get(i) else { continue };
        let id = match &r.content {
            RowContent::User { message, .. } => message_id_at(t, *message),
            RowContent::UserImages { id, .. } | RowContent::Pending { id, .. } => Some(id.clone()),
            RowContent::TurnText { message, .. } | RowContent::Error { message, .. } => message_id_at(t, *message),
            RowContent::Turn { start, end, .. } | RowContent::ToolImages { start, end, .. } => {
                t.messages.get(*start..*end).and_then(|slice| {
                    slice.iter().find_map(|m| match m {
                        Message::Assistant(a) => Some(a.id.clone()),
                        _ => None,
                    })
                })
            }
            RowContent::TurnTail { reply, anchor, .. } | RowContent::TurnFooter { reply, anchor, .. } => {
                reply.and_then(|m| message_id_at(t, m)).or_else(|| message_id_at(t, *anchor))
            }
            RowContent::TurnDiff { from, .. } => Some(from.clone()),
            _ => None,
        };
        if id.is_some() {
            return id;
        }
    }
    None
}

/// Finds the first projected timeline row key representing `message_id` in session `sid`.
fn find_row_for_message(app: &App, sid: &str, message_id: &str) -> Option<(String, bool)> {
    let t = app.transcripts.get(sid)?;
    let rows = session_view::timeline::rows(app, t);
    for r in rows.iter() {
        match &r.content {
            RowContent::User { message, .. } => {
                if matches!(t.messages.get(*message), Some(Message::User { id, .. }) if id == message_id) {
                    return Some((r.key.clone(), true));
                }
            }
            RowContent::UserImages { id, .. } if id == message_id => {
                return Some((r.key.clone(), true));
            }
            RowContent::TurnText { message, .. } | RowContent::Error { message, .. } => {
                if matches!(t.messages.get(*message), Some(Message::Assistant(a)) if a.id == message_id)
                    || turn_first_assistant_id(t, *message).as_deref() == Some(message_id)
                {
                    return Some((r.key.clone(), false));
                }
            }
            RowContent::Turn { start, end, .. } => {
                if t.messages
                    .get(*start..*end)
                    .is_some_and(|s| s.iter().any(|m| matches!(m, Message::Assistant(a) if a.id == message_id)))
                {
                    return Some((r.key.clone(), false));
                }
            }
            RowContent::TurnTail { reply, anchor, .. } | RowContent::TurnFooter { reply, anchor, .. } => {
                let hit = reply.is_some_and(|m| matches!(t.messages.get(m), Some(Message::Assistant(a)) if a.id == message_id))
                    || matches!(t.messages.get(*anchor), Some(Message::Assistant(a)) if a.id == message_id);
                if hit {
                    return Some((r.key.clone(), false));
                }
            }
            _ => {}
        }
    }
    None
}

/// Executes `Timeline:ScrollToMessage` against the active session timeline.
pub fn scroll_to_message(app: &mut App, session_id: String, message_id: String, highlight: bool, tx: &mut Tx) {
    let sid = if session_id.is_empty() {
        let Some(active) = app.active_session_id().map(str::to_owned) else { return };
        active
    } else {
        session_id
    };
    if app.active_session_id() != Some(sid.as_str()) {
        return;
    }
    if scroll_loaded(app, &sid, &message_id, highlight, tx) {
        return;
    }
    if session_view::TimelineHost::more_above(app, &sid) {
        let last_len = app.transcripts.get(&sid).map_or(0, |t| t.messages.len());
        let slot = app.kernel.slots.get_mut(&TIMELINE_NAV);
        let _ = step(&mut slot.state, TimelineNavEvent::BeginPaging {
            session: sid.clone(),
            message_id,
            highlight,
            last_len,
        });
        app.read_toward_place(&sid, tx);
    }
}

fn scroll_loaded(app: &mut App, sid: &str, message_id: &str, highlight: bool, tx: &mut Tx) -> bool {
    let Some((row_key, is_user)) = find_row_for_message(app, sid, message_id) else {
        return false;
    };
    tx.instant();
    if is_user && crate::message_nav::jump_to(app, sid, message_id, tx) {
        // `message_nav::jump_to` already revealed the row, scheduled sticky-header placement,
        // updated `MESSAGE_NAV`, and announced the turn heading.
    } else {
        let scroll = format!("scroll-{sid}");
        tx.scroll_into_view_in(scroll, row_key.clone());
        let nav = app.kernel.slots.get_mut(&crate::message_nav::MESSAGE_NAV);
        drop(crate::message_nav::step(
            &mut nav.cursor,
            crate::message_nav::Event::Jumped { session: sid, prompt: message_id, row: &row_key },
        ));
        tx.wake_after(Duration::ZERO);
    }
    let now = tx.clock();
    let slot = app.kernel.slots.get_mut(&TIMELINE_NAV);
    if highlight {
        if let Some(TimelineNavEffect::WakeAt(due)) = step(&mut slot.state, TimelineNavEvent::Pulse {
            session: sid.to_owned(),
            row_key,
            now,
        }) {
            tx.wake_at(due);
        }
    } else {
        let _ = step(&mut slot.state, TimelineNavEvent::Clear);
    }
    true
}

/// Returns the currently pulse-highlighted timeline row key for `session`, if any.
pub fn highlighted_row<'a>(app: &'a App, session: &str) -> Option<&'a str> {
    match &app.kernel.slots.get(&TIMELINE_NAV).state {
        TimelineNavState::Pulsing { session: s, row_key, .. } if s == session => Some(row_key.as_str()),
        _ => None,
    }
}

/// Advances history-paging seeks and expires pulse highlights. Zero-cost when idle.
pub fn poll(app: &mut App, tx: &mut Tx) -> bool {
    let current = &app.kernel.slots.untracked(&TIMELINE_NAV).state;
    match current {
        TimelineNavState::Idle => false,
        TimelineNavState::Pulsing { until, .. } => {
            if tx.clock() + 1e-3 >= *until {
                let slot = app.kernel.slots.get_mut(&TIMELINE_NAV);
                let _ = step(&mut slot.state, TimelineNavEvent::Tick { now: tx.clock() });
                true
            } else {
                false
            }
        }
        TimelineNavState::Paging { session, message_id, highlight, pages_loaded, last_len } => {
            let (session, message_id, highlight, pages_loaded, last_len) = (
                session.clone(),
                message_id.clone(),
                *highlight,
                *pages_loaded,
                *last_len,
            );
            if app.active_session_id() != Some(session.as_str()) {
                let slot = app.kernel.slots.get_mut(&TIMELINE_NAV);
                let _ = step(&mut slot.state, TimelineNavEvent::Clear);
                return true;
            }
            if scroll_loaded(app, &session, &message_id, highlight, tx) {
                return true;
            }
            let cur_len = app.transcripts.get(&session).map_or(0, |t| t.messages.len());
            if cur_len > last_len {
                if pages_loaded < MAX_HISTORY_PAGES && session_view::TimelineHost::more_above(app, &session) {
                    if let TimelineNavState::Paging { pages_loaded: p, last_len: l, .. } =
                        &mut app.kernel.slots.get_mut(&TIMELINE_NAV).state
                    {
                        *p += 1;
                        *l = cur_len;
                    }
                    app.read_toward_place(&session, tx);
                    return true;
                }
                let slot = app.kernel.slots.get_mut(&TIMELINE_NAV);
                let _ = step(&mut slot.state, TimelineNavEvent::Clear);
                return true;
            }
            if !session_view::TimelineHost::more_above(app, &session) {
                let slot = app.kernel.slots.get_mut(&TIMELINE_NAV);
                let _ = step(&mut slot.state, TimelineNavEvent::Clear);
                return true;
            }
            false
        }
    }
}
