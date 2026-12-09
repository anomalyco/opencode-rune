//! The storybook's activity list with long rows (Composer › Activity list, long rows): six
//! subagents across gateway and direct providers (`opencode/gemini-4-neon`,
//! `console-acme/deepseek-v4.1-flash`, `claude-agent/opus`, `openai/gpt-6-astra`,
//! `opencode-go/kimi-k2.5`, plus an unnamed model fallback), one waiting on a permission and one
//! whose step failed, a clickable background script, and two background shells, the list open over
//! the composer. Subagent rows resolve their downstream model-maker logo, scripts and shells drill
//! into their detail panel in place, a corner dot marks only subagents that need you or failed, and
//! cut titles fade into the run time (or Stop, under the pointer). O opens and closes it, C drills
//! into or leaves the script, R replays.

use opencode_kit::model::{Assistant, Message, ModelRef, Pending, Retry, SessionInfo, Transcript};
use rune::{Play, Tx};

use crate::App;
use crate::stories::{Trigger, replay, sid};

const VARIANTS: &[(&str, usize)] = &[("List", 0), ("Script", 1), ("Tab switch jobs", 2)];

pub const KEYS: &[Trigger] = &[
    replay(open),
    Trigger {
        key: 'o',
        label: "Open or close the list",
        run: |s, _| {
            let next = !s.kernel.slots.get(&crate::subagents::SHELLS).activity.is_open();
            crate::subagents::shells::set_open(s, next);
        },
    },
    Trigger { key: 'c', label: "Open or leave the script", run: toggle_script },
];

/// Agent, provider, model id, variant, title, and how long ago it started.
const TASKS: &[(&str, &str, &str, &str, &str, i64)] = &[
    ("general", "opencode", "gemini-4-neon", "high", "Fix the parser's error recovery after an unclosed brace in nested match arms", 3_306_000),
    ("explore", "console-acme", "deepseek-v4.1-flash", "", "Move the diff helpers into their own crate and delete the old walker module", 3_148_000),
    ("general", "claude-agent", "opus", "high", "Approved: also drop the legacy env override in this cleanup pass and update the docs", 3_061_000),
    ("general", "openai", "gpt-6-astra", "high", "Vectorize the byte scanner with a 64-lane mask and keep a scalar fallback", 1_742_000),
    ("general", "opencode-go", "kimi-k2.5", "", "Replace the hand-rolled JSON concatenation with the streaming writer", 1_160_000),
    ("general", "", "", "", "Evict test-only fakes from production files in the terminal package", 762_000),
];

/// The row that waits on a permission, and the one whose latest step failed.
const WAITING: usize = 3;
const FAILED: usize = 4;

const SCRIPT_ID: &str = "cm_story_rows_script";
const SCRIPT_CODE: &str = "\
// Audit workspace crates and summarize compiler diagnostics
const check = await tools.shell({
  command: \"cargo check --workspace --message-format short\",
});
return await llm(`Summarize diagnostics:\\n${check.output}`);";

const SHELLS: &[(&str, i64)] = &[
    ("cargo build --release --workspace --all-features --locked --target aarch64-apple-darwin", 637_000),
    ("bun run typecheck && bun run lint --max-warnings 0 --cache", 65_000),
];

fn child(k: usize) -> String {
    format!("ses_story_rows_{k:02}")
}

fn toggle_script(s: &mut App, tx: &mut Play<App>) {
    if s.kernel.slots.get(&crate::subagents::SHELLS).activity.shown_script().is_some() {
        opencode_feature_subagents::shells_view::back_pressed(s, tx);
        return;
    }
    let parent = sid(s);
    if let Some(sc) = crate::subagents::jobs::scripts(s, &parent).into_iter().find(|sc| sc.id == SCRIPT_ID) {
        crate::subagents::shells::set_open(s, true);
        opencode_feature_subagents::shells_view::open_script(s, sc, tx);
    }
}

