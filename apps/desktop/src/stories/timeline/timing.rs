//! The storybook's Status timing story (Timeline › Status timing): realistic multi-tool agent
//! turns stressing status-row hysteresis, minimum dwell, ultra-fast speedrun model cadence
//! (150–600 ms alternating Thinking / Working / Waiting for shell cycles), 5-second high-speed
//! streaming cadence, continuous shimmer sweep, smooth "Move to background ⌃B"
//! entrance/exit, and zero-delay urgent approval/completion.
//!
//! Recorded headless with
//! `--playground 'Timeline/Status timing' --fps 120 --video out.mp4 --trace out.jsonl --trace-all`.

use rune::Play;
use serde_json::{Value, json};

use crate::App;
use crate::stories::{Story, Trigger, emit, replay, sid};

const KEYS: &[Trigger] = &[
    replay(open),
    Trigger { key: 'b', label: "Move to background (⌃B)", run: |s, tx| { s.move_to_background(tx); } },
];

const VARIANTS: &[(&str, usize)] = &[
    ("Multi-tool turn", 0),
    ("Ultra-fast speedrun", 1),
    ("Detailed preset", 2),
    ("Background hint", 3),
    ("Fast 5s fix turn", 4),
];

const PROMPT: &str = "msg_zzzztiming_u";
const PERM_ID: &str = "per_zzzztiming_1";
const STEPS: [&str; 7] = [
    "msg_zzzztiming_a1",
    "msg_zzzztiming_a2",
    "msg_zzzztiming_a3",
    "msg_zzzztiming_a4",
    "msg_zzzztiming_a5",
    "msg_zzzztiming_a6",
    "msg_zzzztiming_a7",
];

