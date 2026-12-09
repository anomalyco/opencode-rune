//! The storybook's Subagent rows story (Timeline › Subagent rows): agents start one after
//! another and work through their steps; the first finishes, the newest fails, and the rest
//! finish later, each reporting back to the open session as the server does. Under Reports the
//! open session sends the first a follow-up, then one finishes, one fails and one is stopped,
//! and an agent with no task named starts.
//! S starts another, F finishes the oldest, E fails the newest, X stops the oldest, U sends the
//! oldest running a follow-up, R replays.

use opencode_kit::model::{Assistant, Finished, Message, Notice, NoticeKind, Outcome, Part, SessionInfo, ToolStatus, Transcript};
use rune::{Play, Tx};
use serde_json::json;

use crate::App;
use crate::stories::{Trigger, emit, replay, sid};

/// How many agents the story starts, three first. Under Working, one agent runs in a turn that
/// is still working, so Working sits under its card.
pub const VARIANTS: &[(&str, usize)] = &[
    ("3 agents", 1),
    ("1 agent", 0),
    ("6 agents", 2),
    ("Under Working", 3),
    ("Reports", 4),
    ("Up & down · tiles", 5),
    ("Child watch & return", 6),
];
const COUNTS: [usize; 5] = [1, 3, 6, 1, 3];

pub const KEYS: &[Trigger] = &[
    replay(open),
    Trigger { key: 's', label: "Start another", run: |s, tx| spawn(s, tx) },
    Trigger { key: 'f', label: "Finish the oldest", run: |s, tx| finish_oldest(s, tx) },
    Trigger { key: 'e', label: "Fail the newest", run: |s, tx| fail_newest(s, tx) },
    Trigger { key: 'x', label: "Stop the oldest", run: |s, tx| stop_oldest(s, tx) },
    Trigger { key: 'u', label: "Follow up with the oldest", run: |s, tx| follow_up(s, tx) },
];

/// Seconds between one agent's steps.
const STEP: f64 = 0.9;

/// Each agent's task and the tool calls it works through, as (tool, input field, value).
type Agent = (&'static str, &'static str, &'static [(&'static str, &'static str, &'static str)]);
const AGENTS: &[Agent] = &[
    ("general", "Review the reconnect change", &[("read", "filePath", "src/net/backoff.ts"), ("read", "filePath", "src/net/backoff.test.ts"), ("shell", "description", "Run the net tests"), ("grep", "pattern", "retryBudget")]),
    ("explore", "Find every caller of reconnect()", &[("grep", "pattern", "reconnect("), ("read", "filePath", "src/net/stream.ts"), ("read", "filePath", "src/app/session/live.ts"), ("glob", "pattern", "src/**/*.test.ts")]),
    ("general", "Write tests for jittered backoff with a fake clock and a dropped socket", &[("read", "filePath", "test/utils/clock.ts"), ("write", "filePath", "src/net/jitter.test.ts"), ("shell", "description", "bun test src/net/jitter.test.ts"), ("edit", "filePath", "src/net/jitter.test.ts")]),
    ("explore", "Map how session titles reach the sidebar", &[("grep", "pattern", "session.renamed"), ("read", "filePath", "src/sidebar/list.tsx"), ("read", "filePath", "src/sync/sessions.ts")]),
    ("general", "Profile the timeline's scroll path", &[("shell", "description", "Record a scroll trace"), ("read", "filePath", "src/timeline/virtualizer.tsx"), ("grep", "pattern", "measureRow")]),
    ("explore", "Check the event stream for frames dropped under load", &[("read", "filePath", "src/net/events.ts"), ("grep", "pattern", "onFrame"), ("webfetch", "url", "https://example.com/sse-spec")]),
];

/// What each agent answers when it finishes.
const ANSWERS: &[&str] = &[
    "Looks right; one nit on the retry cap in backoff.ts",
    "7 callers; two skip the backoff",
    "Added 6 tests, all passing",
    "Titles arrive by session.updated, then the list re-sorts",
    "measureRow runs twice a frame while resizing",
    "No drops below 2k events a second",
];

fn child(k: usize) -> String {
    format!("ses_story_agent_{k:02}")
}

/// The story's agents so far, in the order they started.
fn started(s: &App) -> Vec<String> {
    (0..).map(child).take_while(|c| s.session(c).is_some()).collect()
}

