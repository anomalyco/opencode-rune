//! Tracks live SSE-opened streaming parts (`opencode#68097`) and active-run assistant steps so
//! paged or restored transcripts without `NoticeKind::Idle` never mistake finished historical
//! steps for an active multi-step turn (`packages/session-ui/src/timeline/turn-phase-machine.ts:15,57`).

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock, PoisonError};

use super::super::{Message, NoticeKind, Part};

/// How a host reconciles a transcript's active-run step marks against server execution state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunSync {
    /// Server is not executing this session: clear all active-run step marks.
    Idle,
    /// Server is executing while an undelivered steer waits locally (or before active-session
    /// sync has completed): preserve existing marks without seeding a completed historical step.
    RunningWithPendingSteer,
    /// Server is executing this session with no undelivered local steer: mark the trailing
    /// non-idle, non-errored assistant step so inter-step gaps stay live across cold attach
    /// or reconnect.
    Running,
}

/// Text and reasoning parts whose `session.{text,reasoning}.started` this client saw
/// (`packages/client/src/solid/data.ts:616-624`, `opencode#68097`).
fn streaming_parts() -> &'static Mutex<HashSet<(String, bool, usize)>> {
    static PARTS: OnceLock<Mutex<HashSet<(String, bool, usize)>>> = OnceLock::new();
    PARTS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Assistant step IDs belonging to an open execution on this client, keeping multi-step turns
/// live across inter-step gaps without resurrecting settled historical turns.
fn live_run_steps() -> &'static Mutex<HashSet<String>> {
    static STEPS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    STEPS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Whether assistant message `id` belongs to an open execution on this client.
pub fn is_live_run_step(id: &str) -> bool {
    let set = live_run_steps().lock().unwrap_or_else(PoisonError::into_inner);
    !set.is_empty() && set.contains(id)
}

pub(super) fn mark_live_run_step(id: &str) {
    if id.is_empty() {
        return;
    }
    let mut set = live_run_steps().lock().unwrap_or_else(PoisonError::into_inner);
    if set.len() >= 4096 {
        set.clear();
    }
    set.insert(id.to_owned());
}

pub(super) fn unmark_live_run_step(id: &str) {
    let mut set = live_run_steps().lock().unwrap_or_else(PoisonError::into_inner);
    if !set.is_empty() {
        set.remove(id);
    }
}

pub(super) fn clear_live_run_transcript(messages: &[Message]) {
    let mut set = live_run_steps().lock().unwrap_or_else(PoisonError::into_inner);
    if set.is_empty() {
        return;
    }
    set.retain(|mid| !messages.iter().rev().any(|m| matches!(m, Message::Assistant(a) if a.id == *mid)));
    if set.is_empty() && set.capacity() > 64 {
        set.shrink_to_fit();
    }
}

pub(super) fn sync_live_run_messages(messages: &[Message], sync: RunSync) {
    match sync {
        RunSync::Idle => clear_live_run_transcript(messages),
        RunSync::RunningWithPendingSteer => {}
        RunSync::Running => {
            for m in messages.iter().rev() {
                match m {
                    Message::Notice(n) if n.kind == NoticeKind::Idle => {
                        clear_live_run_transcript(messages);
                        return;
                    }
                    Message::User { .. } | Message::Note { .. } => {
                        clear_live_run_transcript(messages);
                        return;
                    }
                    Message::Assistant(a) => {
                        if a.error.is_none() || a.retry.is_some() {
                            mark_live_run_step(&a.id);
                        } else {
                            clear_live_run_transcript(messages);
                        }
                        return;
                    }
                    Message::Notice(_) | Message::Compaction(_) => {}
                }
            }
        }
    }
}

pub(super) fn reconcile_caught_live_run(messages: &[Message], had_active_run: bool) {
    for m in messages.iter().rev() {
        match m {
            Message::Notice(n) if n.kind == NoticeKind::Idle => {
                clear_live_run_transcript(messages);
                return;
            }
            Message::User { .. } | Message::Note { .. } => {
                clear_live_run_transcript(messages);
                return;
            }
            Message::Assistant(a) => {
                let open_or_retrying = (a.completed.is_none() && a.error.is_none()) || a.retry.is_some();
                if open_or_retrying || (had_active_run && a.error.is_none()) {
                    mark_live_run_step(&a.id);
                } else {
                    clear_live_run_transcript(messages);
                }
                return;
            }
            Message::Notice(_) | Message::Compaction(_) => {}
        }
    }
}

pub(super) fn stream_ordinal(parts: &[Part], is_text: bool, ordinal: Option<usize>) -> usize {
    ordinal.unwrap_or_else(|| {
        let kind = |p: &Part| if is_text { matches!(p, Part::Text { .. }) } else { matches!(p, Part::Reasoning { .. }) };
        parts.iter().filter(|p| kind(p)).count().saturating_sub(1)
    })
}

pub(super) fn mark_streaming(mid: &str, is_text: bool, ordinal: usize) {
    let mut set = streaming_parts().lock().unwrap_or_else(PoisonError::into_inner);
    if set.len() >= 4096 {
        set.clear();
    }
    set.insert((mid.to_owned(), is_text, ordinal));
}

pub(super) fn is_streaming(mid: &str, is_text: bool, ordinal: usize) -> bool {
    let set = streaming_parts().lock().unwrap_or_else(PoisonError::into_inner);
    !set.is_empty() && set.iter().any(|(m, t, o)| *t == is_text && *o == ordinal && m == mid)
}

pub(super) fn unmark_streaming(mid: &str, is_text: bool, ordinal: usize) {
    let mut set = streaming_parts().lock().unwrap_or_else(PoisonError::into_inner);
    if !set.is_empty() {
        set.retain(|(m, t, o)| !(*t == is_text && *o == ordinal && m == mid));
    }
}

pub(super) fn clear_streaming_message(id: &str) {
    retain_streaming_parts(id, &[]);
}

pub(super) fn retain_streaming_parts(id: &str, keep: &[(bool, usize)]) {
    let mut set = streaming_parts().lock().unwrap_or_else(PoisonError::into_inner);
    if set.is_empty() {
        return;
    }
    set.retain(|(mid, is_text, ord)| mid != id || keep.contains(&(*is_text, *ord)));
}

pub(super) fn clear_streaming_messages(ids: &HashSet<String>) {
    if ids.is_empty() {
        return;
    }
    let mut set = streaming_parts().lock().unwrap_or_else(PoisonError::into_inner);
    if set.is_empty() {
        return;
    }
    set.retain(|(mid, _, _)| !ids.contains(mid));
}

pub(super) fn clear_streaming_transcript(messages: &[Message]) {
    let mut set = streaming_parts().lock().unwrap_or_else(PoisonError::into_inner);
    if set.is_empty() {
        return;
    }
    set.retain(|(mid, _, _)| !messages.iter().rev().any(|m| matches!(m, Message::Assistant(a) if a.id == *mid)));
    if set.is_empty() && set.capacity() > 64 {
        set.shrink_to_fit();
    }
}