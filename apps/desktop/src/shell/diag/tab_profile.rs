//! Opt-in CPU profile of the real numbered-tab shortcut and session-page path.
//! Run with `--profile-tabs --snap unused.png --fixture FILE` in a frame-profile build.

use rune::{Env, Key, KeyEvent, Mods, Runtime};
use std::time::Instant;

use crate::App;

pub(crate) use session_view::profile::scope;

pub(crate) fn run() {
    assert!(crate::arg("--fixture").is_some(), "--profile-tabs requires --fixture (give --snap its own filename)");
    let spec = crate::spec(App::new);
    let text = rune::text::TextSystem::for_window(spec.fonts, spec.families);
    let mut rt = Runtime::with_text((spec.init)(), spec.view, (1280.0, 820.0), Env::new(true, 2.0), text);
    if crate::flag("--profile-readable") { rt.state.settings.readability = Some(true); }
    if crate::flag("--profile-flat-calls") { rt.state.settings.new_code_mode_timeline = Some(true); }
    if crate::flag("--profile-smooth") { rt.state.settings.smooth_timeline = Some(true); }
    let count = rt.state.tabs.len();
    assert!(count > 0, "expected at least one tab");
    assert!(rt.state.tabs.iter().all(|tab| rt.state.transcripts.get(&tab.id).is_some_and(|t| !t.messages.is_empty())), "expected a transcript in every tab");
    rt.poll = spec.poll;
    rt.on_key = spec.on_key;
    if crate::flag("--profile-plugins") {
        crate::tick::setup(&mut rt.state, std::sync::Arc::new(|| {}));
    }
    println!("{}", serde_json::json!({ "phase": "workload", "sessions": rt.state.sessions.len(),
        "projects": rt.state.projects.len(), "plugins": rt.state.plugins.list.len(),
        "worktrees": rt.state.projects.iter().map(|p| opencode_kit::model::project_sandboxes(&p.id).len()).sum::<usize>(),
        "usage_events": crate::flag("--profile-events") }));
    // Exercise begin_open/poll_open with an in-process page lane. All transcripts
    // are hydrated by the fixture; no real server, filesystem writes or network reads.
    let cached = rt.state.tabs.iter().map(|tab| std::sync::Arc::new(crate::session_pages::Page {
        explicit_open: true,
        key: rt.state.page_key(&tab.id), messages: vec![], cursor: None, stubs: vec![],
        asked: 0, history: false, read_of: Default::default(), images: vec![], bytes: 0, read: Default::default(),
    })).collect::<Vec<_>>();
    let (pool, _sender) = crate::session_pages::Pages::fixture(cached);
    rt.state.pages.set(pool);
    for tab in rt.state.tabs.iter() { rt.state.pages.sync.server_read(&tab.id); }
    sample(&mut rt, "first", None);
    for _ in 0..8 { rt.frame(1.0 / 60.0); }
    for round in 0..crate::arg("--profile-rounds").and_then(|s| s.parse().ok()).unwrap_or(9) {
        for tab in 0..count {
            sample(&mut rt, if round == 0 { "cold" } else { "warm" }, Some(tab));
            for _ in 0..8 { rt.frame(1.0 / 60.0); }
        }
    }
    if crate::flag("--profile-hold") {
        for _ in 0..count * 2 { sample(&mut rt, "hold", Some(0)); }
    }
    if crate::arg("--profile-burst").is_some() {
        for _ in 0..16 { sample(&mut rt, "burst", Some(0)); }
    }
    for transcript in rt.state.transcripts.values() {
        let bytes = procwatch::alloc::thread_allocated_bytes().unwrap_or(0);
        let start = Instant::now();
        let encoded = opencode_feature_restore::copies::encode(&transcript.messages);
        println!("{}", serde_json::json!({ "phase": "offline-copy", "elapsed_ms": start.elapsed().as_secs_f64() * 1000.0,
            "alloc_mb": (procwatch::alloc::thread_allocated_bytes().unwrap_or(0) - bytes) as f64 / 1_048_576.0,
            "encoded_bytes": encoded.len() }));
    }
}