/// The agents start a beat apart and step along. At 4.5 s the oldest finishes and the newest
/// fails, so one of each shows from 5.4 s until the rest finish at 9 s.
fn open(s: &mut App, tx: &mut Play<App>) {
    s.finish_stream();
    if *s.fixture_run.variant == 5 {
        open_up_down_tiles(s, tx);
        return;
    }
    if *s.fixture_run.variant == 6 {
        open_child_watch_return(s, tx);
        return;
    }
    let n = COUNTS[s.fixture_run.variant.min(4)];
    let working = s.fixture_run.variant == 3;
    if working {
        let id = sid(s);
        if let Some(Message::Assistant(a)) = s.transcripts.get_mut(&id).and_then(|t| t.messages.last_mut()) {
            a.completed = None.into();
        }
        s.running.insert(id);
    }
    for k in 0..n {
        tx.after(0.3 + k as f64 * 0.25, |s, tx| spawn(s, tx));
    }
    let mut t = 0.3 + STEP;
    while t < 20.0 {
        tx.after(t, |s, tx| advance(s, tx));
        t += STEP;
    }
    if working {
        return;
    }
    if s.fixture_run.variant == 4 {
        tx.after(2.0, |s, tx| follow_up(s, tx));
        tx.after(3.5, |s, tx| finish_oldest(s, tx));
        tx.after(4.0, |s, tx| fail_newest(s, tx));
        tx.after(4.5, |s, tx| stop_oldest(s, tx));
        tx.after(5.0, |s, tx| spawn_as(s, tx, false));
        return;
    }
    tx.after(4.5, |s, tx| finish_oldest(s, tx));
    if n > 1 {
        tx.after(5.4, |s, tx| fail_newest(s, tx));
    }
    for k in 0..n.saturating_sub(2) {
        tx.after(9.0 + k as f64 * 0.6, |s, tx| finish_oldest(s, tx));
    }
}

/// The last answer in the open session, where its calls go.
fn last_answer<'a>(s: &'a mut App, parent: &str) -> Option<&'a mut Assistant> {
    let t = s.transcripts.get_mut(parent)?;
    t.messages.iter_mut().rev().find_map(|m| match m {
        Message::Assistant(a) => Some(a),
        _ => None,
    })
}

/// The open session starts writing a call to the next agent: "Delegating agent…" until
/// [`spawn`] starts it.
pub fn delegate(s: &mut App, tx: &mut Tx) {
    let parent = sid(s);
    let k = started(s).len();
    let call = Part::tool(
        format!("call_story_agent_{k:02}"),
        "subagent",
        ToolStatus::Pending,
        Vec::new(),
        opencode_kit::model::ToolPayload::new("subagent", json!({}), json!({})),
    );
    if let Some(a) = last_answer(s, &parent) {
        a.parts.push(call);
    }
    tx.wake_after(std::time::Duration::ZERO);
}

/// Whether a call [`delegate`] started is still being written.
pub fn delegating(s: &mut App) -> bool {
    let parent = sid(s);
    last_answer(s, &parent).is_some_and(|a| a.parts.iter().any(|p| matches!(p, Part::Tool(t) if t.status == ToolStatus::Pending)))
}

/// The open session calls another agent in the background: its card joins the timeline (or the
/// call [`delegate`] started is written), and its session starts running.
pub fn spawn(s: &mut App, tx: &mut Tx) {
    spawn_as(s, tx, true);
}

/// [`spawn`], with the agent's task named in its call or (`titled` false) not.
fn spawn_as(s: &mut App, tx: &mut Tx, titled: bool) {
    let parent = sid(s);
    let k = started(s).len();
    let (agent, title, _) = AGENTS[k % AGENTS.len()];
    let title = if titled { title } else { "" };
    let id = child(k);
    let call_id = format!("call_story_agent_{k:02}");
    let from = s.session(&parent).cloned().unwrap_or_default();
    s.sessions.push(SessionInfo {
        id: id.as_str().into(),
        parent: Some(Box::from(parent.as_str())),
        project: from.project,
        directory: from.directory,
        title: title.into(),
        agent: opencode_kit::model::intern_agent_opt(agent),
        created: *s.now_ms,
        updated: *s.now_ms,
        ..Default::default()
    });
    let call = Part::tool(
        call_id.as_str(),
        "subagent",
        ToolStatus::Completed,
        Vec::new(),
        opencode_kit::model::ToolPayload::new("subagent", json!({ "agent": agent, "description": title, "background": true }), json!({ "sessionID": id, "status": "running" })),
    );
    if let Some(a) = last_answer(s, &parent) {
        let pos = a.parts.iter().position(|p| matches!(p, Part::Tool(t) if &*t.id == call_id));
        match pos {
            Some(idx) => a.parts.set(idx, call),
            None => a.parts.push(call),
        }
    }
    emit(s, "session.execution.started", json!({ "sessionID": id }), tx);
}

