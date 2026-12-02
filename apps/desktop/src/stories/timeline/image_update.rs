//! Storybook stage for `Timeline/Inline image update`: shows a reply with two inline local
//! markdown images (`reset-timeline.png` and `unchanged.png`), then exercises file changes,
//! mutating tools, session reopen, `Held`-slot `304` revalidation after `rest()`, and an
//! off-screen reload landing while the row is scrolled out of view.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use opencode_kit::model::{Assistant, Attachment, Message, Part, ToolStatus};
use rune::{El, Play, TextStyle, col, el, row, text};
use serde_json::json;
use session_view::images::markdown::FileFetchResult;

use crate::App;
use crate::palette::Pal;
use crate::stories::{Story, Trigger, emit, frame, replay, sid, stage};

const CHART_PATH: &str = "reset-timeline.png";
const UNCHANGED_PATH: &str = "unchanged.png";
const OTHER_SESSION: &str = "ses_fx0002aaaaaaaaaaaaaaaaaa";

static UPDATED: AtomicBool = AtomicBool::new(false);
static SLOW_V2: AtomicBool = AtomicBool::new(false);
static CHART_DOWNLOADS: AtomicUsize = AtomicUsize::new(0);
static CHART_304: AtomicUsize = AtomicUsize::new(0);
static UNCHANGED_DOWNLOADS: AtomicUsize = AtomicUsize::new(0);
static UNCHANGED_304: AtomicUsize = AtomicUsize::new(0);

const KEYS: &[Trigger] = &[
    replay(open),
    Trigger { key: 'u', label: "Overwrite image", run: apply_update },
    Trigger { key: 'o', label: "Open tool thumbnail", run: view_tool_thumb },
];

const VARIANTS: &[(&str, usize)] = &[
    ("File changed", 0),
    ("Bash tool", 1),
    ("Reopen session", 2),
    ("Held 304", 3),
    ("Off-screen reload", 4),
];

/// V1 (coral-red 5-bar chart) and V2 (emerald-green 6-bar chart), identical 520×170 dimensions,
/// plus an unchanged royal-blue reference strip (520×90).
fn chart_v1() -> &'static [u8] {
    static BYTES: OnceLock<Vec<u8>> = OnceLock::new();
    BYTES.get_or_init(|| bars_png((520, 170), [42, 22, 24], [228, 76, 60], 5))
}

fn chart_v2() -> &'static [u8] {
    static BYTES: OnceLock<Vec<u8>> = OnceLock::new();
    BYTES.get_or_init(|| bars_png((520, 170), [18, 38, 30], [46, 204, 113], 6))
}

fn unchanged_png() -> &'static [u8] {
    static BYTES: OnceLock<Vec<u8>> = OnceLock::new();
    BYTES.get_or_init(|| bars_png((520, 90), [20, 30, 52], [66, 133, 244], 3))
}

fn bars_png((w, h): (u32, u32), bg: [u8; 3], bar: [u8; 3], rows: u32) -> Vec<u8> {
    let img = image::RgbImage::from_fn(w, h, |x, y| {
        if x < 4 || y < 4 || x >= w - 4 || y >= h - 4 {
            return image::Rgb(bar);
        }
        let pad_y = 18;
        let usable = h.saturating_sub(pad_y * 2).max(1);
        let step = (usable / rows.max(1)).max(1);
        if y >= pad_y && y < h - pad_y {
            let idx = (y - pad_y) / step;
            let in_row = (y - pad_y) % step;
            let bar_h = (step * 2 / 3).max(4);
            let bar_w = ((w - 48) * (idx + 2) / (rows + 2)).min(w - 48);
            if idx < rows && in_row < bar_h && x >= 24 && x < 24 + bar_w {
                return image::Rgb(bar);
            }
        }
        image::Rgb(bg)
    });
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png).ok();
    out.into_inner()
}

fn tool_v2_attachments() -> Vec<Attachment> {
    vec![Attachment {
        mime: "image/png".into(),
        name: CHART_PATH.into(),
        bytes: Arc::from(chart_v2()),
        media: None,
    }]
}

