//! Zero-DOM `session.tool.progress` shared application, metadata stripping for fallback
//! `Incoming::Event` payloads, and deduplicated `Heard` heap accounting for `memory.breakdown`.

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;

use opencode_kit::client::Incoming;
use serde_json::{Map, Value};

use super::{Done, Heard, StreamEvent};
use crate::{App, Source, pickers};

const LARGE_RAW_META_DROP_BYTES: usize = 64 * 1024;

impl App {
    /// Applies a zero-DOM `Incoming::ToolProgress` frame directly against `Transcript` without
    /// constructing a `serde_json::Value` tree unless a fixture or listening plugin needs it.
    pub(super) fn apply_tool_progress_shared(
        &mut self,
        session_id: String,
        assistant_message_id: String,
        id: String,
        directory: Option<String>,
        raw_metadata: Arc<str>,
    ) -> Heard {
        let is_running = rune::Tracked::untracked(&self.running).contains(&session_id);
        let (transcript, child_summary) = self
            .transcript_edits
            .edit_event(
                &mut self.transcripts,
                &session_id,
                "session.tool.progress",
                &Value::Null,
                is_running,
                |t| {
                    let dirty = t.apply_tool_progress_raw(
                        &session_id,
                        &assistant_message_id,
                        &id,
                        &raw_metadata,
                    );
                    (dirty, dirty.is_some())
                },
            )
            .unwrap_or((false, false));
        let done = Done {
            transcript,
            child_summary,
            ..Done::default()
        };
        let need_full = matches!(rune::Tracked::untracked(&self.source), Source::Fixture)
            || crate::plugin_host::listens_to(self, "session.tool.progress");
        let mut map = Map::with_capacity(if need_full { 5 } else { 1 });
        map.insert("sessionID".to_owned(), Value::String(session_id));
        if need_full {
            map.insert(
                "assistantMessageID".to_owned(),
                Value::String(assistant_message_id),
            );
            map.insert("id".to_owned(), Value::String(id));
            let meta_val =
                opencode_kit::json::from_str::<Value>(&raw_metadata).unwrap_or(Value::Null);
            map.insert("metadata".to_owned(), meta_val);
            if let Some(dir) = directory {
                let mut loc = Map::with_capacity(1);
                loc.insert("directory".to_owned(), Value::String(dir));
                map.insert("eventLocation".to_owned(), Value::Object(loc));
            }
        }
        if raw_metadata.len() >= LARGE_RAW_META_DROP_BYTES {
            opencode_ui::drop_off_ui(raw_metadata);
        }
        Heard::Event(StreamEvent {
            ty: "session.tool.progress".to_owned(),
            data: Value::Object(map),
            done,
            notice: Cell::default(),
            sound: Cell::default(),
        })
    }

    /// Strips the large `metadata` subtree out of a fallback `Incoming::Event`
    /// `session.tool.progress` payload after `apply_event_shared` when neither fixture recording
    /// nor any plugin listens for it, offloading the dropped `Value` off the UI thread.
    pub(super) fn strip_tool_progress_metadata(&self, data: &mut Value) {
        if matches!(rune::Tracked::untracked(&self.source), Source::Fixture)
            || crate::plugin_host::listens_to(self, "session.tool.progress")
        {
            return;
        }
        if let Some(map) = data.as_object_mut()
            && let Some(old_meta) = map.remove("metadata")
            && !old_meta.is_null()
        {
            opencode_ui::drop_off_ui(old_meta);
        }
    }
}

impl Heard {
    /// Approximate heap bytes owned by this applied stream item (excluding `Rc` header).
    fn heap_bytes_dedup(&self, seen: &mut HashSet<usize>) -> usize {
        match self {
            Self::Event(e) => {
                e.ty.capacity()
                    .saturating_add(opencode_kit::json::value_heap_bytes_capped(&e.data, 65_536))
                    .saturating_add(
                        e.done
                            .deleted
                            .capacity()
                            .saturating_mul(std::mem::size_of::<String>()),
                    )
                    .saturating_add(
                        e.done
                            .deleted
                            .iter()
                            .fold(0usize, |a, s| a.saturating_add(s.capacity())),
                    )
                    .saturating_add(
                        e.done
                            .selected
                            .as_ref()
                            .map_or(0, |_| std::mem::size_of::<pickers::SelectedEvent>()),
                    )
            }
            Self::Message(m) => {
                std::mem::size_of::<Incoming>().saturating_add(m.heap_bytes_dedup(seen))
            }
        }
    }
}

/// Deduplicated heap bytes for one `Rc<Heard>` across `Member::heard` and `STREAM_BACKLOG`.
pub(crate) fn rc_heard_bytes(h: &Rc<Heard>, seen: &mut HashSet<usize>) -> usize {
    if seen.insert(Rc::as_ptr(h) as usize) {
        std::mem::size_of::<Heard>().saturating_add(h.heap_bytes_dedup(seen))
    } else {
        0
    }
}