/// Each running agent moves on to its next step.
pub fn advance(s: &mut App, tx: &mut Tx) {
    for (k, id) in started(s).into_iter().enumerate() {
        if !s.running.contains(&id) {
            continue;
        }
        let steps = AGENTS[k % AGENTS.len()].2;
        let since = s.session(&id).map_or(0, |i| *s.now_ms - i.created);
        let (name, field, value) = steps[(since as f64 / 1000.0 / STEP) as usize % steps.len()];
        let mut input = json!({});
        input[field] = value.into();
        emit(s, "session.tool.called", json!({ "sessionID": id, "name": name, "input": input }), tx);
    }
}

/// The oldest running agent answers and finishes.
pub fn finish_oldest(s: &mut App, tx: &mut Tx) {
    let all = started(s);
    if let Some(k) = all.iter().position(|c| s.running.contains(c)) {
        let id = all[k].clone();
        let answer = Assistant {
            id: format!("msg_story_answer_{k:02}"),
            completed: Some(*s.now_ms).into(),
            parts: vec![Part::Text { text: ANSWERS[k % ANSWERS.len()].into() }].into(),
            ..Default::default()
        };
        s.transcripts.entry(id.clone()).or_insert_with(|| Transcript::new(id.clone(), Vec::new())).messages.push(Message::Assistant(answer));
        emit(s, "session.execution.succeeded", json!({ "sessionID": id }), tx);
        report(s, k, Outcome::Completed);
    }
}

/// The newest running agent stops on an error.
pub fn fail_newest(s: &mut App, tx: &mut Tx) {
    let all = started(s);
    if let Some(k) = all.iter().rposition(|c| s.running.contains(c)) {
        let id = all[k].clone();
        emit(s, "session.execution.failed", json!({ "sessionID": id, "error": { "message": "The provider is rate limiting this key" } }), tx);
        report(s, k, Outcome::Error);
    }
}

/// The oldest running agent is stopped.
pub fn stop_oldest(s: &mut App, tx: &mut Tx) {
    let all = started(s);
    if let Some(k) = all.iter().position(|c| s.running.contains(c)) {
        let id = all[k].clone();
        emit(s, "session.execution.failed", json!({ "sessionID": id, "error": { "message": "Aborted" } }), tx);
        report(s, k, Outcome::Cancelled);
    }
}

/// The open session sends agent `k` a follow-up: a subagent call naming its session.
pub fn follow_up(s: &mut App, tx: &mut Tx) {
    let parent = sid(s);
    let all = started(s);
    let Some(k) = all.iter().position(|c| s.running.contains(c)) else { return };
    let (agent, _, _) = AGENTS[k % AGENTS.len()];
    let call = Part::tool(
        format!("call_story_agent_{k:02}_follow_up"),
        "subagent",
        ToolStatus::Completed,
        Vec::new(),
        opencode_kit::model::ToolPayload::new("subagent", json!({ "agent": agent, "description": "Also cover the jitter cap", "sessionID": all[k] }), json!({ "sessionID": all[k], "status": "running" })),
    );
    if let Some(a) = last_answer(s, &parent) {
        a.parts.push(call);
    }
    tx.wake_after(std::time::Duration::ZERO);
}

/// Agent `k` reports back to the open session, as the server's synthetic message does.
fn report(s: &mut App, k: usize, outcome: Outcome) {
    let parent = sid(s);
    let (agent, title, _) = AGENTS[k % AGENTS.len()];
    let finished = Finished { agent: Some(agent.into()), subagent: true, outcome, data: Some(title.into()), required: outcome == Outcome::Error, shell: None, child: Some(child(k)) };
    let notice = Notice { id: format!("msg_story_report_{k:02}"), kind: NoticeKind::Finished(finished) };
    if let Some(t) = s.transcripts.get_mut(&parent) {
        t.messages.push(Message::Notice(notice));
    }
}

/// Compact 120 fps lifecycle sweep (`0 -> 1 -> 2 -> 3 -> 2 -> 1 -> 0` subagents) with
/// `Timeline icon tiles` on, exercising capsule mount/roll/plural-swap/exit and tile
/// `Running -> Done / Failed` indicator + rolling elapsed-time lock.
fn open_up_down_tiles(s: &mut App, tx: &mut Play<App>) {
    s.settings.timeline_tiles = Some(true);
    tx.after(0.15, |s, tx| spawn(s, tx));
    tx.after(0.50, |s, tx| spawn(s, tx));
    tx.after(0.85, |s, tx| spawn(s, tx));
    tx.after(1.10, |s, tx| advance(s, tx));
    tx.after(1.70, |s, tx| finish_oldest(s, tx));
    tx.after(2.20, |s, tx| fail_newest(s, tx));
    tx.after(2.70, |s, tx| finish_oldest(s, tx));
}

