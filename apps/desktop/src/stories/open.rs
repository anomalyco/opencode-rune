//! The actual session page and opening path, with deterministic page and image delivery.
use std::sync::{Arc, mpsc::Sender};
use opencode_kit::model::{self, Message, Transcript};
use rune::{El, Play, col, text};
use serde_json::json;
use crate::{App, Route, palette::Pal, session_pages::{Key, Page, PageResult, Pages}};
use crate::stories::{Trigger, replay};

const TARGET: &str = "ses_open_story";
const MEDIA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// Kernel state slot for the Session opening story's active replay state.
pub(crate) static OPEN_DEMO: opencode_kernel::Slot<Option<Demo>> = opencode_kernel::Slot::new();

pub struct Demo {
    page: Arc<Page>,
    extra: Vec<Arc<Page>>,
    send: Sender<PageResult>,
    png: Vec<u8>,
    at: usize,
    // The "Switch at once" variant: a faithful replay of the old route switch.
    before: bool,
}

/// The storybook's Session opening stories, in order.
pub const PATHS: [&str; 4] = ["Session opening/Cold · ready at 100 ms", "Session opening/Prefetched · ready now", "Session opening/Slow · 150 ms fallback", "Session opening/Subagent · ready now"];
/// Each story's triggers: R sets it up and clicks 0.75 s in, O clicks now.
pub const KEYS: [&[Trigger]; 4] = [&[replay(open_at::<0>), CLICK], &[replay(open_at::<1>), CLICK], &[replay(open_at::<2>), CLICK], &[replay(open_at::<3>), CLICK]];
/// How the click opens the session: waiting for its content, or the old route switch at once.
pub const VARIANTS: &[(&str, usize)] = &[
    ("Wait for the content", 0),
    ("Switch at once", 1),
    ("SSE + paged history", 2),
    ("Cold subagent hold", 3),
];
const CLICK: Trigger = Trigger { key: 'o', label: "Open now", run: click };

