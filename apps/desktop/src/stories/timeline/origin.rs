//! The storybook's Message origin story (Timeline › Message origin): compares a plain typed
//! prompt, a Voice bubble with an expandable raw transcript, a cross-session forward, an
//! automation trigger, and external sources with and without a link. T toggles the voice
//! transcript; R replays.

use opencode_kit::model::{Assistant, Message, Origin, Part, SessionInfo};
use rune::{El, Play};

use crate::App;
use crate::palette::Pal;
use crate::stories::{Story, Trigger, frame, replay, sid, stage};

const VOICE_MSG: &str = "msg_origin_voice";
const SOURCE_SESSION: &str = "ses_origin_auth_layer";

pub const VARIANTS: &[(&str, usize)] = &[("Default", 0), ("Transcript open", 1)];

const KEYS: &[Trigger] = &[
    replay(open),
    Trigger {
        key: 't',
        label: "Toggle voice transcript",
        run: toggle_transcript,
    },
];

fn toggle_transcript(s: &mut App, tx: &mut Play<App>) {
    let key = session_view::timeline::origin::transcript_key(VOICE_MSG);
    crate::disclosure::toggle_expanded(s, &key);
    tx.instant();
}

fn origin_view(s: &App, p: &Pal) -> El {
    frame(p, "story-session")
        .h_full()
        .max_h(1040.0)
        .child(crate::view::story_session(s, p))
        .children(crate::popup::view(s, p))
}

fn seed(s: &mut App) {
    s.finish_stream();
    if !s.sessions.iter().any(|info| info.id == SOURCE_SESSION) {
        s.sessions.push(SessionInfo {
            id: SOURCE_SESSION.into(),
            title: "Refactor auth layer".into(),
            ..Default::default()
        });
    }
    let id = sid(s);
    let Some(t) = s.transcripts.get_mut(&id) else { return };
    t.messages = vec![
        Message::User {
            id: "msg_origin_typed".into(),
            text: "Did nightly triage catch the auth token regression?".into(),
            origin: None,
        },
        Message::User {
            id: VOICE_MSG.into(),
            text: "Also check pull request 142 against the auth branch.".into(),
            origin: Some(Origin::Voice {
                label: Some("iPhone".into()),
                transcript: Some(
                    "uh also check pull request 142 against the auth branch".into(),
                ),
            }),
        },
        Message::User {
            id: "msg_origin_session".into(),
            text: "Token refresh now retries once on 401 before clearing credentials.".into(),
            origin: Some(Origin::Session {
                session_id: SOURCE_SESSION.into(),
            }),
        },
        Message::User {
            id: "msg_origin_automation".into(),
            text: "Review open pull requests updated in the last 24 hours and summarize failures.".into(),
            origin: Some(Origin::Automation {
                automation_id: "auto_nightly_pr_triage".into(),
                name: Some("Nightly PR triage".into()),
                run: Some(18),
            }),
        },
        Message::User {
            id: "msg_origin_ext_url".into(),
            text: "CI failed on test_refresh_race after rebasing onto dev.".into(),
            origin: Some(Origin::External {
                label: "GitHub · pull/142".into(),
                url: Some("https://github.com/anomalyco/opencode/pull/142".into()),
            }),
        },
        Message::User {
            id: "msg_origin_ext_plain".into(),
            text: "Keep the fallback decoder read-only so existing session history renders cleanly.".into(),
            origin: Some(Origin::External {
                label: "Meeting transcript".into(),
                url: None,
            }),
        },
        Message::Assistant(Assistant {
            id: "msg_origin_reply_end".into(),
            completed: Some(1),
            parts: vec![Part::Text {
                text: "All six provenance sources are wired and ready for review.".into(),
            }].into(),
            ..Default::default()
        }),
    ];
    let key = session_view::timeline::origin::transcript_key(VOICE_MSG);
    if *s.fixture_run.variant == 1 {
        s.timeline_fx.expanded.insert(key);
    } else {
        s.timeline_fx.expanded.remove(&key);
    }
}

fn open(s: &mut App, tx: &mut Play<App>) {
    tx.instant();
    seed(s);
}

rune_register::register!(crate::stories::STORY_LIST: Story = [
    Story {
        path: "Timeline/Message origin",
        scene: |s| stage(s, origin_view),
        knobs: &[],
        keys: KEYS,
        variants: VARIANTS,
    },
]);