/// Parent -> running child drill-in -> live child completion (`TurnTail` + `SubagentBar`) ->
/// `Main session` (`Esc`) return to parent.
fn open_child_watch_return(s: &mut App, tx: &mut Play<App>) {
    s.settings.timeline_tiles = Some(true);
    let parent = sid(s);
    let cid = child(0);
    let (agent, title) = ("explore", "Find every caller of reconnect()");
    let began = *s.now_ms - 8_200;
    let from = s.session(&parent).cloned().unwrap_or_default();
    let model = Some(opencode_kit::model::intern_model(opencode_kit::model::ModelRef {
        provider: "anthropic".into(),
        id: "claude-opus-5-5".into(),
        variant: "high".into(),
    }));
    s.sessions.push(SessionInfo {
        id: cid.as_str().into(),
        parent: Some(Box::from(parent.as_str())),
        project: from.project,
        directory: from.directory,
        title: title.into(),
        agent: opencode_kit::model::intern_agent_opt(agent),
        model: model.clone(),
        created: began,
        updated: *s.now_ms,
        busy: opencode_kit::model::OptTimestamp::some(began),
        ..Default::default()
    });
    if let Some(a) = last_answer(s, &parent) {
        a.parts.push(Part::tool(
            "call_story_agent_00",
            "subagent",
            ToolStatus::Completed,
            Vec::new(),
            opencode_kit::model::ToolPayload::new(
                "subagent",
                json!({ "agent": agent, "description": title, "background": true }),
                json!({ "sessionID": cid, "status": "running" }),
            ),
        ));
    }
    s.transcripts.insert(
        cid.clone(),
        Transcript::new(
            cid.clone(),
            vec![
                Message::User { id: "msg_child_u0".into(), text: title.into() },
                Message::Assistant(Assistant {
                    id: "msg_child_a0".into(),
                    created: began + 200,
                    completed: None.into(),
                    model,
                    parts: vec![
                        Part::tool(
                            "call_child_0",
                            "grep",
                            ToolStatus::Completed,
                            Vec::new(),
                            opencode_kit::model::ToolPayload::new(
                                "grep",
                                json!({ "pattern": "reconnect(" }),
                                json!({ "matches": 7 }),
                            ),
                        ),
                        Part::tool(
                            "call_child_1",
                            "read",
                            ToolStatus::Completed,
                            Vec::new(),
                            opencode_kit::model::ToolPayload::new(
                                "read",
                                json!({ "filePath": "src/net/stream.ts" }),
                                json!({}),
                            ),
                        ),
                    ]
                    .into(),
                    ..Default::default()
                }),
            ],
        ),
    );
    s.running.insert(cid.clone());
    let parent_open = parent.clone();
    let cid_open = cid.clone();
    tx.after(0.30, move |s, tx| {
        tx.instant();
        s.open_child(&parent_open, &cid_open, title, agent, tx);
    });
    let cid_step = cid.clone();
    tx.after(0.90, move |s, tx| {
        emit(
            s,
            "session.tool.called",
            json!({ "sessionID": cid_step, "id": "call_child_2", "name": "read", "input": { "filePath": "src/app/session/live.ts" } }),
            tx,
        );
    });
    let parent_done = parent;
    tx.after(1.55, move |s, tx| {
        if let Some(t) = s.transcripts.get_mut(&cid)
            && let Some(Message::Assistant(a)) = t.messages.last_mut()
        {
            a.parts.push(Part::Text { text: "Found 7 callers of `reconnect()`; two bypass jittered backoff.".into() });
            a.completed = Some(*s.now_ms).into();
        }
        emit(s, "session.execution.succeeded", json!({ "sessionID": cid }), tx);
        let finished = Finished {
            agent: Some(agent.into()),
            subagent: true,
            outcome: Outcome::Completed,
            data: Some(title.into()),
            required: false,
            shell: None,
            child: Some(cid.clone()),
        };
        if let Some(pt) = s.transcripts.get_mut(&parent_done) {
            pt.messages.push(Message::Notice(Notice { id: "msg_story_report_00".into(), kind: NoticeKind::Finished(finished) }));
        }
    });
    tx.after(2.40, |s, tx| {
        tx.instant();
        s.open_parent(tx);
    });
}

rune_register::register!(crate::stories::STORY_LIST: crate::stories::Story = [
    crate::stories::Story::session("Timeline/Subagent rows", KEYS).variants(VARIANTS),
]);
