//! Headless verification scene (`explored-stream-expand`) reproducing the mid-expand trailing
//! thought arrival: a collapsed `Explored 2 web searches, 34 pages` group (`c-call_fold_00`) sits
//! above an active `Thinking` row, and at `t = 0.58 s` (80 ms into an expand clicked at `t = 0.50 s`)
//! reasoning ends and prose begins streaming.

use opencode_kit::model::{Assistant, Message, OptTimestamp, Part, ReasoningText, ToolPayload, ToolStatus};
use serde_json::json;

use crate::App;

const MSG_ID: &str = "msg_fold_a0";
const SEARCHES: usize = 2;
const PAGES: usize = 34;

pub(super) fn scene(s: &mut App) {
    crate::stories::scenes::open_scene(s);
    s.finish_stream();
    let sid = crate::stories::sid(s);
    let Some(t) = s.transcripts.get_mut(&sid) else { return };

    let mut parts: Vec<Part> = Vec::with_capacity(SEARCHES + PAGES + 1);
    for k in 0..(SEARCHES + PAGES) {
        let id = format!("call_fold_{k:02}");
        let (name, input) = if k < SEARCHES {
            ("websearch", json!({ "query": format!("tModLoader emerald crafting recipe query {}", k + 1) }))
        } else {
            ("webfetch", json!({ "url": format!("https://terraria.wiki.gg/wiki/Recipes/Page_{k:02}") }))
        };
        parts.push(Part::tool(id, name, ToolStatus::Completed, vec![], ToolPayload::new(name, input, serde_json::Value::Null)));
    }
    parts.push(Part::Reasoning {
        text: ReasoningText::live("## Calculating precise material costs\nChecking crafting recipes...".into()),
        started: 1,
        completed: OptTimestamp::NONE,
    });

    t.messages = vec![
        Message::User {
            id: "msg_fold_u0".into(),
            text: "How many emeralds do I need for the crafting recipe in current tModLoader?".into(),
        },
        Message::Assistant(Assistant {
            id: MSG_ID.into(),
            completed: None.into(),
            parts: parts.into(),
            ..Default::default()
        }),
    ];
    s.running.insert(sid.clone());

    *s.fixture_run.playback = [
        (0.58, "session.reasoning.ended".into(), json!({ "sessionID": sid, "assistantMessageID": MSG_ID, "ordinal": 0 })),
        (0.58, "session.text.started".into(), json!({ "sessionID": sid, "assistantMessageID": MSG_ID, "ordinal": 0 })),
        (0.58, "session.text.delta".into(), json!({
            "sessionID": sid,
            "assistantMessageID": MSG_ID,
            "ordinal": 0,
            "delta": "You already have more than enough emeralds — in current tModLoader, you only need 3 Emeralds.",
        })),
    ]
    .into();
}