#!/usr/bin/env node
// Synthetic workload generator, JSONL analyzer, and budget checker for streaming frame cost.
// Usage:
//   node perf/streaming-workload.mjs generate <dir> [--platform darwin|linux|win32]
//   node perf/streaming-workload.mjs summarize <runs-dir> [--warmup 1] [--steady-from 40] [--gate] [--budgets perf/budgets.json]
//                                             [--budget-update-p95-ms N] [--budget-allocs-p95 N] [--budget-alloc-mb-p95 N]

import { mkdirSync, readdirSync, readFileSync, writeFileSync, existsSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const NOW_MS = 1792659400000;
const ROOT_SID = "ses_bench_root_000000000000";
const TAB2_SID = "ses_bench_r_0001_0000000000";
const BG_SIDS = [
  "ses_bench_r_0002_0000000000",
  "ses_bench_r_0005_0000000000",
  "ses_bench_r_0009_0000000000",
  "ses_bench_r_0014_0000000000",
];
const SUB_COUNT = 6;
const SUB_SIDS = Array.from({ length: SUB_COUNT }, (_, i) =>
  `ses_bench_sub_${String(i + 1).padStart(2, "0")}_0000000000`
);

const LONG_PROMPT_TEXT = Array.from(
  { length: 20 },
  (_, i) =>
    `Line ${String(i + 1).padStart(2, "0")}: Verify streaming frame cost across multi-agent sessions, tool groups, edit diffs, and sidebar state.`
).join("\n");

const RUST_SNIPPET = [
  "```rust\n",
  "pub fn reconcile_window(prev: &[Span], next: &[Entry], dirty_from: usize) -> Patch {\n",
  "    let keep = prev.partition_point(|span| span.end <= dirty_from);\n",
  "    let mut out = Patch::with_prefix(keep);\n",
  "    for (idx, entry) in next[prev.get(keep.wrapping_sub(1)).map_or(0, |s| s.end)..].iter().enumerate() {\n",
  "        out.push(fold_entry(idx, entry));\n",
  "    }\n",
  "    out\n",
  "}\n",
  "```\n",
].join("");

const TS_SNIPPET = [
  "```ts\n",
  "export async function fanOutChecks(targets: readonly string[]) {\n",
  "  const settled = await Promise.allSettled(targets.map((t) => runProbe(t, { timeoutMs: 2500 })));\n",
  "  return settled.flatMap((r, i) => (r.status === 'fulfilled' ? [{ target: targets[i], ...r.value }] : []));\n",
  "}\n",
  "```\n",
].join("");

const MERMAID_SNIPPET = [
  "```mermaid\n",
  "flowchart LR\n",
  "  SSE[Stream Hub] --> Shared[Transcript Store]\n",
  "  Shared --> Proj[Turn Projection]\n",
  "  Shared --> Capsule[Subagent Capsule]\n",
  "  Proj --> VList[Virtual Timeline]\n",
  "  Capsule --> Shelf[Activity Shelf]\n",
  "```\n",
].join("");

const TABLE_SNIPPET = [
  "| Stage | Calls | Payload | Cached |\n",
  "|---|---:|---:|---|\n",
  "| Ingest | 42 | 128 KB | partial |\n",
  "| Derive | 6 | 64 KB | prefix |\n",
  "| Commit | 1 | 12 KB | keyed |\n",
].join("");

const FILE_PAYLOAD =
  "// synthetic module body for realistic Code Mode payload sizing\npub fn step(x: u64) -> u64 { x.wrapping_mul(6364136223846793005).wrapping_add(1) }\n".repeat(
    18
  );

function makeExecuteCall(id, fanOut, seed) {
  const count = fanOut ? 36 : 4;
  const toolCalls = [];
  for (let k = 0; k < count; k++) {
    const mod = (seed + k) % 4;
    if (mod === 0) {
      toolCalls.push({
        tool: "read",
        status: "completed",
        input: { path: `crates/engine/src/part_${(seed + k) % 80}.rs` },
      });
    } else if (mod === 1) {
      toolCalls.push({
        tool: "grep",
        status: "completed",
        input: { pattern: `reconcile_${(seed + k) % 30}`, path: "crates/" },
      });
    } else if (mod === 2) {
      toolCalls.push({
        tool: "shell",
        status: "completed",
        input: { command: `cargo check -p crate_${(seed + k) % 12}` },
      });
    } else {
      toolCalls.push({
        tool: "write",
        status: "completed",
        input: {
          path: `crates/engine/src/gen_${(seed + k) % 80}.rs`,
          content: fanOut ? FILE_PAYLOAD : "// short write\n",
        },
      });
    }
  }
  return {
    type: "tool",
    id,
    name: "execute",
    time: { created: NOW_MS - 600_000 + seed * 10, completed: NOW_MS - 599_900 + seed * 10 },
    state: {
      status: "completed",
      input: {
        code: `const out = await Promise.allSettled([tools.read({ path: "crates/engine/src/part_${seed % 80}.rs" })]); return out.length;`,
      },
      content: `Completed ${count} tool calls.`,
      metadata: { toolCalls },
    },
  };
}

function makeSimpleTool(id, kind, seed) {
  const map = {
    shell: { command: `git log -n 5 --oneline crates/mod_${seed % 40}` },
    read: { filePath: `/Users/demo/workspace/repo_00/src/view_${seed % 60}.rs` },
    edit: {
      filePath: `/Users/demo/workspace/repo_00/src/view_${seed % 60}.rs`,
      oldString: "let stale = 0;",
      newString: "let cached = true;",
    },
    grep: { pattern: `RenderPass_${seed % 25}` },
  };
  return {
    type: "tool",
    id,
    name: kind,
    time: { created: NOW_MS - 600_000 + seed * 10, completed: NOW_MS - 599_950 + seed * 10 },
    state: {
      status: "completed",
      input: map[kind],
      content: "ok",
      metadata: {},
    },
  };
}

function makeAnsweredQuestionTool(id, createdMs) {
  return {
    type: "tool",
    id,
    name: "question",
    time: { created: createdMs, completed: createdMs + 120 },
    state: {
      status: "completed",
      input: {
        questions: [
          {
            question: "Scope invalidation stamps per loaded session?",
            header: "Cache scope",
          },
        ],
      },
      content: "Answered",
      metadata: {
        answers: [["Yes, 16-entry ring per loaded transcript"]],
      },
    },
  };
}

function makeSubagentSpawnTool(id, childSid, desc, createdMs) {
  return {
    type: "tool",
    id,
    name: "subagent",
    time: { created: createdMs, completed: createdMs + 50 },
    state: {
      status: "completed",
      input: {
        agent: "general",
        description: desc,
        prompt: `Investigate ${desc} and report concrete findings.`,
        background: true,
      },
      content: `Launched background subagent ${childSid}`,
      metadata: {
        sessionID: childSid,
        status: "running",
      },
    },
  };
}

function makeSubagentNotice(id, childSid, desc, createdMs) {
  return {
    id,
    type: "synthetic",
    description: desc,
    text: `<background-result kind="subagent" sessionID="${childSid}" state="completed" description="${desc}">Completed ${desc}: verified invariants and recorded metrics.</background-result>`,
    time: { created: createdMs },
    metadata: {
      source: "subagent",
      state: "completed",
      agent: "general",
      childID: childSid,
    },
  };
}

export function generateFixture() {
  const projects = [];
  for (let p = 0; p < 60; p++) {
    const pid = `proj_bench_${String(p).padStart(2, "0")}`;
    projects.push({
      id: pid,
      name: `service-${String(p).padStart(2, "0")}`,
      worktree: `/Users/demo/workspace/repo_${String(p).padStart(2, "0")}`,
      vcs: "git",
      time: {
        created: NOW_MS - 86_400_000 * 10 + p * 1000,
        updated: NOW_MS - p * 45_000,
      },
    });
  }

  const sessions = [];
  sessions.push({
    id: ROOT_SID,
    projectID: "proj_bench_00",
    title: "Streaming frame-cost audit across multi-agent workspace",
    location: { directory: "/Users/demo/workspace/repo_00" },
    agent: "build",
    model: { providerID: "anthropic", id: "claude-opus-4-6", variant: "high" },
    cost: 18.42,
    time: {
      created: NOW_MS - 7_200_000,
      updated: NOW_MS - 100,
      busy: NOW_MS - 3_600_000,
      viewed: NOW_MS - 50,
    },
  });

  // 599 additional root sessions across 60 projects (total 600 roots + 906 children = 1,506 sessions)
  for (let i = 1; i < 600; i++) {
    const p = i % 60;
    const pid = `proj_bench_${String(p).padStart(2, "0")}`;
    const dir = `/Users/demo/workspace/repo_${String(p).padStart(2, "0")}`;
    const sid = `ses_bench_r_${String(i).padStart(4, "0")}_0000000000`;
    const isBgRunning = BG_SIDS.includes(sid);
    sessions.push({
      id: sid,
      projectID: pid,
      title: `Workspace task #${i}: refine layout & caching`,
      location: { directory: dir },
      agent: "build",
      model: { providerID: "anthropic", id: "claude-sonnet-4-5" },
      cost: 0.45,
      time: {
        created: NOW_MS - 86_400_000 * 3 - i * 60_000,
        updated: i === 1 ? NOW_MS - 120 : isBgRunning ? NOW_MS - 500 : NOW_MS - i * 15_000,
        ...(isBgRunning ? { busy: NOW_MS - 30_000 } : { idle: NOW_MS - i * 15_000 }),
      },
    });
  }

  // 900 historical completed child subagent sessions under ROOT_SID
  for (let c = 0; c < 900; c++) {
    const created = NOW_MS - 7_000_000 + c * 5000;
    sessions.push({
      id: `ses_bench_hist_sub_${String(c).padStart(4, "0")}`,
      parentID: ROOT_SID,
      projectID: "proj_bench_00",
      title: `Completed scout pass ${c}`,
      location: { directory: "/Users/demo/workspace/repo_00" },
      agent: c % 2 === 0 ? "explore" : "general",
      model: { providerID: "anthropic", id: "claude-sonnet-4-5" },
      cost: 0.08,
      time: {
        created,
        updated: created + 4000,
        idle: created + 4000,
      },
    });
  }

  // 6 active running child subagents under ROOT_SID
  const subLabels = [
    "Profile timeline projection cache",
    "Audit sidebar status invalidation",
    "Check subagent capsule allocation traffic",
    "Inspect markdown & Mermaid incremental parse",
    "Measure Code Mode fan-out folding",
    "Verify browser side-panel frame pacing",
  ];
  for (let s = 0; s < SUB_COUNT; s++) {
    const created = NOW_MS - 45_000 + s * 3000;
    sessions.push({
      id: SUB_SIDS[s],
      parentID: ROOT_SID,
      projectID: "proj_bench_00",
      title: subLabels[s],
      location: { directory: "/Users/demo/workspace/repo_00" },
      agent: s % 2 === 0 ? "general" : "explore",
      model: { providerID: "anthropic", id: "claude-sonnet-4-5" },
      cost: 0.31,
      time: {
        created,
        updated: NOW_MS - 200 + s * 20,
        busy: created,
      },
    });
  }

  const tabs = [ROOT_SID];
  for (let t = 1; t < 32; t++) {
    tabs.push(`ses_bench_r_${String(t).padStart(4, "0")}_0000000000`);
  }

  const running = [ROOT_SID, ...SUB_SIDS, ...BG_SIDS];

  const requests = [
    { sessionID: "ses_bench_r_0004_0000000000", id: "per_bench_01" },
    { sessionID: "ses_bench_r_0011_0000000000", id: "per_bench_02" },
  ];

  // Build ROOT_SID transcript: 150 historical turns + 1 large 1,200-step active orchestrator turn (~2,100 messages)
  const rootMsgs = [];
  let tCursor = NOW_MS - 6_800_000;
  let msgSeq = 1;
  let callSeq = 1;

  for (let turn = 0; turn < 150; turn++) {
    rootMsgs.push({
      id: `msg_bench_${String(msgSeq++).padStart(6, "0")}`,
      type: "user",
      time: { created: (tCursor += 1000) },
      text:
        turn % 10 === 0
          ? LONG_PROMPT_TEXT
          : turn % 5 === 0
            ? `Turn ${turn + 1}: Check why row projection and tool grouping allocate during multi-stream updates.\nInclude a concrete before/after table and snippet.`
            : `Turn ${turn + 1}: Inspect module batch ${turn} and summarize findings.`,
    });

    for (let step = 0; step < 4; step++) {
      const content = [];
      content.push({
        type: "reasoning",
        text: `Evaluating turn ${turn} step ${step}: checking cached span boundaries, row hashes, and virtual viewport windowing.`,
        time: { created: (tCursor += 50), completed: (tCursor += 120) },
      });

      if (step === 0) {
        content.push(makeExecuteCall(`call_bench_${callSeq++}`, turn % 3 === 0, turn * 10 + step));
        content.push(makeSimpleTool(`call_bench_${callSeq++}`, "read", turn * 10 + step));
      } else if (step === 1) {
        content.push(makeSimpleTool(`call_bench_${callSeq++}`, "grep", turn * 10 + step));
        content.push(makeSimpleTool(`call_bench_${callSeq++}`, "edit", turn * 10 + step));
        content.push(makeSimpleTool(`call_bench_${callSeq++}`, "shell", turn * 10 + step));
      } else if (step === 2) {
        content.push(makeExecuteCall(`call_bench_${callSeq++}`, false, turn * 10 + step));
      } else {
        let rich = `### Summary for batch ${turn + 1}\n\nVerified invariant boundaries across the virtualized list and cached spans.\n\n`;
        if (turn % 4 === 0) rich += RUST_SNIPPET + "\n" + TABLE_SNIPPET;
        else if (turn % 4 === 1) rich += MERMAID_SNIPPET + "\n" + TS_SNIPPET;
        else rich += TS_SNIPPET;
        content.push({ type: "text", text: rich });
      }

      rootMsgs.push({
        id: `msg_bench_${String(msgSeq++).padStart(6, "0")}`,
        type: "assistant",
        agent: "build",
        model: { providerID: "anthropic", id: "claude-opus-4-6", variant: "high" },
        cost: 0.04,
        tokens: { input: 24000 + turn * 200, output: 650, reasoning: 180, cache: { read: 22000, write: 400 } },
        time: { created: (tCursor += 40), firstToken: tCursor + 20, completed: (tCursor += 300) },
        content,
      });
    }
  }

  // Final active orchestrator turn: >12-line user prompt + 1,200 assistant steps
  // Steps 1191..1199 place a visible answered Question (`q-*`), Separate Edit card (`p-*`),
  // open `c-*` activity group (`c-call_bench_open_grp`), and all 6 live Subagent rows (`a-*`)
  // directly above the streaming tail in the viewport.
  rootMsgs.push({
    id: `msg_bench_${String(msgSeq++).padStart(6, "0")}`,
    type: "user",
    time: { created: (tCursor += 1000) },
    text: LONG_PROMPT_TEXT,
  });

  for (let step = 0; step < 1200; step++) {
    const content = [];
    if (step < 1191) {
      content.push({
        type: "reasoning",
        text: `Orchestrator step ${step}: coordinating active scouts and verifying incremental suffix folds across separate text blocks.`,
        time: { created: (tCursor += 30), completed: (tCursor += 80) },
      });
    }

    if (step === 1191) {
      // Answered Question row (`q-call_bench_tail_question`) mounted in viewport
      content.push(makeAnsweredQuestionTool("call_bench_tail_question", (tCursor += 40)));
    } else if (step === 1192) {
      // Separate Edit diff card (`p-call_bench_tail_edit` under Detailed preset) mounted in viewport
      content.push(makeSimpleTool("call_bench_tail_edit", "edit", 9901));
    } else if (step === 1193) {
      // Activity group (`c-call_bench_open_grp`) tapped open at setup so an open `c-*` group stays mounted
      content.push(makeSimpleTool("call_bench_open_grp", "read", 9902));
      content.push(makeSimpleTool("call_bench_open_grp_2", "grep", 9903));
      content.push(makeSimpleTool("call_bench_open_grp_3", "read", 9904));
    } else if (step >= 1194) {
      // 6 live Subagent rows (`a-*`) mounted right above the streaming tail
      const subIdx = step - 1194;
      content.push(
        makeSubagentSpawnTool(
          `call_bench_live_sub_${subIdx + 1}`,
          SUB_SIDS[subIdx],
          subLabels[subIdx],
          (tCursor += 40)
        )
      );
    } else if (step % 5 === 0) {
      content.push(makeExecuteCall(`call_bench_${callSeq++}`, step % 10 === 0, 5000 + step));
      content.push({
        type: "text",
        text:
          step % 20 === 0
            ? `Checkpoint ${step}: updated span table.\n\n${MERMAID_SNIPPET}`
            : `Checkpoint ${step}: verified module group ${step / 5}.\n\n${RUST_SNIPPET}`,
      });
    } else if (step % 5 === 1 || step % 5 === 2) {
      content.push(makeSimpleTool(`call_bench_${callSeq++}`, "read", 5000 + step));
      content.push(makeSimpleTool(`call_bench_${callSeq++}`, "shell", 5000 + step));
    } else if (step % 5 === 3) {
      const histSub = `ses_bench_hist_sub_${String(Math.min(899, Math.floor(step / 2))).padStart(4, "0")}`;
      content.push(
        makeSubagentSpawnTool(
          `call_bench_${callSeq++}`,
          histSub,
          `Scout pass ${Math.floor(step / 5)}`,
          (tCursor += 30)
        )
      );
    } else {
      content.push({
        type: "text",
        text: `Folded scout findings from pass ${Math.floor(step / 5)} into the active working plan.\n\n${TABLE_SNIPPET}`,
      });
    }

    rootMsgs.push({
      id: `msg_bench_${String(msgSeq++).padStart(6, "0")}`,
      type: "assistant",
      agent: "build",
      model: { providerID: "anthropic", id: "claude-opus-4-6", variant: "high" },
      cost: 0.03,
      tokens: { input: 68000 + step * 150, output: 520, reasoning: 140, cache: { read: 65000, write: 300 } },
      time: { created: (tCursor += 30), firstToken: tCursor + 15, completed: (tCursor += 150) },
      content,
    });

    if (step % 8 === 4 && step < 1180) {
      const histIdx = Math.min(899, Math.floor(step / 2));
      rootMsgs.push(
        makeSubagentNotice(
          `msg_bench_${String(msgSeq++).padStart(6, "0")}`,
          `ses_bench_hist_sub_${String(histIdx).padStart(4, "0")}`,
          `Scout pass ${Math.floor(step / 8)}`,
          (tCursor += 20)
        )
      );
    }
  }

  const messages = {
    [ROOT_SID]: rootMsgs,
    // Tab #2 holds a >12-line user prompt toggled open during setup so `user-expanded:` is active globally
    [TAB2_SID]: [
      {
        id: "msg_tab2_long",
        type: "user",
        time: { created: NOW_MS - 30_000 },
        text: LONG_PROMPT_TEXT,
      },
      {
        id: "msg_tab2_reply",
        type: "assistant",
        agent: "build",
        model: { providerID: "anthropic", id: "claude-sonnet-4-5" },
        time: { created: NOW_MS - 29_500, completed: NOW_MS - 29_000 },
        content: [{ type: "text", text: "Recorded baseline notes." }],
      },
    ],
  };

  // Initial transcripts for the 6 active subagents + 4 background running root tabs
  for (let s = 0; s < SUB_COUNT; s++) {
    const subSid = SUB_SIDS[s];
    const subMsgs = [
      {
        id: `msg_sub_${s}_000`,
        type: "user",
        time: { created: NOW_MS - 40_000 + s * 1000 },
        text: `Investigate: ${subLabels[s]}`,
      },
    ];
    for (let k = 1; k <= 19; k++) {
      subMsgs.push({
        id: `msg_sub_${s}_${String(k).padStart(3, "0")}`,
        type: "assistant",
        agent: s % 2 === 0 ? "general" : "explore",
        model: { providerID: "anthropic", id: "claude-sonnet-4-5" },
        time: { created: NOW_MS - 39_000 + k * 800, completed: NOW_MS - 38_500 + k * 800 },
        content: [
          {
            type: "reasoning",
            text: `Subagent ${s + 1} step ${k} inspecting paths.`,
            time: { created: NOW_MS - 39_000 + k * 800, completed: NOW_MS - 38_800 + k * 800 },
          },
          makeSimpleTool(`call_sub_${s}_${k}`, k % 2 === 0 ? "read" : "grep", s * 100 + k),
          { type: "text", text: `Checked candidate ${k} for ${subLabels[s]}.` },
        ],
      });
    }
    messages[subSid] = subMsgs;
  }

  for (let b = 0; b < BG_SIDS.length; b++) {
    messages[BG_SIDS[b]] = [
      {
        id: `msg_bg_${b}_000`,
        type: "user",
        time: { created: NOW_MS - 25_000 },
        text: `Background workspace task ${b + 1}`,
      },
    ];
  }

  // Interleaved stream events across 0.62s..8.55s (after the 0.02..0.58s setup window)
  const events = [];
  const push = (t, type, data) => events.push({ t: Number(t.toFixed(4)), type, data });

  const parentSteps = [
    {
      mid: "msg_stream_root_01",
      start: 0.65,
      end: 3.20,
      thought: "Synthesizing live telemetry from all six concurrent subagents and checking turn cache reuse.",
      prose: [
        "### Live Streaming Synthesis (Pass 1)\n\n",
        "While six scouts and four background tabs stream concurrently, we verify that timeline ",
        "row projection reuses unchanged prefixes and only re-folds the active tail:\n\n",
        "```rust\n",
        "fn dirty_tail(changed_from: Option<usize>, len: usize) -> usize {\n",
        "    changed_from.unwrap_or(0).min(len)\n",
        "}\n",
        "```\n\n",
        "Checking shell and Code Mode tool transitions next. ",
      ],
      inboxId: "msg_stream_inbox_01",
      inboxChild: SUB_SIDS[0],
      inboxDesc: subLabels[0],
    },
    {
      mid: "msg_stream_root_02",
      start: 3.35,
      end: 5.95,
      thought: "Mapping the frame update budget across Ingest, Derive, and View regions.",
      prose: [
        "### Frame Budget Flow (Pass 2)\n\n",
        "Here is the live dataflow while subagents and the side browser are active:\n\n",
        "```mermaid\n",
        "sequenceDiagram\n",
        "  participant Hub as Event Stream\n",
        "  participant App as App State\n",
        "  participant View as Session View\n",
        "  Hub->>App: delta (parent + 6 subagents)\n",
        "  App->>View: incremental projection\n",
        "```\n\n",
        "Running verification commands on the active workspace. ",
      ],
      inboxId: "msg_stream_inbox_02",
      inboxChild: SUB_SIDS[1],
      inboxDesc: subLabels[1],
    },
    {
      mid: "msg_stream_root_03",
      start: 6.10,
      end: null,
      thought: "Finalizing per-frame allocation bounds and checking composer responsiveness under load.",
      prose: [
        "### Final Verification Stream (Pass 3)\n\n",
        "All six subagent streams remain active while resizing the sidebar, toggling the ",
        "activity shelf, scrolling through historical Mermaid and Code Mode blocks, and ",
        "typing in the composer. Frame times must stay well inside the 16.67 ms 60 fps budget ",
        "without re-scanning settled transcript history or cloning unchanged JSON payloads ",
        "on every frame.\n\n",
        "| Surface | Status | Budget |\n",
        "|---|---|---|\n",
        "| Timeline | Streaming | < 4.0 ms |\n",
        "| Subagents (6) | Active | O(active) |\n",
      ],
      inboxId: null,
    },
  ];

  push(0.62, "session.execution.started", { sessionID: ROOT_SID, assistantMessageID: parentSteps[0].mid });

  for (let idx = 0; idx < parentSteps.length; idx++) {
    const st = parentSteps[idx];
    let t = st.start;
    push(t, "session.step.started", {
      sessionID: ROOT_SID,
      assistantMessageID: st.mid,
      agent: "build",
      model: { providerID: "anthropic", id: "claude-opus-4-6", variant: "high" },
      started: NOW_MS + Math.round(t * 1000),
    });
    t += 0.04;
    push(t, "session.step.first-token", { sessionID: ROOT_SID, assistantMessageID: st.mid });
    push(t, "session.reasoning.started", { sessionID: ROOT_SID, assistantMessageID: st.mid, ordinal: 0 });
    for (const word of st.thought.split(/(?<=\s)/)) {
      t += 0.03;
      push(t, "session.reasoning.delta", {
        sessionID: ROOT_SID,
        assistantMessageID: st.mid,
        ordinal: 0,
        delta: word,
      });
    }
    t += 0.02;
    push(t, "session.reasoning.ended", { sessionID: ROOT_SID, assistantMessageID: st.mid, ordinal: 0 });

    if (idx < 2) {
      const callId = `call_stream_root_${idx}_exec`;
      const toolBase = {
        id: callId,
        name: "execute",
        input: { code: "return await tools.shell({ command: 'git status -sb' });" },
      };
      t += 0.04;
      push(t, "session.tool.input.started", { sessionID: ROOT_SID, assistantMessageID: st.mid, ...toolBase });
      t += 0.03;
      push(t, "session.tool.called", { sessionID: ROOT_SID, assistantMessageID: st.mid, ...toolBase });
      t += 0.16;
      push(t, "session.tool.success", {
        sessionID: ROOT_SID,
        assistantMessageID: st.mid,
        ...toolBase,
        metadata: {
          toolCalls: [
            { tool: "shell", status: "completed", input: { command: "git status -sb" } },
            { tool: "read", status: "completed", input: { path: "crates/session-view/src/timeline/mod.rs" } },
            { tool: "grep", status: "completed", input: { pattern: "running_subagents" } },
          ],
        },
      });
    }

    t += 0.03;
    push(t, "session.text.started", { sessionID: ROOT_SID, assistantMessageID: st.mid, ordinal: 1 });
    const fullText = st.prose.join("");
    const tokens = fullText.match(/[\s\S]{1,12}/g) || [];
    for (const tok of tokens) {
      t += 0.042;
      if (st.end && t >= st.end - 0.15) break;
      if (t >= 8.54) break;
      push(t, "session.text.delta", {
        sessionID: ROOT_SID,
        assistantMessageID: st.mid,
        ordinal: 1,
        delta: tok,
      });
    }

    if (st.inboxId) {
      push(st.end - 0.55, "session.inbox.enqueued", {
        sessionID: ROOT_SID,
        inboxID: st.inboxId,
        item: {
          type: "synthetic",
          delivery: "steer",
          payload: {
            description: st.inboxDesc,
            metadata: {
              source: "subagent",
              state: "completed",
              agent: "general",
              childID: st.inboxChild,
            },
          },
        },
      });
    }

    if (st.end) {
      push(st.end - 0.05, "session.text.ended", {
        sessionID: ROOT_SID,
        assistantMessageID: st.mid,
        ordinal: 1,
        text: fullText,
      });
      push(st.end, "session.step.ended", {
        sessionID: ROOT_SID,
        assistantMessageID: st.mid,
        finish: "tool-calls",
      });
      push(st.end + 0.01, "session.usage.updated", {
        sessionID: ROOT_SID,
        cost: 18.5 + idx * 0.12,
      });
      if (st.inboxId) {
        push(st.end + 0.02, "session.inbox.delivered", {
          sessionID: ROOT_SID,
          inboxID: st.inboxId,
        });
        push(st.end + 0.03, "session.synthetic", {
          sessionID: ROOT_SID,
          eventID: `evt_${st.inboxId}`,
          description: st.inboxDesc,
          text: `<background-result kind="subagent" sessionID="${st.inboxChild}" state="completed" description="${st.inboxDesc}">Interim checkpoint from ${st.inboxDesc}.</background-result>`,
          metadata: {
            source: "subagent",
            state: "completed",
            agent: "general",
            childID: st.inboxChild,
          },
        });
      }
    }
  }

  // 6 concurrent child subagents streaming every ~90ms so multiple sessions interleave within single 16.7ms frames
  for (let s = 0; s < SUB_COUNT; s++) {
    const subSid = SUB_SIDS[s];
    const mid1 = `msg_stream_sub_${s}_01`;
    const mid2 = `msg_stream_sub_${s}_02`;
    const offset = s * 0.014;

    push(0.61 + offset, "session.execution.started", { sessionID: subSid, assistantMessageID: mid1 });
    push(0.62 + offset, "session.step.started", {
      sessionID: subSid,
      assistantMessageID: mid1,
      agent: s % 2 === 0 ? "general" : "explore",
      model: { providerID: "anthropic", id: "claude-sonnet-4-5" },
    });
    push(0.64 + offset, "session.reasoning.started", { sessionID: subSid, assistantMessageID: mid1, ordinal: 0 });

    for (let t = 0.68 + offset; t < 4.25; t += 0.09) {
      push(t, "session.reasoning.delta", {
        sessionID: subSid,
        assistantMessageID: mid1,
        ordinal: 0,
        delta: `sub-${s + 1} trace @${t.toFixed(2)}s; `,
      });
    }
    push(4.28 + offset, "session.reasoning.ended", { sessionID: subSid, assistantMessageID: mid1, ordinal: 0 });

    const subTool = {
      id: `call_stream_sub_${s}_1`,
      name: "grep",
      input: { pattern: `hot_path_${s}` },
    };
    push(4.32 + offset, "session.tool.called", { sessionID: subSid, assistantMessageID: mid1, ...subTool });
    push(4.50 + offset, "session.tool.success", { sessionID: subSid, assistantMessageID: mid1, ...subTool });
    push(4.54 + offset, "session.step.ended", { sessionID: subSid, assistantMessageID: mid1, finish: "tool-calls" });

    push(4.60 + offset, "session.step.started", {
      sessionID: subSid,
      assistantMessageID: mid2,
      agent: s % 2 === 0 ? "general" : "explore",
      model: { providerID: "anthropic", id: "claude-sonnet-4-5" },
    });
    push(4.63 + offset, "session.text.started", { sessionID: subSid, assistantMessageID: mid2, ordinal: 0 });
    for (let t = 4.66 + offset; t < 8.55; t += 0.09) {
      push(t, "session.text.delta", {
        sessionID: subSid,
        assistantMessageID: mid2,
        ordinal: 0,
        delta: `subagent ${s + 1} chunk (${t.toFixed(2)}s) `,
      });
    }
  }

  // 4 unrelated background running root tabs also stream deltas + usage updates
  for (let b = 0; b < BG_SIDS.length; b++) {
    const bgSid = BG_SIDS[b];
    const bgMid = `msg_stream_bg_${b}_01`;
    const off = b * 0.019;
    push(0.63 + off, "session.execution.started", { sessionID: bgSid, assistantMessageID: bgMid });
    push(0.65 + off, "session.step.started", {
      sessionID: bgSid,
      assistantMessageID: bgMid,
      agent: "build",
      model: { providerID: "anthropic", id: "claude-sonnet-4-5" },
    });
    push(0.68 + off, "session.text.started", { sessionID: bgSid, assistantMessageID: bgMid, ordinal: 0 });
    for (let t = 0.72 + off; t < 8.50; t += 0.24) {
      push(t, "session.text.delta", {
        sessionID: bgSid,
        assistantMessageID: bgMid,
        ordinal: 0,
        delta: `bg-${b + 1} token `,
      });
    }
    push(3.10 + off, "session.usage.updated", { sessionID: bgSid, cost: 0.58 + b * 0.1 });
    push(6.40 + off, "session.usage.updated", { sessionID: bgSid, cost: 0.72 + b * 0.1 });
  }

  events.sort((a, b) => a.t - b.t);

  return {
    now: NOW_MS,
    home: "/Users/demo",
    agents: ["build", "plan"],
    agent_list: [
      { id: "build", name: "build", mode: "primary", description: "The default agent." },
      { id: "general", name: "general", mode: "subagent", description: "General-purpose subagent." },
      { id: "explore", name: "explore", mode: "subagent", description: "Fast codebase explorer." },
    ],
    files: [
      { path: "crates/session-view/src/timeline/mod.rs", type: "file" },
      { path: "features/subagents/src/lib.rs", type: "file" },
      { path: "Cargo.toml", type: "file" },
    ],
    commands: [
      { name: "init", description: "guided setup" },
      { name: "review", description: "review changes" },
    ],
    skills: [{ id: "opencode", name: "OpenCode", description: "OpenCode reference." }],
    models: [
      {
        id: "claude-opus-4-6",
        provider: "anthropic",
        group: "Anthropic",
        name: "Claude Opus 4.6",
        variants: ["low", "medium", "high"],
        limit: { context: 1000000 },
      },
      {
        id: "claude-sonnet-4-5",
        provider: "anthropic",
        group: "Anthropic",
        name: "Claude Sonnet 4.5",
        variants: ["low", "medium", "high"],
        limit: { context: 1000000 },
      },
    ],
    projects,
    sessions,
    messages,
    open: ROOT_SID,
    tabs,
    running,
    requests,
    stream: {
      session: ROOT_SID,
      events,
    },
  };
}

export function generateScript(platform) {
  const isMac = platform === "darwin";
  const browserChord = isMac ? "ctrl+cmd+b" : "ctrl+alt+b";

  return {
    events: [
      // Setup phase (frames 1..38, t = 0.02..0.60s — excluded by `--steady-from 40`):
      // 1. Open Settings -> New Navigation (Sessions mode) + Timeline Detailed preset + Fold long messages
      { t: 0.02, menu: "App/Settings" },
      { t: 0.05, type: "tap", key: "settings-nav-experimental", hold: 0.02 },
      { t: 0.09, type: "tap", key: "new-navigation-switch", hold: 0.02 },
      { t: 0.13, type: "tap", key: "settings-nav-general", hold: 0.02 },
      { t: 0.17, type: "tap", key: "new-nav-mode-sessions", hold: 0.02 },
      { t: 0.21, focus_key: "settings" },
      { t: 0.22, type: "key", name: "End" },
      { t: 0.26, focus_key: "settings-timeline-detail" },
      { t: 0.27, type: "key", name: "Right" },
      { t: 0.30, type: "tap", key: "fold-user-switch", hold: 0.02 },
      { t: 0.34, type: "tap", key: "settings-back", hold: 0.02 },
      // 2. Select Tab #2 in New Navigation sidebar -> expand >12-line user prompt -> return to ROOT_SID
      { t: 0.39, type: "tap", key: `nav-row-${TAB2_SID}`, hold: 0.02 },
      { t: 0.44, type: "tap", key: "u-msg_tab2_long/bubble/fold-toggle", hold: 0.02 },
      { t: 0.49, type: "tap", key: `nav-row-${ROOT_SID}`, hold: 0.02 },
      // 3. Open mock browser tab in the right side panel + open `c-call_bench_open_grp` activity group in timeline
      { t: 0.54, physical: browserChord },
      { t: 0.58, type: "tap", key: "c-call_bench_open_grp/trigger", hold: 0.02 },

      // Measured steady-streaming interactions (t >= 0.67s, frames k >= 40):
      // 4. Open the subagent activity shelf ("6 subagents") above the composer
      { t: 1.25, type: "tap", key: "activity-chip" },
      // 5. Resize the vertical sidebar while all 11 streams are active
      { t: 2.35, type: "drag", key: "sidebar-resize", dx: 64, dur: 0.80 },
      // 6. Focus composer and type draft keystrokes (measures input-frame encode cost)
      { t: 3.65, type: "tap", key: "prompt" },
      { t: 3.80, type: "type", text: "Check subagent memory pressure", every: 0.045 },
      // 7. Close the subagent activity shelf so both open-shelf and closed-capsule states are covered
      { t: 5.55, type: "tap", key: "activity-chip" },
      // 8. Scroll up into historical Mermaid / code / Code Mode fan-out turns, then return to streaming tail
      { t: 6.20, type: "scroll", x: 560, y: 360, dy: 900, dur: 0.35, fling: true },
      { t: 7.35, type: "scroll", x: 560, y: 360, dy: -6000, dur: 0.30 },
    ],
  };
}

function nearestRank(sorted, q) {
  if (sorted.length === 0) return 0;
  const idx = Math.max(0, Math.min(sorted.length - 1, Math.ceil(sorted.length * q) - 1));
  return sorted[idx];
}

function statsOf(values) {
  if (values.length === 0) return { median: 0, mad: 0, mean: 0, min: 0, max: 0, p95: 0 };
  const sorted = [...values].sort((a, b) => a - b);
  const mid = Math.floor(sorted.length / 2);
  const median =
    sorted.length % 2 === 1 ? sorted[mid] : 0.5 * (sorted[mid - 1] + sorted[mid]);
  const absDevs = sorted.map((v) => Math.abs(v - median)).sort((a, b) => a - b);
  const mad =
    absDevs.length % 2 === 1
      ? absDevs[mid]
      : 0.5 * (absDevs[mid - 1] + absDevs[mid]);
  const mean = sorted.reduce((acc, v) => acc + v, 0) / sorted.length;
  return {
    median,
    mad,
    mean,
    min: sorted[0],
    max: sorted[sorted.length - 1],
    p95: nearestRank(sorted, 0.95),
  };
}

function parseJsonl(path) {
  if (!existsSync(path)) return [];
  const raw = readFileSync(path, "utf8").trim();
  if (!raw) return [];
  return raw
    .split(/\r?\n/)
    .map((line) => {
      try {
        return JSON.parse(line);
      } catch {
        return null;
      }
    })
    .filter(Boolean);
}

function analyzeSingleRun(frameLogPath, perfFramesPath, steadyFrom) {
  const rawProfile = parseJsonl(frameLogPath);
  const endLine = rawProfile.find((r) => r.end === true) || {};
  const profileFrames = rawProfile.filter((r) => typeof r.k === "number" && r.k >= steadyFrom);
  const hasFrameProfile = profileFrames.length > 0;

  // `perfRows` records from k=1 (`seq >= 2` in FrameEncoded), so index `steadyFrom - 1` aligns with `k >= steadyFrom`
  const perfRows = parseJsonl(perfFramesPath).slice(Math.max(0, steadyFrom - 1));
  if (!hasFrameProfile && perfRows.length === 0) {
    throw new Error(`No measured frames (k >= ${steadyFrom}) found in ${frameLogPath} or ${perfFramesPath}`);
  }

  const bytesSteady = perfRows
    .map((r) => r.allocated_bytes)
    .filter((v) => typeof v === "number" && Number.isFinite(v));
  const hasWorkCounters = perfRows.some((r) => typeof r.full_turn_folds === "number");

  const counterSorted = (field) =>
    perfRows
      .map((r) => r[field])
      .filter((v) => typeof v === "number" && Number.isFinite(v))
      .sort((a, b) => a - b);

  const counterSum = (field) =>
    perfRows.reduce((s, r) => s + (typeof r[field] === "number" ? r[field] : 0), 0);

  const updates = hasFrameProfile
    ? profileFrames.map((r) => r.update_ms).sort((a, b) => a - b)
    : perfRows.map((r) => r.update_ms || 0).sort((a, b) => a - b);
  const works = hasFrameProfile
    ? profileFrames.map((r) => r.ms).sort((a, b) => a - b)
    : perfRows.map((r) => (r.update_ms || 0) + (r.encode_ms || 0)).sort((a, b) => a - b);
  const cpus = hasFrameProfile
    ? profileFrames
        .map((r) => r.cpu_ms)
        .filter((v) => typeof v === "number")
        .sort((a, b) => a - b)
    : updates;
  const allocs = hasFrameProfile
    ? profileFrames.map((r) => r.allocations).sort((a, b) => a - b)
    : [];
  const bytesSorted = [...bytesSteady].sort((a, b) => a - b);

  const inputFrames = [];
  const pacedInputFrames = [];
  if (hasFrameProfile) {
    for (let i = 0; i < profileFrames.length; i++) {
      const f = profileFrames[i];
      if (f.events > 0) {
        inputFrames.push(f.ms);
        const prevMs = i > 0 ? profileFrames[i - 1].ms : 0;
        const queueWait = prevMs > 1000 / 60 ? 0.5 * prevMs : 0;
        pacedInputFrames.push(queueWait + f.ms);
      }
    }
  } else {
    for (const r of perfRows) {
      if (typeof r.input_to_frame_ms === "number" && Number.isFinite(r.input_to_frame_ms)) {
        inputFrames.push(r.input_to_frame_ms);
        pacedInputFrames.push(r.input_to_frame_ms);
      }
    }
  }
  inputFrames.sort((a, b) => a - b);
  pacedInputFrames.sort((a, b) => a - b);

  const frameCount = hasFrameProfile ? profileFrames.length : perfRows.length;
  const avgProfile = (fn) =>
    hasFrameProfile ? profileFrames.reduce((s, r) => s + (fn(r) || 0), 0) / profileFrames.length : 0;
  const avgUpdates = updates.reduce((s, v) => s + v, 0) / Math.max(1, updates.length);

  const fullFolds = counterSorted("full_turn_folds");
  const projMsgs = counterSorted("projected_msgs");
  const hashMsgs = counterSorted("hashed_msgs");
  const clonedRows = counterSorted("cloned_rows");
  const rowBuilds = counterSorted("row_builds");
  const capScans = counterSorted("capsule_scans");

  return {
    frame_count: frameCount,
    has_frame_profile: hasFrameProfile,
    update_p50_ms: nearestRank(updates, 0.5),
    update_p95_ms: nearestRank(updates, 0.95),
    update_max_ms: updates[updates.length - 1] || 0,
    update_mean_ms: avgUpdates,
    work_p50_ms: nearestRank(works, 0.5),
    work_p95_ms: nearestRank(works, 0.95),
    cpu_p50_ms: nearestRank(cpus, 0.5),
    cpu_p95_ms: nearestRank(cpus, 0.95),
    view_cpu_mean_ms: avgProfile((r) => r.view_cpu),
    commit_cpu_mean_ms: avgProfile((r) => r.commit_cpu),
    layout_cpu_mean_ms: avgProfile((r) => r.layout_cpu),
    text_cpu_mean_ms: avgProfile((r) => r.text_cpu),
    paint_cpu_mean_ms: avgProfile((r) => r.paint_cpu),
    apply_cpu_mean_ms: avgProfile((r) => r.apply_cpu),
    allocs_p50: allocs.length ? nearestRank(allocs, 0.5) : 0,
    allocs_p95: allocs.length ? nearestRank(allocs, 0.95) : 0,
    allocs_max: allocs.length ? allocs[allocs.length - 1] : 0,
    has_bytes: bytesSorted.length > 0,
    alloc_bytes_p50: nearestRank(bytesSorted, 0.5),
    alloc_bytes_p95: nearestRank(bytesSorted, 0.95),
    alloc_bytes_max: bytesSorted.length > 0 ? bytesSorted[bytesSorted.length - 1] : 0,
    has_work_counters: hasWorkCounters,
    full_turn_folds_total: counterSum("full_turn_folds"),
    full_turn_folds_max: fullFolds.length ? fullFolds[fullFolds.length - 1] : 0,
    projected_msgs_p50: nearestRank(projMsgs, 0.5),
    projected_msgs_p95: nearestRank(projMsgs, 0.95),
    hashed_msgs_p50: nearestRank(hashMsgs, 0.5),
    hashed_msgs_p95: nearestRank(hashMsgs, 0.95),
    cloned_rows_p95: nearestRank(clonedRows, 0.95),
    row_builds_p50: nearestRank(rowBuilds, 0.5),
    row_builds_p95: nearestRank(rowBuilds, 0.95),
    capsule_scans_total: counterSum("capsule_scans"),
    capsule_scans_p95: nearestRank(capScans, 0.95),
    timeline_misses_total: counterSum("timeline_misses"),
    sidebar_misses_total: counterSum("sidebar_misses"),
    input_encode_p50_ms: nearestRank(inputFrames, 0.5),
    input_encode_p95_ms: nearestRank(inputFrames, 0.95),
    paced_input_p50_ms: nearestRank(pacedInputFrames, 0.5),
    paced_input_p95_ms: nearestRank(pacedInputFrames, 0.95),
    frames_over_16_7_ms: updates.filter((v) => v > 16.6667).length,
    footprint_peak_mb: endLine.footprint_peak ? endLine.footprint_peak / 1e6 : 0,
    heap_live_mb: endLine.heap_live ? endLine.heap_live / 1e6 : 0,
  };
}

function summarizeRuns(runsDir, opts) {
  const dirFiles = readdirSync(runsDir).sort();
  const frameEntries = dirFiles.filter((f) => /^frame-\d+\.jsonl$/.test(f));
  const perfEntries = dirFiles.filter((f) => /^perf-\d+\.jsonl$/.test(f));
  const indices = (frameEntries.length > 0 ? frameEntries : perfEntries).map(
    (f) => f.match(/^(?:frame|perf)-(\d+)\.jsonl$/)[1]
  );
  if (indices.length <= opts.warmup) {
    throw new Error(
      `Expected > ${opts.warmup} frame-*.jsonl or perf-*.jsonl files in ${runsDir}, found ${indices.length}`
    );
  }
  const measuredIndices = indices.slice(opts.warmup);
  const runs = measuredIndices.map((idx) =>
    analyzeSingleRun(join(runsDir, `frame-${idx}.jsonl`), join(runsDir, `perf-${idx}.jsonl`), opts.steadyFrom)
  );

  const keys = [
    "update_p50_ms",
    "update_p95_ms",
    "update_max_ms",
    "update_mean_ms",
    "cpu_p50_ms",
    "cpu_p95_ms",
    "view_cpu_mean_ms",
    "commit_cpu_mean_ms",
    "layout_cpu_mean_ms",
    "text_cpu_mean_ms",
    "paint_cpu_mean_ms",
    "apply_cpu_mean_ms",
    "allocs_p50",
    "allocs_p95",
    "allocs_max",
    "alloc_bytes_p50",
    "alloc_bytes_p95",
    "alloc_bytes_max",
    "full_turn_folds_total",
    "full_turn_folds_max",
    "projected_msgs_p50",
    "projected_msgs_p95",
    "hashed_msgs_p50",
    "hashed_msgs_p95",
    "cloned_rows_p95",
    "row_builds_p50",
    "row_builds_p95",
    "capsule_scans_total",
    "capsule_scans_p95",
    "timeline_misses_total",
    "sidebar_misses_total",
    "input_encode_p50_ms",
    "input_encode_p95_ms",
    "paced_input_p50_ms",
    "paced_input_p95_ms",
    "frames_over_16_7_ms",
    "footprint_peak_mb",
    "heap_live_mb",
  ];

  const agg = {};
  for (const k of keys) {
    agg[k] = statsOf(runs.map((r) => r[k]));
  }

  const fmt = (v, d = 3) => Number(v).toFixed(d);
  const hasBytes = runs.every((r) => r.has_bytes);
  const hasCounters = runs.every((r) => r.has_work_counters);

  console.log(
    `Streaming benchmark summary (${runs.length} measured runs after ${opts.warmup} warmup, ${runs[0].frame_count} steady frames/run from k=${opts.steadyFrom}):`
  );
  console.log("  metric                     median        mad       best      worst       mean");
  const printRow = (label, s, decimals = 3, scale = 1) => {
    console.log(
      `  ${label.padEnd(24)} ${fmt(s.median / scale, decimals).padStart(8)} ${fmt(
        s.mad / scale,
        decimals
      ).padStart(10)} ${fmt(s.min / scale, decimals).padStart(10)} ${fmt(
        s.max / scale,
        decimals
      ).padStart(10)} ${fmt(s.mean / scale, decimals).padStart(10)}`
    );
  };

  printRow("update_p50_ms", agg.update_p50_ms);
  printRow("update_p95_ms", agg.update_p95_ms);
  printRow("update_max_ms", agg.update_max_ms);
  printRow("cpu_p50_ms", agg.cpu_p50_ms);
  printRow("cpu_p95_ms", agg.cpu_p95_ms);
  printRow("view_cpu_mean_ms", agg.view_cpu_mean_ms);
  printRow("commit_cpu_mean_ms", agg.commit_cpu_mean_ms);
  printRow("layout_cpu_mean_ms", agg.layout_cpu_mean_ms);
  printRow("text_cpu_mean_ms", agg.text_cpu_mean_ms);
  printRow("allocs_p50", agg.allocs_p50, 0);
  printRow("allocs_p95", agg.allocs_p95, 0);
  if (hasBytes) {
    printRow("alloc_mb_p50", agg.alloc_bytes_p50, 3, 1e6);
    printRow("alloc_mb_p95", agg.alloc_bytes_p95, 3, 1e6);
  }
  if (hasCounters) {
    printRow("full_turn_folds_total", agg.full_turn_folds_total, 0);
    printRow("projected_msgs_p50", agg.projected_msgs_p50, 0);
    printRow("projected_msgs_p95", agg.projected_msgs_p95, 0);
    printRow("hashed_msgs_p50", agg.hashed_msgs_p50, 0);
    printRow("hashed_msgs_p95", agg.hashed_msgs_p95, 0);
    printRow("cloned_rows_p95", agg.cloned_rows_p95, 0);
    printRow("row_builds_p50", agg.row_builds_p50, 0);
    printRow("row_builds_p95", agg.row_builds_p95, 0);
    printRow("capsule_scans_total", agg.capsule_scans_total, 0);
    printRow("timeline_misses_total", agg.timeline_misses_total, 0);
    printRow("sidebar_misses_total", agg.sidebar_misses_total, 0);
  }
  printRow("input_encode_p50_ms", agg.input_encode_p50_ms);
  printRow("input_encode_p95_ms", agg.input_encode_p95_ms);
  printRow("paced_input_p50_ms", agg.paced_input_p50_ms);
  printRow("paced_input_p95_ms", agg.paced_input_p95_ms);
  printRow("frames_over_16_7_ms", agg.frames_over_16_7_ms, 1);
  printRow("footprint_peak_mb", agg.footprint_peak_mb, 2);

  console.log("");
  console.log(`METRIC update_p50_ms=${fmt(agg.update_p50_ms.median)}`);
  console.log(`METRIC update_p50_mad_ms=${fmt(agg.update_p50_ms.mad)}`);
  console.log(`METRIC update_p95_ms=${fmt(agg.update_p95_ms.median)}`);
  console.log(`METRIC update_p95_mad_ms=${fmt(agg.update_p95_ms.mad)}`);
  console.log(`METRIC update_max_ms=${fmt(agg.update_max_ms.median)}`);
  console.log(`METRIC cpu_p50_ms=${fmt(agg.cpu_p50_ms.median)}`);
  console.log(`METRIC cpu_p95_ms=${fmt(agg.cpu_p95_ms.median)}`);
  console.log(`METRIC view_cpu_mean_ms=${fmt(agg.view_cpu_mean_ms.median)}`);
  console.log(`METRIC commit_cpu_mean_ms=${fmt(agg.commit_cpu_mean_ms.median)}`);
  console.log(`METRIC layout_cpu_mean_ms=${fmt(agg.layout_cpu_mean_ms.median)}`);
  console.log(`METRIC text_cpu_mean_ms=${fmt(agg.text_cpu_mean_ms.median)}`);
  console.log(`METRIC allocs_p50=${Math.round(agg.allocs_p50.median)}`);
  console.log(`METRIC allocs_p95=${Math.round(agg.allocs_p95.median)}`);
  console.log(`METRIC allocs_max=${Math.round(agg.allocs_max.median)}`);
  if (hasBytes) {
    console.log(`METRIC alloc_bytes_p50=${Math.round(agg.alloc_bytes_p50.median)}`);
    console.log(`METRIC alloc_bytes_p95=${Math.round(agg.alloc_bytes_p95.median)}`);
    console.log(`METRIC alloc_mb_p50=${fmt(agg.alloc_bytes_p50.median / 1e6)}`);
    console.log(`METRIC alloc_mb_p95=${fmt(agg.alloc_bytes_p95.median / 1e6)}`);
  }
  if (hasCounters) {
    console.log(`METRIC full_turn_folds_total=${Math.round(agg.full_turn_folds_total.median)}`);
    console.log(`METRIC full_turn_folds_max=${Math.round(agg.full_turn_folds_max.median)}`);
    console.log(`METRIC projected_msgs_p50=${Math.round(agg.projected_msgs_p50.median)}`);
    console.log(`METRIC projected_msgs_p95=${Math.round(agg.projected_msgs_p95.median)}`);
    console.log(`METRIC hashed_msgs_p50=${Math.round(agg.hashed_msgs_p50.median)}`);
    console.log(`METRIC hashed_msgs_p95=${Math.round(agg.hashed_msgs_p95.median)}`);
    console.log(`METRIC cloned_rows_p95=${Math.round(agg.cloned_rows_p95.median)}`);
    console.log(`METRIC row_builds_p50=${Math.round(agg.row_builds_p50.median)}`);
    console.log(`METRIC row_builds_p95=${Math.round(agg.row_builds_p95.median)}`);
    console.log(`METRIC capsule_scans_total=${Math.round(agg.capsule_scans_total.median)}`);
    console.log(`METRIC timeline_misses_total=${Math.round(agg.timeline_misses_total.median)}`);
    console.log(`METRIC sidebar_misses_total=${Math.round(agg.sidebar_misses_total.median)}`);
  }
  console.log(`METRIC input_encode_p50_ms=${fmt(agg.input_encode_p50_ms.median)}`);
  console.log(`METRIC input_encode_p95_ms=${fmt(agg.input_encode_p95_ms.median)}`);
  console.log(`METRIC paced_input_p50_ms=${fmt(agg.paced_input_p50_ms.median)}`);
  console.log(`METRIC paced_input_p95_ms=${fmt(agg.paced_input_p95_ms.median)}`);
  console.log(`METRIC frames_over_16_7_ms=${fmt(agg.frames_over_16_7_ms.median, 1)}`);
  console.log(`METRIC footprint_peak_mb=${fmt(agg.footprint_peak_mb.median, 2)}`);

  const hasFrameProfile = runs.every((r) => r.has_frame_profile);
  const b = opts.budgets || {};
  const inCi = process.env.CI === "true" || process.env.GITHUB_ACTIONS === "true";
  const effUpdateP50Ceiling =
    inCi && b.ci_update_p50_ms != null ? b.ci_update_p50_ms : b.update_p50_ms;
  const effUpdateP95Ceiling =
    opts.budgetUpdateP95Ms ??
    (inCi && b.ci_update_p95_ms != null ? b.ci_update_p95_ms : b.update_p95_ms);

  if (opts.summaryMd) {
    const md = [
      "### Streaming Performance Budget (`scripts/bench-streaming.sh`)",
      "",
      `| Metric | Median | Ceiling | Status |`,
      `|---|---:|---:|:---:|`,
    ];
    const rowMd = (name, val, ceil, unit = "") => {
      const ceilStr = ceil != null ? `${ceil}${unit}` : "—";
      const ok = ceil == null || val <= ceil ? "PASS" : "**FAIL**";
      md.push(`| \`${name}\` | ${val}${unit} | ${ceilStr} | ${ok} |`);
    };
    if (hasCounters) {
      rowMd("full_turn_folds_max", Math.round(agg.full_turn_folds_max.median), b.full_turn_folds_max);
      rowMd("projected_msgs_p50", Math.round(agg.projected_msgs_p50.median), b.projected_msgs_p50);
      rowMd("projected_msgs_p95", Math.round(agg.projected_msgs_p95.median), b.projected_msgs_p95);
      rowMd("cloned_rows_p95", Math.round(agg.cloned_rows_p95.median), b.cloned_rows_p95);
      rowMd("hashed_msgs_p50", Math.round(agg.hashed_msgs_p50.median), b.hashed_msgs_p50);
      rowMd("hashed_msgs_p95", Math.round(agg.hashed_msgs_p95.median), b.hashed_msgs_p95);
      rowMd("row_builds_p50", Math.round(agg.row_builds_p50.median), b.row_builds_p50);
      rowMd("row_builds_p95", Math.round(agg.row_builds_p95.median), b.row_builds_p95);
      rowMd("capsule_scans_total", Math.round(agg.capsule_scans_total.median), b.capsule_scans_total);
      rowMd("timeline_misses_total", Math.round(agg.timeline_misses_total.median), b.timeline_misses_total);
      rowMd("sidebar_misses_total", Math.round(agg.sidebar_misses_total.median), b.sidebar_misses_total);
    }
    if (hasBytes) {
      rowMd("alloc_mb_p50", Number(fmt(agg.alloc_bytes_p50.median / 1e6)), b.alloc_mb_p50, " MB");
      rowMd("alloc_mb_p95", Number(fmt(agg.alloc_bytes_p95.median / 1e6)), opts.budgetAllocMbP95 ?? b.alloc_mb_p95, " MB");
    }
    if (hasFrameProfile) {
      rowMd("allocs_p50", Math.round(agg.allocs_p50.median), b.allocs_p50);
      rowMd("allocs_p95", Math.round(agg.allocs_p95.median), opts.budgetAllocsP95 ?? b.allocs_p95);
    }
    rowMd("update_p50_ms", Number(fmt(agg.update_p50_ms.median)), effUpdateP50Ceiling, " ms");
    rowMd("update_p95_ms", Number(fmt(agg.update_p95_ms.median)), effUpdateP95Ceiling, " ms");
    md.push("");
    const existing = existsSync(opts.summaryMd) ? readFileSync(opts.summaryMd, "utf8") : "";
    writeFileSync(opts.summaryMd, existing + md.join("\n"));
  }

  if (opts.gate) {
    const failures = [];
    const check = (name, actual, ceiling, unit = "") => {
      if (ceiling != null && actual > ceiling) {
        failures.push(`${name}: ${actual}${unit} > ceiling ${ceiling}${unit}`);
      }
    };
    check("update_p50_ms", Number(fmt(agg.update_p50_ms.median)), effUpdateP50Ceiling, " ms");
    check("update_p95_ms", Number(fmt(agg.update_p95_ms.median)), effUpdateP95Ceiling, " ms");
    if (hasFrameProfile) {
      check("cpu_p95_ms", Number(fmt(agg.cpu_p95_ms.median)), b.cpu_p95_ms, " ms");
      check("allocs_p50", Math.round(agg.allocs_p50.median), b.allocs_p50);
      check("allocs_p95", Math.round(agg.allocs_p95.median), opts.budgetAllocsP95 ?? b.allocs_p95);
    }
    if (hasBytes) {
      check("alloc_mb_p50", Number(fmt(agg.alloc_bytes_p50.median / 1e6)), b.alloc_mb_p50, " MB");
      check(
        "alloc_mb_p95",
        Number(fmt(agg.alloc_bytes_p95.median / 1e6)),
        opts.budgetAllocMbP95 ?? b.alloc_mb_p95,
        " MB"
      );
    }
    if (hasCounters) {
      check("full_turn_folds_max", Math.round(agg.full_turn_folds_max.median), b.full_turn_folds_max);
      check("projected_msgs_p50", Math.round(agg.projected_msgs_p50.median), b.projected_msgs_p50);
      check("projected_msgs_p95", Math.round(agg.projected_msgs_p95.median), b.projected_msgs_p95);
      check("cloned_rows_p95", Math.round(agg.cloned_rows_p95.median), b.cloned_rows_p95);
      check("hashed_msgs_p50", Math.round(agg.hashed_msgs_p50.median), b.hashed_msgs_p50);
      check("hashed_msgs_p95", Math.round(agg.hashed_msgs_p95.median), b.hashed_msgs_p95);
      check("row_builds_p50", Math.round(agg.row_builds_p50.median), b.row_builds_p50);
      check("row_builds_p95", Math.round(agg.row_builds_p95.median), b.row_builds_p95);
      check("capsule_scans_total", Math.round(agg.capsule_scans_total.median), b.capsule_scans_total);
      check("timeline_misses_total", Math.round(agg.timeline_misses_total.median), b.timeline_misses_total);
      check("sidebar_misses_total", Math.round(agg.sidebar_misses_total.median), b.sidebar_misses_total);
    }
    if (failures.length > 0) {
      console.error("\nPERF GATE FAILED:");
      for (const f of failures) console.error(`  - ${f}`);
      process.exit(1);
    }
    console.log("\nPERF GATE PASSED.");
  }
}

const isDirectCli =
  process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href;
const [, , cmd, target, ...rest] = isDirectCli ? process.argv : [];

function flagVal(name, fallback = null) {
  const idx = rest.indexOf(name);
  return idx >= 0 && idx + 1 < rest.length ? rest[idx + 1] : fallback;
}

if (cmd === "generate") {
  if (!target) {
    console.error("Usage: streaming-workload.mjs generate <dir> [--platform darwin|linux|win32]");
    process.exit(2);
  }
  const platform = flagVal("--platform", process.platform);
  mkdirSync(target, { recursive: true });
  const fixture = generateFixture();
  const script = generateScript(platform);
  writeFileSync(join(target, "fixture.json"), JSON.stringify(fixture));
  writeFileSync(join(target, "script.json"), JSON.stringify(script, null, 2));
  console.error(
    `Generated synthetic workload in ${target}: ${fixture.sessions.length} sessions, ${fixture.messages[ROOT_SID].length} root messages, ${fixture.stream.events.length} stream events.`
  );
} else if (cmd === "summarize") {
  if (!target) {
    console.error("Usage: streaming-workload.mjs summarize <runs-dir> [options]");
    process.exit(2);
  }
  const warmup = Number(flagVal("--warmup", "1"));
  const steadyFrom = Number(flagVal("--steady-from", "40"));
  const gate = rest.includes("--gate");
  const defaultBudgetsPath = join(fileURLToPath(new URL(".", import.meta.url)), "budgets.json");
  const budgetsPath = flagVal("--budgets") ?? (gate && existsSync(defaultBudgetsPath) ? defaultBudgetsPath : null);
  const budgets = budgetsPath && existsSync(budgetsPath) ? JSON.parse(readFileSync(budgetsPath, "utf8")) : null;
  const summaryMd = flagVal("--summary-md");
  const budgetUpdateP95Ms =
    flagVal("--budget-update-p95-ms") != null ? Number(flagVal("--budget-update-p95-ms")) : null;
  const budgetAllocsP95 =
    flagVal("--budget-allocs-p95") != null ? Number(flagVal("--budget-allocs-p95")) : null;
  const budgetAllocMbP95 =
    flagVal("--budget-alloc-mb-p95") != null ? Number(flagVal("--budget-alloc-mb-p95")) : null;
  summarizeRuns(target, {
    warmup,
    steadyFrom,
    gate,
    budgets,
    summaryMd,
    budgetUpdateP95Ms,
    budgetAllocsP95,
    budgetAllocMbP95,
  });
} else if (isDirectCli) {
  console.error("Expected subcommand: generate | summarize");
  process.exit(2);
}