type Ev = (f64, &'static str, Value);

fn on(step: &str, more: Value) -> Value {
    let mut d = json!({ "assistantMessageID": step });
    if let (Some(dst), Some(src)) = (d.as_object_mut(), more.as_object()) {
        dst.extend(src.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    d
}

fn step_start(v: &mut Vec<Ev>, step: &str, at: f64) {
    v.push((
        at,
        "session.step.started",
        on(step, json!({ "agent": "build", "model": { "id": "model", "providerID": "provider" } })),
    ));
}

fn step_end(v: &mut Vec<Ev>, step: &str, at: f64, finish: &str) {
    v.push((at, "session.step.ended", on(step, json!({ "finish": finish }))));
}

fn shell_call(v: &mut Vec<Ev>, step: &str, id: &str, cmd: &str, input_at: f64, run_at: f64, done_at: f64) {
    let tool = json!({ "id": id, "name": "shell", "input": { "command": cmd } });
    v.push((input_at, "session.tool.input.started", on(step, tool.clone())));
    v.push((run_at, "session.tool.called", on(step, tool.clone())));
    v.push((done_at, "session.tool.success", on(step, tool)));
}

fn quick_tool(v: &mut Vec<Ev>, step: &str, id: &str, name: &str, input: Value, at: f64, dur: f64) {
    let tool = json!({ "id": id, "name": name, "input": input });
    v.push((at, "session.tool.input.started", on(step, tool.clone())));
    v.push((at + 0.03, "session.tool.called", on(step, tool.clone())));
    v.push((at + dur, "session.tool.success", on(step, tool)));
}

fn thought_span(v: &mut Vec<Ev>, step: &str, ordinal: usize, body: &str, start_at: f64, end_at: f64) {
    v.push((start_at, "session.reasoning.started", on(step, json!({ "ordinal": ordinal }))));
    v.push((start_at + 0.03, "session.reasoning.delta", on(step, json!({ "ordinal": ordinal, "delta": body }))));
    v.push((end_at, "session.reasoning.ended", on(step, json!({ "ordinal": ordinal }))));
}

fn multi_tool_events(id: &str) -> Vec<Ev> {
    let mut v = vec![(0.00, "session.execution.started", on(STEPS[0], json!({})))];
    step_start(&mut v, STEPS[0], 0.04);

    // 1. Calm initial Thinking (840 ms) -> establishes "Thinking Checking status row timing".
    thought_span(
        &mut v,
        STEPS[0],
        0,
        "**Checking status row timing**\n\nInspecting fast shell calls and background hint motion.",
        0.14,
        0.98,
    );

    // 2. Fast 250 ms shell call (50 ms input stream + 250 ms command).
    shell_call(&mut v, STEPS[0], "call_zzzztiming_1", "git status -sb", 1.00, 1.05, 1.30);
    step_end(&mut v, STEPS[0], 1.31, "tool-calls");

    // 3. Brief 200 ms Thinking in step 2.
    step_start(&mut v, STEPS[1], 1.34);
    thought_span(&mut v, STEPS[1], 0, "**Scanning working tree**\n\nChecking module line counts.", 1.36, 1.56);

    // 4. Fast 180 ms shell call (90 ms input stream + 180 ms command).
    shell_call(&mut v, STEPS[1], "call_zzzztiming_2", "wc -l crates/session-view/src/working.rs", 1.58, 1.67, 1.85);
    step_end(&mut v, STEPS[1], 1.86, "tool-calls");

    // 5. 300 ms Working gap -> long 2.5 s blocking shell call (Waiting for shell + Move to background ⌃B).
    step_start(&mut v, STEPS[2], 1.89);
    shell_call(&mut v, STEPS[2], "call_zzzztiming_3", "cargo check -p session-view", 2.19, 2.22, 4.72);
    step_end(&mut v, STEPS[2], 4.74, "tool-calls");

    // 6. Thinking -> urgent Waiting for approval (zero debounce!).
    step_start(&mut v, STEPS[3], 4.78);
    thought_span(&mut v, STEPS[3], 0, "**Cleaning temporary captures**\n\nRequesting approval first.", 4.90, 5.52);
    let perm_tool = json!({ "id": "call_zzzztiming_4", "name": "shell", "input": { "command": "rm -rf target/tmp-captures" } });
    v.push((5.54, "session.tool.called", on(STEPS[3], perm_tool.clone())));
    v.push((
        5.56,
        "permission.asked",
        json!({
            "id": PERM_ID,
            "sessionID": id,
            "action": "bash",
            "resources": ["rm -rf target/tmp-captures"],
            "save": ["rm -rf target/tmp-captures"]
        }),
    ));
    v.push((6.46, "permission.replied", json!({ "requestID": PERM_ID, "sessionID": id })));
    v.push((6.56, "session.tool.success", on(STEPS[3], perm_tool)));
    step_end(&mut v, STEPS[3], 6.58, "tool-calls");

    // 7. Streamed reply -> immediate Working -> Copy handoff.
    step_start(&mut v, STEPS[4], 6.62);
    let reply = "Held calm across brief shell blips, promoted cleanly for the long check, surfaced approval right away, and handed off to Copy.";
    v.push((6.68, "session.text.started", on(STEPS[4], json!({ "ordinal": 0 }))));
    let mut t = 6.72;
    for word in reply.split_inclusive(' ') {
        v.push((t, "session.text.delta", on(STEPS[4], json!({ "ordinal": 0, "delta": word }))));
        t += 0.03;
    }
    v.push((t + 0.02, "session.text.ended", on(STEPS[4], json!({ "ordinal": 0, "text": reply }))));
    step_end(&mut v, STEPS[4], t + 0.05, "stop");
    v.push((t + 0.05, "session.execution.succeeded", json!({})));
    v
}

/// Ultra-fast speedrun cadence: rapid 150–600 ms alternating `Thinking` / `Working` / `Waiting for shell`
/// cycles across five high-speed steps, followed by a genuine 1.9 s blocking build, an immediate
/// permission request, and turn completion.
fn speedrun_events(id: &str) -> Vec<Ev> {
    let mut v = vec![(0.00, "session.execution.started", on(STEPS[0], json!({})))];
    step_start(&mut v, STEPS[0], 0.03);

    // Step 0: 580 ms Thinking -> 180 ms read (Working) -> 260 ms fast shell -> 320 ms TTFT Working.
    thought_span(&mut v, STEPS[0], 0, "**Mapping render passes**\n\nScanning shader pipeline layout.", 0.10, 0.68);
    quick_tool(&mut v, STEPS[0], "call_zzzzsr_r1", "read", json!({ "filePath": "src/pipeline.rs" }), 0.69, 0.17);
    shell_call(&mut v, STEPS[0], "call_zzzzsr_s1", "cargo check --lib", 0.87, 0.91, 1.17);
    step_end(&mut v, STEPS[0], 1.18, "tool-calls");

    // Step 1: 310 ms Working TTFT -> 480 ms Thinking -> 160 ms edit (Working) -> 220 ms fast shell.
    step_start(&mut v, STEPS[1], 1.20);
    thought_span(&mut v, STEPS[1], 0, "**Checking buffer alignment**\n\nPatching uniform stride.", 1.51, 1.99);
    quick_tool(&mut v, STEPS[1], "call_zzzzsr_e1", "edit", json!({ "filePath": "src/pipeline.rs" }), 2.00, 0.16);
    shell_call(&mut v, STEPS[1], "call_zzzzsr_s2", "git diff --stat", 2.17, 2.21, 2.43);
    step_end(&mut v, STEPS[1], 2.44, "tool-calls");

    // Step 2: 360 ms Working TTFT -> 460 ms Thinking -> 290 ms fast shell.
    step_start(&mut v, STEPS[2], 2.46);
    thought_span(&mut v, STEPS[2], 0, "**Verifying shader bindings**\n\nChecking uniform slots.", 2.82, 3.28);
    shell_call(&mut v, STEPS[2], "call_zzzzsr_s3", "rg -n uniform_bind src/", 3.29, 3.34, 3.63);
    step_end(&mut v, STEPS[2], 3.64, "tool-calls");

    // Step 3: 520 ms Working (TTFT + read + edit) -> 440 ms Thinking -> 250 ms fast shell.
    step_start(&mut v, STEPS[3], 3.66);
    quick_tool(&mut v, STEPS[3], "call_zzzzsr_r2", "read", json!({ "filePath": "src/frame_pass.rs" }), 3.92, 0.12);
    quick_tool(&mut v, STEPS[3], "call_zzzzsr_e2", "edit", json!({ "filePath": "src/frame_pass.rs" }), 4.05, 0.13);
    thought_span(&mut v, STEPS[3], 0, "**Benchmarking frame pass**\n\nRunning release benchmark.", 4.19, 4.63);
    shell_call(&mut v, STEPS[3], "call_zzzzsr_s4", "ls -la benches/", 4.64, 4.68, 4.93);
    step_end(&mut v, STEPS[3], 4.94, "tool-calls");

    // Step 4: 260 ms Working TTFT -> genuine 1.9 s blocking benchmark shell (promotes to Waiting for shell + Move to background ⌃B).
    step_start(&mut v, STEPS[4], 4.96);
    shell_call(&mut v, STEPS[4], "call_zzzzsr_s5", "cargo bench --bench frame_pass", 5.20, 5.24, 7.14);
    step_end(&mut v, STEPS[4], 7.16, "tool-calls");

    // Step 5: 380 ms Working gap -> urgent Waiting for approval (0 ms immediate!).
    step_start(&mut v, STEPS[5], 7.18);
    let perm_tool = json!({ "id": "call_zzzzsr_s6", "name": "shell", "input": { "command": "rm -rf target/bench-tmp" } });
    v.push((7.54, "session.tool.called", on(STEPS[5], perm_tool.clone())));
    v.push((
        7.56,
        "permission.asked",
        json!({
            "id": PERM_ID,
            "sessionID": id,
            "action": "bash",
            "resources": ["rm -rf target/bench-tmp"],
            "save": ["rm -rf target/bench-tmp"]
        }),
    ));
    v.push((8.26, "permission.replied", json!({ "requestID": PERM_ID, "sessionID": id })));
    v.push((8.34, "session.tool.success", on(STEPS[5], perm_tool)));
    step_end(&mut v, STEPS[5], 8.36, "tool-calls");

    // Step 6: Fast reply -> immediate Copy handoff.
    step_start(&mut v, STEPS[6], 8.38);
    let reply = "Zero-copy render pass verified at 120 fps with zero status-row thrash.";
    v.push((8.42, "session.text.started", on(STEPS[6], json!({ "ordinal": 0 }))));
    let mut t = 8.45;
    for word in reply.split_inclusive(' ') {
        v.push((t, "session.text.delta", on(STEPS[6], json!({ "ordinal": 0, "delta": word }))));
        t += 0.025;
    }
    v.push((t + 0.02, "session.text.ended", on(STEPS[6], json!({ "ordinal": 0, "text": reply }))));
    step_end(&mut v, STEPS[6], t + 0.04, "stop");
    v.push((t + 0.04, "session.execution.succeeded", json!({})));
    v
}

fn background_hint_events() -> Vec<Ev> {
    let mut v = vec![(0.00, "session.execution.started", on(STEPS[0], json!({})))];
    step_start(&mut v, STEPS[0], 0.04);
    shell_call(&mut v, STEPS[0], "call_zzzztiming_bg", "cargo check --workspace", 0.25, 0.28, 3.10);
    step_end(&mut v, STEPS[0], 3.12, "tool-calls");
    step_start(&mut v, STEPS[1], 3.16);
    let reply = "Workspace check finished cleanly.";
    v.push((3.22, "session.text.started", on(STEPS[1], json!({ "ordinal": 0 }))));
    v.push((3.26, "session.text.delta", on(STEPS[1], json!({ "ordinal": 0, "delta": reply }))));
    v.push((3.36, "session.text.ended", on(STEPS[1], json!({ "ordinal": 0, "text": reply }))));
    step_end(&mut v, STEPS[1], 3.40, "stop");
    v.push((3.40, "session.execution.succeeded", json!({})));
    v
}

fn push_fast_prose(v: &mut Vec<Ev>, step: &str, body: &str, start_at: f64, step_dt: f64) -> f64 {
    v.push((start_at, "session.text.started", on(step, json!({ "ordinal": 0 }))));
    let mut t = start_at + 0.015;
    for chunk in body.split_inclusive(' ') {
        v.push((t, "session.text.delta", on(step, json!({ "ordinal": 0, "delta": chunk }))));
        t += step_dt;
    }
    v.push((t + 0.01, "session.text.ended", on(step, json!({ "ordinal": 0, "text": body }))));
    t + 0.02
}

/// Reproduces a 5-second high-speed fix turn (~500 tok/s):
/// 1-line intro before 6 rapid reads + test shell, edit + test shell, 1-line confirmation, and a
/// multi-paragraph final reply whose server stream finishes while Adaptive Drip is still climbing,
/// with a lingering workspace external form present in `pending`.
fn fast_fix_events() -> Vec<Ev> {
    let mut v = vec![(0.00, "session.execution.started", on(STEPS[0], json!({})))];
    step_start(&mut v, STEPS[0], 0.02);
    let t0 = push_fast_prose(&mut v, STEPS[0], "I'll take a look at the project.", 0.05, 0.012);
    let files = [
        "demo-bug/package.json",
        "demo-bug/tsconfig.json",
        "demo-bug/src/index.ts",
        "demo-bug/src/duration.ts",
        "demo-bug/src/format.ts",
        "demo-bug/src/duration.spec.ts",
    ];
    let mut t = t0 + 0.01;
    for (i, fp) in files.iter().enumerate() {
        quick_tool(&mut v, STEPS[0], &format!("call_zzzzds_r{i}"), "read", json!({ "filePath": fp }), t, 0.065);
        t += 0.07;
    }
    shell_call(&mut v, STEPS[0], "call_zzzzds_s1", "bun test", t, t + 0.025, t + 0.24);
    t += 0.255;
    step_end(&mut v, STEPS[0], t, "tool-calls");

    t += 0.025;
    step_start(&mut v, STEPS[1], t);
    t = push_fast_prose(
        &mut v,
        STEPS[1],
        "The parser only accepts a single number+unit pair, but the spec expects compound forms like `1h30m`. Fixing it:",
        t + 0.02,
        0.010,
    );
    quick_tool(&mut v, STEPS[1], "call_zzzzds_e1", "edit", json!({ "filePath": "demo-bug/src/duration.ts" }), t + 0.01, 0.09);
    t += 0.11;
    shell_call(&mut v, STEPS[1], "call_zzzzds_s2", "bun test", t, t + 0.025, t + 0.22);
    t += 0.235;
    step_end(&mut v, STEPS[1], t, "tool-calls");

    t += 0.025;
    step_start(&mut v, STEPS[2], t);
    t = push_fast_prose(&mut v, STEPS[2], "Both checks pass now.", t + 0.02, 0.012);
    step_end(&mut v, STEPS[2], t + 0.01, "tool-calls");

    t += 0.03;
    step_start(&mut v, STEPS[3], t);
    let final_reply = concat!(
        "The bug (`demo-bug/src/duration.ts`): `parseDuration` matched the input against `^(\\d+)([hms])$`, ",
        "which only allows one number+unit pair, so `\"1h30m\"` and `\"1h2m3s\"` fell into the `Invalid duration` throw.\n\n",
        "**The fix:** validate the whole string with `^(\\d+[hms])+$`, then sum every `(\\d+)([hms])` group. ",
        "Single units (`45s`, `2h`) still work, and trailing junk like `1hx30m` or empty input is still rejected with the same error."
    );
    t = push_fast_prose(&mut v, STEPS[3], final_reply, t + 0.02, 0.008);
    step_end(&mut v, STEPS[3], t + 0.015, "stop");
    v.push((t + 0.015, "session.execution.succeeded", json!({})));
    v
}

fn open(s: &mut App, tx: &mut Play<App>) {
    s.finish_stream();
    let variant = *s.fixture_run.variant;
    s.settings.auto_accept = false;
    s.settings.timeline_detail = if variant == 2 {
        session_view::detail::PRESETS[1].2
    } else {
        session_view::detail::Detail::default()
    };
    let id = sid(s);
    s.pending.retain(|p| p.id() != "frm_zzzzglobal_ext");
    if variant == 4 {
        let dir = s.session(&id).map(|i| i.directory.to_string()).unwrap_or_default();
        if let Some(form) = opencode_kit::model::parse_form(&json!({
            "id": "frm_zzzzglobal_ext",
            "sessionID": "global",
            "directory": dir,
            "title": "External MCP auth",
            "state": { "status": "pending" },
            "fields": [{ "key": "oauth", "type": "external", "title": "Connect" }]
        })) {
            s.add_pending(form);
        }
    }
    s.running.insert(id.clone());
    let prompt_text = if variant == 4 {
        "here's a failing check in demo-bug - can you find and fix it?"
    } else {
        "Audit the status row timing across high-speed tool loops, a blocking build, and an approval check."
    };
    emit(
        s,
        "session.prompted",
        json!({
            "messageID": PROMPT,
            "text": prompt_text
        }),
        tx,
    );
    let at = *s.clock + 0.2;
    let evs = match variant {
        1 => speedrun_events(&id),
        3 => background_hint_events(),
        4 => fast_fix_events(),
        _ => multi_tool_events(&id),
    };
    for (t, ty, mut d) in evs {
        if d.get("sessionID").is_none() {
            d["sessionID"] = id.clone().into();
        }
        s.schedule(at + t, ty, d);
    }
    s.wake_at_playback();
}

rune_register::register!(crate::stories::STORY_LIST: Story = [
    Story::session("Timeline/Status timing", KEYS).variants(VARIANTS),
]);