fn install_fetch(s: &App) {
    UPDATED.store(false, Ordering::SeqCst);
    SLOW_V2.store(*s.fixture_run.variant == 4, Ordering::SeqCst);
    CHART_DOWNLOADS.store(0, Ordering::SeqCst);
    CHART_304.store(0, Ordering::SeqCst);
    UNCHANGED_DOWNLOADS.store(0, Ordering::SeqCst);
    UNCHANGED_304.store(0, Ordering::SeqCst);
    s.composer_ext.attach.markdown.set_conditional_fetch(
        Arc::new(|_dir: &str, path: &str, if_none_match: Option<&str>| match path {
            CHART_PATH => {
                let updated = UPDATED.load(Ordering::SeqCst);
                if updated && SLOW_V2.load(Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(80));
                }
                let etag = if updated { "W/\"chart-v2\"" } else { "W/\"chart-v1\"" };
                if if_none_match == Some(etag) {
                    CHART_304.fetch_add(1, Ordering::SeqCst);
                    return Ok(FileFetchResult::NotModified { etag: Some(etag.to_owned()) });
                }
                CHART_DOWNLOADS.fetch_add(1, Ordering::SeqCst);
                let bytes = if updated { chart_v2().to_vec() } else { chart_v1().to_vec() };
                Ok(FileFetchResult::Modified { bytes, etag: Some(etag.to_owned()) })
            }
            UNCHANGED_PATH => {
                let etag = "W/\"unchanged-v1\"";
                if if_none_match == Some(etag) {
                    UNCHANGED_304.fetch_add(1, Ordering::SeqCst);
                    return Ok(FileFetchResult::NotModified { etag: Some(etag.to_owned()) });
                }
                UNCHANGED_DOWNLOADS.fetch_add(1, Ordering::SeqCst);
                Ok(FileFetchResult::Modified { bytes: unchanged_png().to_vec(), etag: Some(etag.to_owned()) })
            }
            _ => Err("not in story".into()),
        }),
        Arc::new(|_: &str| Err("offline".into())),
    );
}

fn setup(s: &mut App) {
    crate::stories::scenes::open_scene(s);
    s.finish_stream();
    install_fetch(s);
    let session = sid(s);
    if let Some(t) = s.transcripts.get_mut(&session) {
        t.messages.clear();
        t.messages.push(Message::Assistant(Assistant {
            id: "msg_zzzzimg_v1".into(),
            completed: Some(1),
            parts: vec![Part::Text {
                text: format!(
                    "Initial chart saved to `{CHART_PATH}` alongside `{UNCHANGED_PATH}`:

![Weekly limit resets]({CHART_PATH})

![Unchanged reference]({UNCHANGED_PATH})
"
                ),
            }],
            ..Default::default()
        }));
    }
}

