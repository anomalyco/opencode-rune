//! The storybook's Permission story (Composer › Permission): two subagents and a shell run under
//! the open session, so the activity capsule stands over the composer, and one subagent asks to run
//! a command, so the permission card takes the composer's place under the capsule. Variants: the
//! subagent's ask with its message and pattern, a tool sending arguments, and two waiting at once.
//! R replays.

use opencode_kit::model::{Pending, SessionInfo};
use rune::Play;

use crate::App;
use crate::stories::{Trigger, replay, sid};

pub const VARIANTS: &[(&str, usize)] = &[("Subagent asks", 0), ("Arguments", 1), ("Two waiting", 2)];
const KEYS: &[Trigger] = &[replay(open)];

fn child(k: usize) -> String {
    format!("ses_story_perm_{k:02}")
}

fn open(s: &mut App, _: &mut Play<App>) {
    s.finish_stream();
    s.settings.auto_accept = false;
    s.pending.clear();
    let parent = sid(s);
    let from = s.session(&parent).cloned().unwrap_or_default();
    let now = *s.now_ms;
    s.sessions.retain(|i| !i.id.starts_with("ses_story_perm_"));
    for (k, agent, title, ago) in [(0, "explore", "Trace auth token refresh", 12_000), (1, "review", "Review the session lock change", 31_000)] {
        s.sessions.push(SessionInfo {
            id: child(k),
            parent: Some(parent.clone()),
            project: from.project.clone(),
            directory: from.directory.clone(),
            title: title.into(),
            agent: agent.into(),
            created: now - ago,
            updated: now,
            ..Default::default()
        });
        s.running.insert(child(k));
    }
    s.kernel.slots.get_mut(&crate::subagents::SHELLS).push_running(opencode_feature_subagents::Shell {
        id: "sh_story_perm".into(),
        session: parent.clone(),
        call: String::new(),
        command: "bun run watch".into(),
        started: now - 8_000,
        directory: from.directory.clone(),
    });
    let variant = *s.fixture_run.variant;
    let ask = |id: &str, session: String, message: &str, input: Vec<String>, resource: &str| Pending::Permission {
        id: id.into(),
        session,
        action: "bash".into(),
        resources: vec![resource.into()],
        message: message.into(),
        input,
        can_save: true,
        required: false,
    };
    let first = match variant {
        1 => ask("per_story_perm", child(1), "", vec!["command: cargo check --workspace".into(), "description: Check the whole workspace".into()], "cargo check --workspace"),
        _ => ask("per_story_perm", child(1), "Allow running cargo check --workspace?", Vec::new(), "cargo check --workspace"),
    };
    let _ = s.add_pending(first);
    if variant == 2 {
        let _ = s.add_pending(ask("per_story_perm_2", child(0), "Allow running git fetch origin?", Vec::new(), "git fetch origin"));
    }
}

rune_register::register!(crate::stories::STORY_LIST: crate::stories::Story = [
    crate::stories::Story::session("Composer/Permission", KEYS).variants(VARIANTS),
]);