pub fn setup(s: &mut App, at: usize) {
    let prefetched = matches!(at, 1 | 3);
    let png = picture();
    let mut messages: Vec<_> = (0..24).map(|i| Message::User { id:format!("story_note_{i:02}"), text:format!("Layout review {i}: keep the chart aligned with the session header.") }).collect();
    messages.extend(model::parse_messages(&json!({"data":[
        {"id":"story_image", "type":"user", "text":"Here's the revised dashboard. Does the chart have enough room?", "files":[{"mime":"image/png", "name":"dashboard.png", "uri":format!("media:{MEDIA}")}]},
        {"id":"story_answer", "type":"assistant", "time":{"created":100,"completed":101}, "tokens":{"input":42000}, "content":[{"type":"text","text":"Yes. The chart now fills the available width, and the controls stay aligned with the header.\n\nThe final image size and scroll position should be ready on the first frame."}]}
    ]})));
    let page = Arc::new(Page { epoch: 0, explicit_open: true, key:Key { id:TARGET.into(), updated:0 }, messages, cursor:None, stubs:vec![], asked:0, history:false, read_of: Default::default(), images:vec![], bytes:0, read:Default::default() });
    let (pages, send) = Pages::fixture(prefetched.then(|| page.clone()));
    s.pages.set(pages);
    s.transcripts.remove(TARGET);
    *s.opening = None;
    s.composer_ext.attach = Default::default();
    s.composer_ext.attach.fixture_media(MEDIA, prefetched.then(|| png.clone()));
    *s.route = Route::here("ses_open_previous".into());
    s.transcripts.insert("ses_open_previous".into(), Transcript::new("ses_open_previous".into(), vec![Message::User { id:"story_previous".into(), text:"Keep this session visible while the dashboard review gets ready.".into() }]));
    if !s.sessions.iter().any(|i| i.id == TARGET) {
        let mut info = s.sessions.first().cloned().unwrap_or_default();
        info.id = TARGET.into(); info.title = "Dashboard review".into(); info.parent = None;
        s.sessions.push(info.clone());
        info.id = "ses_open_previous".into(); info.title = "Current session".into();
        s.sessions.push(info);
    }
    if let Some(info) = s.sessions.iter_mut().find(|i| i.id == TARGET) {
        info.parent = (at == 3).then(|| "ses_open_previous".into());
    }
    s.composer.focused = false;
    let mut extra = Vec::new();
    let variant = *s.fixture_run.variant;
    if at == 3 && matches!(variant, 2 | 3) {
        let (pages, send2) = Pages::fixture(None);
        s.pages.set(pages);
        s.running.insert(TARGET.into());
        let stub = |idx: usize, prompt: bool| opencode_kit::model::MessageStub {
            id: format!("msg_sub_{idx:03}"),
            kind: if prompt { opencode_kit::model::MessageStubKind::Prompt } else { opencode_kit::model::MessageStubKind::Assistant },
            created: 1_000 + idx as i64,
        };
        let mut all = vec![
            Message::User {
                id: "msg_sub_000".into(),
                text: "You are a subagent started by a Code Mode script.\n- Measure the compiler modules in parallel and report back.".into(),
            },
            Message::Assistant(model::Assistant {
                id: "msg_sub_001".into(),
                completed: Some(1_001).into(),
                parts: vec![model::Part::Text { text: "I'll start by measuring the directories in parallel.".into() }].into(),
                ..Default::default()
            }),
        ];
        for idx in 2..=86usize {
            let status = if idx == 86 { model::ToolStatus::Running } else { model::ToolStatus::Completed };
            let pl = model::ToolPayload::new("shell", json!({ "command": format!("wc -l src/mod_{idx:02}.rs") }), json!({}));
            all.push(Message::Assistant(model::Assistant {
                id: format!("msg_sub_{idx:03}").into(),
                completed: (idx < 86).then_some(1_000 + idx as i64).into(),
                parts: vec![model::Part::tool(format!("call_sub_{idx:03}"), "shell", status, vec![], pl)].into(),
                ..Default::default()
            }));
        }
        if variant == 2 {
            s.transcripts.insert(TARGET.into(), Transcript::new(TARGET.into(), all.clone()));
            s.apply_event("session.created", &json!({ "sessionID": TARGET, "parentID": "ses_open_previous", "title": "Subsystem Scout 3" }));
        } else {
            s.transcripts.remove(TARGET);
        }
        let newest = Arc::new(Page {
            epoch: 0,
            explicit_open: true,
            key: Key { id: TARGET.into(), updated: 0 },
            messages: all[75..].to_vec(),
            cursor: Some("cur_75".into()),
            stubs: (75..=86).map(|i| stub(i, false)).collect(),
            asked: 12,
            history: false,
            read_of: crate::session_pages::ReadOf::Newest,
            images: vec![],
            bytes: 0,
            read: Default::default(),
        });
        let fill = Arc::new(Page {
            epoch: 0,
            explicit_open: true,
            key: Key { id: TARGET.into(), updated: 0 },
            messages: all[7..75].to_vec(),
            cursor: Some("cur_07".into()),
            stubs: (7..75).map(|i| stub(i, false)).collect(),
            asked: 68,
            history: true,
            read_of: crate::session_pages::ReadOf::Before("cur_75".into()),
            images: vec![],
            bytes: 0,
            read: Default::default(),
        });
        let rest = Arc::new(Page {
            epoch: 0,
            explicit_open: true,
            key: Key { id: TARGET.into(), updated: 0 },
            messages: all[..7].to_vec(),
            cursor: None,
            stubs: (0..7).map(|i| stub(i, i == 0)).collect(),
            asked: 20,
            history: true,
            read_of: crate::session_pages::ReadOf::Before("cur_07".into()),
            images: vec![],
            bytes: 0,
            read: Default::default(),
        });
        extra = vec![fill, rest];
        *s.kernel.slots.get_mut(&OPEN_DEMO) = Some(Demo { page: newest, extra, send: send2, png, at, before: false });
        return;
    }
    *s.kernel.slots.get_mut(&OPEN_DEMO) = Some(Demo { page, extra, send, png, at, before: false });
}

/// A Session opening story's setup: the click lands 0.75 s in (0.25 s for subagent paged variants).
fn open_at<const AT: usize>(s: &mut App, tx: &mut Play<App>) { open(s, AT, tx) }