fn apply_update(s: &mut App, tx: &mut Play<App>) {
    let session = sid(s);
    let dir = s.session(&session).map(|i| i.directory.clone()).unwrap_or_default();
    let variant = *s.fixture_run.variant;

    // Variant 3 ("Held 304"): demote decoded pixels to Held via rest(), then invalidate via a
    // user `!cmd` shell event without changing bytes; both images must revalidate with 304 and
    // keep showing their pixels with zero blank frames.
    if variant == 3 {
        s.composer_ext.attach.markdown.rest();
        emit(
            s,
            "session.shell.ended",
            json!({
                "sessionID": session,
                "shell": { "id": "sh_zzzzimg", "status": "exited" },
                "output": "ok",
                "eventLocation": { "directory": dir },
            }),
            tx,
        );
        return;
    }

    // Variant 4 ("Off-screen reload"): overwrite V1 -> V2 and trigger reload while visible, then
    // immediately push filler replies below so V1 scrolls off-screen before the slow V2 fetch
    // lands; `Promoting` must still settle back to one decoded picture per slot off-screen.
    if variant == 4 {
        UPDATED.store(true, Ordering::SeqCst);
        emit(
            s,
            "filesystem.changed",
            json!({
                "file": format!("{dir}/{CHART_PATH}"),
                "event": "change",
                "eventLocation": { "directory": dir },
            }),
            tx,
        );
        tx.after(0.03, |s, tx| {
            let session = sid(s);
            if let Some(t) = s.transcripts.get_mut(&session) {
                for i in 0..16 {
                    t.messages.push(Message::Assistant(Assistant {
                        id: format!("msg_zzzzimg_pad_{i:02}"),
                        completed: Some(10 + i),
                        parts: vec![Part::Text {
                            text: format!("Filler reply {i} pushing the initial inline image off-screen while its V2 reload completes.

Second paragraph to ensure the scrollport leaves the first message far above the viewport."),
                        }],
                        ..Default::default()
                    }));
                }
            }
            tx.scroll_to_bottom(format!("scroll-{session}"));
        });
        return;
    }

    UPDATED.store(true, Ordering::SeqCst);
    if let Some(t) = s.transcripts.get_mut(&session)
        && !t.messages.iter().any(|m| m.id() == "msg_zzzzimg_v2")
    {
        t.messages.push(Message::Assistant(Assistant {
            id: "msg_zzzzimg_v2".into(),
            completed: Some(2),
            parts: vec![
                Part::Tool {
                    id: "call_zzzzimg_read".into(),
                    name: "read".into(),
                    status: ToolStatus::Completed,
                    title: CHART_PATH.into(),
                    input: json!({ "filePath": format!("{dir}/{CHART_PATH}") }),
                    files: tool_v2_attachments(),
                    metadata: json!({}),
                },
                Part::Text {
                    text: format!(
                        "Updated in place (`{CHART_PATH}`):

![Weekly limit resets]({CHART_PATH})
"
                    ),
                },
            ],
            ..Default::default()
        }));
    }

    match variant {
        0 => {
            emit(
                s,
                "filesystem.changed",
                json!({
                    "file": format!("{dir}/{CHART_PATH}"),
                    "event": "change",
                    "eventLocation": { "directory": dir },
                }),
                tx,
            );
        }
        1 => {
            emit(
                s,
                "session.tool.called",
                json!({
                    "sessionID": session,
                    "assistantMessageID": "msg_zzzzimg_v2",
                    "id": "call_zzzzimg_bash",
                    "name": "bash",
                    "input": { "command": "node render.js" },
                }),
                tx,
            );
            emit(
                s,
                "session.tool.success",
                json!({
                    "sessionID": session,
                    "assistantMessageID": "msg_zzzzimg_v2",
                    "id": "call_zzzzimg_bash",
                    "content": [{ "type": "text", "text": "rendered" }],
                    "metadata": {},
                    "executed": true,
                }),
                tx,
            );
            emit(
                s,
                "session.step.ended",
                json!({
                    "sessionID": session,
                    "assistantMessageID": "msg_zzzzimg_v2",
                    "finish": "stop",
                    "cost": 0.0,
                    "tokens": { "input": 1, "output": 1, "reasoning": 0, "cache": { "read": 0, "write": 0 } },
                }),
                tx,
            );
        }
        _ => {
            s.open(OTHER_SESSION, tx);
            s.open(&session, tx);
        }
    }
}

fn view_tool_thumb(s: &mut App, tx: &mut Play<App>) {
    crate::attachments::view_image(s, "tool-images-call_zzzzimg_read", &tool_v2_attachments(), 0, tx);
}

fn open(s: &mut App, tx: &mut Play<App>) {
    setup(s);
    tx.after(0.8, apply_update);
}

fn view(s: &App, p: &Pal) -> El {
    let rev = if UPDATED.load(Ordering::SeqCst) { "v2" } else { "v1" };
    let stats = format!(
        "rev={rev} chart_200={} chart_304={} unchanged_200={} unchanged_304={} decoded_pics={}",
        CHART_DOWNLOADS.load(Ordering::SeqCst),
        CHART_304.load(Ordering::SeqCst),
        UNCHANGED_DOWNLOADS.load(Ordering::SeqCst),
        UNCHANGED_304.load(Ordering::SeqCst),
        s.composer_ext.attach.markdown.decoded_pictures(),
    );
    let bar = row()
        .key("fetch-stats")
        .label(stats.clone())
        .w_full()
        .px(12.0)
        .py(6.0)
        .fill(p.layer1)
        .child(text(stats).font(TextStyle::new(11.0, 500.0).lh(14.0)).color(p.muted));
    frame(p, "story-session")
        .w(820.0)
        .max_w(820.0)
        .h_full()
        .max_h(860.0)
        .child(col().w_full().h_full().child(bar).child(el().w_full().grow(1.0).min_h(0.0).child(crate::view::story_session(s, p))))
}

rune_register::register!(crate::stories::STORY_LIST: Story = [
    Story {
        path: "Timeline/Inline image update",
        scene: |s| stage(s, view),
        knobs: &[],
        keys: KEYS,
        variants: VARIANTS,
    },
]);