/// Six agents, a script and two shells run, and the list (or script detail) is open.
fn open(s: &mut App, play: &mut Play<App>) {
    s.finish_stream();
    let parent = sid(s);
    let now = *s.now_ms;
    let from = s.session(&parent).cloned().unwrap_or_default();
    s.sessions.retain(|i| !i.id.starts_with("ses_story_rows_"));
    for (k, (agent, provider, model, variant, title, ago)) in TASKS.iter().enumerate() {
        s.sessions.push(SessionInfo {
            id: child(k).into(),
            parent: Some(Box::from(parent.as_str())),
            project: from.project.clone(),
            directory: from.directory.share(),
            title: (*title).into(),
            agent: opencode_kit::model::intern_agent_opt(agent),
            model: opencode_kit::model::intern_model_opt(ModelRef {
                provider: (*provider).into(),
                id: (*model).into(),
                variant: (*variant).into(),
            }),
            created: now - ago,
            updated: now,
            ..Default::default()
        });
        s.running.insert(child(k));
    }
    s.pending.retain(|p| p.session() != child(WAITING));
    s.pending.push(Pending::Permission {
        id: "perm_story_rows".into(),
        session: child(WAITING),
        action: "bash".into(),
        resources: vec!["cargo bench -p scanner".into()],
        message: "Allow running cargo bench -p scanner?".into(),
        input: Vec::new(),
        can_save: true,
        required: true,
    });
    let mut failed = Assistant {
        id: "msg_story_rows_failed".into(),
        created: now - 20_000,
        ..Default::default()
    };
    failed.set_error(Some("Provider overloaded".into()));
    failed.set_retry(Some(Retry { attempt: 2, at: now + 8_000, message: "Provider overloaded".into() }));
    s.transcripts.insert(child(FAILED), Transcript::new(child(FAILED), vec![Message::Assistant(failed)]));
    let info = serde_json::json!({
        "id": SCRIPT_ID,
        "kind": "codemode",
        "status": "running",
        "sessionID": parent,
        "time": { "started": now - 655_000 },
    });
    crate::subagents::jobs::event(s, "experimental.job.updated", &serde_json::json!({ "info": info }));
    super::capsule::name_script(s, &parent, SCRIPT_ID, SCRIPT_CODE);
    for (k, (command, ago)) in SHELLS.iter().enumerate() {
        s.kernel.slots.get_mut(&crate::subagents::SHELLS).push_running(opencode_feature_subagents::Shell {
            id: format!("sh_story_rows_{k}"),
            session: parent.clone(),
            call: String::new(),
            command: (*command).into(),
            started: now - ago,
            directory: from.directory.clone(),
        });
    }
    crate::subagents::shells::set_open(s, false);
    if *s.fixture_run.variant == 2 {
        setup_tab_switch_jobs(s, &parent, play);
        return;
    }
    crate::subagents::shells::set_open(s, true);
    if *s.fixture_run.variant == 1
        && let Some(sc) = crate::subagents::jobs::scripts(s, &parent).into_iter().find(|sc| sc.id == SCRIPT_ID)
    {
        let mut instant = Tx::default();
        opencode_feature_subagents::shells_view::open_script(s, sc, &mut instant);
    }
}

fn setup_tab_switch_jobs(s: &mut App, tab1: &str, tx: &mut Play<App>) {
    use opencode_feature_subagents::shells::{JobListReply, SubagentReply, apply_reply};
    use opencode_kit::model::{JobTrackerEvent, parse_job};
    crate::scenes::side_tabs(s);
    let tab2 = crate::stories::fixture_ids::THIRD.to_owned();
    let t1 = tab1.to_owned();
    let now = *s.now_ms;
    let Some(job1) = parse_job(&serde_json::json!({
        "id": SCRIPT_ID,
        "kind": "codemode",
        "status": "running",
        "sessionID": t1,
        "time": { "started": now - 655_000 },
    })) else { return };
    let dispatch_open = |s: &mut App, session: &str| -> Option<u64> {
        let scope = opencode_feature_subagents::SubagentsHost::server_scope(s).to_owned();
        let effs = s.kernel.slots.get_mut(&crate::subagents::SHELLS).jobs.entry(scope).or_default().step(JobTrackerEvent::Opened { session: session.to_owned() });
        effs.first().map(|opencode_kit::model::JobTrackerEffect::List { attempt, .. }| *attempt)
    };
    let (t1_a, t2_a, t1_b) = (t1.clone(), tab2.clone(), t1.clone());
    tx.after(0.25, move |s, tx| {
        s.open(&t2_a, tx);
        if let Some(att) = dispatch_open(s, &t2_a) {
            tx.after(0.02, move |s, _| apply_reply(s, SubagentReply::Jobs { attempt: att, result: JobListReply::Supported(Vec::new()) }));
        }
    });
    tx.after(0.75, move |s, tx| {
        s.open(&t1_a, tx);
        let j = job1.clone();
        if let Some(att) = dispatch_open(s, &t1_a) {
            tx.after(0.02, move |s, _| apply_reply(s, SubagentReply::Jobs { attempt: att, result: JobListReply::Supported(vec![j]) }));
        }
    });
    let t2_b = tab2;
    tx.after(1.30, move |s, tx| {
        s.open(&t2_b, tx);
        if let Some(att) = dispatch_open(s, &t2_b) {
            tx.after(0.02, move |s, _| apply_reply(s, SubagentReply::Jobs { attempt: att, result: JobListReply::Supported(Vec::new()) }));
        }
    });
    tx.after(1.75, move |s, tx| {
        s.open(&t1_b, tx);
    });
}

rune_register::register!(crate::stories::STORY_LIST: crate::stories::Story = [
    crate::stories::Story::session("Composer/Activity list, long rows", KEYS).variants(VARIANTS),
]);