fn open(s: &mut App, at: usize, tx: &mut Play<App>) {
    setup(s, at);
    let variant = *s.fixture_run.variant;
    if let Some(d) = s.kernel.slots.get_mut(&OPEN_DEMO).as_mut() {
        d.before = variant == 1;
    }
    tx.after(if at == 3 && matches!(variant, 2 | 3) { 0.25 } else { 0.75 }, click);
}

fn click(s: &mut App, tx: &mut Play<App>) {
    tx.clear();
    let Some(d) = s.kernel.slots.get(&OPEN_DEMO).as_ref() else { return };
    let (at, before, has_extra) = (d.at, d.before, !d.extra.is_empty());
    if before { s.open_now(TARGET, tx); s.open_page(TARGET, tx); } else { s.open(TARGET, tx); }
    if has_extra {
        tx.after(0.03, deliver);
        tx.after(0.11, |s, tx| {
            let future = rune::time::Instant::now() + std::time::Duration::from_millis(60);
            s.pages_tick_history_for_story(TARGET, future, false, tx);
            if let Some(d) = s.kernel.slots.get(&OPEN_DEMO).as_ref() && let Some(p) = d.extra.first() {
                d.send.send((0, Ok(p.clone()))).ok();
            }
        });
        tx.after(0.18, |s, tx| {
            let now = rune::time::Instant::now();
            s.pages_tick_history_for_story(TARGET, now, true, tx);
            if let Some(d) = s.kernel.slots.get(&OPEN_DEMO).as_ref() && let Some(p) = d.extra.get(1) {
                d.send.send((0, Ok(p.clone()))).ok();
            }
        });
        return;
    }
    if !matches!(at, 1 | 3) {
        tx.after(if at == 2 { 0.25 } else { 0.05 }, deliver);
        tx.after(if at == 2 { 0.4 } else { 0.1 }, pixels);
    }
}

/// The page arriving, then its picture: the O trigger's later steps.
pub(crate) fn arrive(s: &mut App, picture: bool) {
    let Some(d) = s.kernel.slots.get(&OPEN_DEMO).as_ref() else { return };
    if picture {
        let png = d.png.clone();
        s.composer_ext.attach.fixture_media(MEDIA, Some(png));
    } else {
        d.send.send((0, Ok(d.page.clone()))).ok();
    }
}

fn deliver(s: &mut App, _: &mut Play<App>) {
    // A second click's page finds the first's receiver gone.
    arrive(s, false);
}
fn pixels(s: &mut App, _: &mut Play<App>) {
    arrive(s, true);
}

pub fn view(s: &App, p: &Pal) -> El {
    let Some(d) = s.kernel.slots.get(&OPEN_DEMO).as_ref() else { return col() };
    let Route::Session { id, .. } = &*s.route else { return col() };
    let label = if d.before { "Immediate transcript" } else { "Type while the transcript loads" };
    col().key("opening-stage").w_full().h_full()
        .child(text(label).font(crate::view::UI).color(p.muted).px(16.0).py(16.0))
        .child(crate::view::session_page(s, p, id))
}

fn picture() -> Vec<u8> {
    let image = image::RgbImage::from_fn(640, 360, |x,y| {
        let bar = x > 45 && x < 600 && x % 70 < 38 && y > 310 - (x / 70) * 25 && y < 310;
        image::Rgb(if bar { [92, 171, 190] } else if y % 60 == 10 { [58, 65, 72] } else { [30, 35, 42] })
    });
    let mut out = std::io::Cursor::new(Vec::new());
    image.write_to(&mut out, image::ImageFormat::Png).ok();
    out.into_inner()
}

/// One of the Session opening stories.
const fn story(at: usize) -> crate::stories::Story {
    crate::stories::Story { path: PATHS[at], scene: |s| crate::stories::stage(s, crate::stories::opening_view), knobs: &[], keys: KEYS[at], variants: VARIANTS }
}

rune_register::register!(crate::stories::STORY_LIST: crate::stories::Story = [story(0), story(1), story(2), story(3)]);
