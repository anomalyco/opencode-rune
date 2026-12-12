//! The Long tool group story's simultaneous-drip variant: a 40-tool group opens at the pinned
//! end while the live reply below it keeps streaming, so the settle's no-growth prepend and the
//! drip's own growth land on the same poll without one snapping the other.

use opencode_kit::model::{Assistant, Message, Part, ToolStatus};
use rune::Play;

use crate::App;

/// Ends `session` with a running turn whose 40 tools fold into the long group and whose text
/// keeps arriving across the staged open's settle.
pub(super) fn open(s: &mut App, tx: &mut Play<App>, session: &str) {
    let Some(t) = s.transcripts.get_mut(session) else { return };
    let mut parts: Vec<Part> = (0..super::TOOLS).map(|k| super::live_tool_part(k, ToolStatus::Completed)).collect();
    parts.push(Part::Text { text: "The watchdog and the backoff hold up so far.".into() });
    t.messages.push(Message::User { id: "msg_zzfold0".into(), text: "Look through the reconnect code again before you merge.".into() });
    t.messages.push(Message::Assistant(Assistant { id: "msg_zzfold1".into(), completed: None.into(), parts: parts.into(), ..Default::default() }));
    s.running.insert(session.to_owned());
    let id = session.to_owned();
    crate::stories::emit(s, "session.text.started", serde_json::json!({ "sessionID": id, "assistantMessageID": "msg_zzfold1", "ordinal": 0 }), tx);
    // The group opens at 0.6 s and settles about 0.64 s later; these deltas straddle that frame.
    tx.after(0.6, |s, tx| super::flip(s, tx));
    let words = "The retry loop still waits out the full window on a half-open socket, so a long sleep never reaches the reader.";
    for (k, w) in words.split_inclusive(' ').enumerate() {
        let sid = id.clone();
        let delta = w.to_owned();
        tx.after(1.14 + k as f64 * 0.045, move |s, tx| {
            crate::stories::emit(s, "session.text.delta", serde_json::json!({ "sessionID": sid, "assistantMessageID": "msg_zzfold1", "ordinal": 0, "delta": delta }), tx);
        });
    }
}