fn sample(rt: &mut Runtime<App>, phase: &str, tab: Option<usize>) {
    session_view::profile::take();
    session_view::timeline::timeline_reset_row_builds();
    rune::take_frame_phases();
    rune::take_frame_allocations();
    let allocations = procwatch::alloc::thread_allocations();
    let bytes = procwatch::alloc::thread_allocated_bytes().unwrap_or(0);
    let start = Instant::now();
    let repeat = phase == "hold" || phase == "burst";
    let repeats = if phase == "burst" { crate::arg("--profile-burst").and_then(|v| v.parse::<usize>().ok()).unwrap_or(8).clamp(1, 64) } else { 1 };
    let up = crate::flag("--profile-up");
    let adjacent = crate::flag("--profile-adjacent") || repeat;
    let expected = tab.map(|tab| {
        let index = if adjacent {
            (rt.state.nav_order().iter().position(|id| Some(id.as_str()) == rt.state.nav_current().as_deref())
                .map_or(if up { 0 } else { rt.state.tabs.len() as i64 - 1 }, |at| at as i64)
                + if up { -(repeats as i64) } else { repeats as i64 }).rem_euclid(rt.state.tabs.len() as i64) as usize
        } else { tab };
        rt.state.tabs[index].id.clone()
    });
    if let Some(tab) = tab {
        if crate::flag("--profile-events") {
            let id = rt.state.tabs[tab].id.clone();
            let cost = *rt.state.clock;
            rt.state.later(Box::new(move |app, _| {
                app.apply_event("session.usage.updated", &serde_json::json!({ "sessionID": id, "cost": cost }));
            }));
        }
        if adjacent {
            let event = KeyEvent { key: if up { Key::Up } else { Key::Down }, mods: Mods { alt: true, ..Mods::default() } };
            if repeat { for _ in 0..repeats { rt.repeat_key(event.clone()); } } else { rt.key(event); }
        } else if tab < 9 {
            rt.key(KeyEvent { key: Key::Command(char::from(b'1' + tab as u8)), mods: Mods { cmd: true, ..Mods::default() } });
        } else {
            rt.state.later(Box::new(move |app, tx| app.select_nth(tab, tx)));
        }
    }
    rt.frame(if repeat { 1.0 / 30.0 } else { 1.0 / 60.0 });
    let update_ms = start.elapsed().as_secs_f64() * 1000.0;
    let allocs = procwatch::alloc::thread_allocations() - allocations;
    let alloc_mb = (procwatch::alloc::thread_allocated_bytes().unwrap_or(0) - bytes) as f64 / 1_048_576.0;
    let phases = rune::take_frame_phases();
    let phase_allocations = rune::take_frame_allocations();
    let scopes = session_view::profile::take();
    let requests = rt.state.pages.profile_take_requests();
    let visible = rt.state.painted_session();
    if let Some(expected) = expected {
        assert_eq!(visible.map(|v| v.0), Some(expected.as_str()), "navigation did not show its session");
    }
    println!("{}", serde_json::json!({
        "phase": phase, "tab": tab.map(|t| t + 1), "session": visible.map(|v| v.0), "messages": visible.map(|v| v.1),
        "update_ms": update_ms, "row_builds": session_view::timeline::timeline_row_builds(), "key_events": repeats, "scopes_ms_allocs_bytes": scopes,
        "view_ms": phases[0], "commit_ms": phases[1], "layout_ms": phases[2], "text_ms": phases[3], "paint_ms": phases[4],
        "phase_allocations": phase_allocations,
        "allocs": allocs, "alloc_mb": alloc_mb, "time_to_visible_ms": visible.map(|_| update_ms), "message_reads": requests,
    }));
}
