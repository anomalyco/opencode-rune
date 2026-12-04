// Capacity budget ratchet for `perf/budgets.json` and `perf/streaming-workload.mjs`.
// Ensures:
//   1. `perf/budgets.json` has valid numeric ceilings for every deterministic counter and budget.
//   2. No ceiling in `perf/budgets.json` increases above `origin/dev:perf/budgets.json` (when
//      present) without a non-empty `raised_because` explanation.
//   3. Workload scale constants in `perf/streaming-workload.mjs` (`ROOT_COUNT`, `SUB_PER_ACTIVE`,
//      `LONG_TURN_STEPS`, `SUB_COUNT`) never shrink below the Phase 1 floor.
// Runs on Bun or Node >= 18.
import { spawnSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(fileURLToPath(new URL("../..", import.meta.url)));
const BUDGETS_REL = "perf/budgets.json";
const WORKLOAD_REL = "perf/streaming-workload.mjs";

const CEILING_KEYS = [
  "full_turn_folds_max",
  "projected_msgs_p50",
  "projected_msgs_p95",
  "cloned_rows_p95",
  "hashed_msgs_p50",
  "hashed_msgs_p95",
  "row_builds_p50",
  "row_builds_p95",
  "capsule_scans_total",
  "timeline_misses_total",
  "sidebar_misses_total",
  "alloc_mb_p50",
  "alloc_mb_p95",
  "allocs_p50",
  "allocs_p95",
  "update_p50_ms",
  "update_p95_ms",
  "ci_update_p50_ms",
  "ci_update_p95_ms",
];

const WORKLOAD_FLOORS = {
  sessions: 1506,
  root_messages: 2090,
  stream_events: 870,
  running_sessions: 11,
};

let errors = 0;
const fail = (msg) => {
  console.error(`  ERROR  ${msg}`);
  errors++;
};

const budgetsFull = join(root, BUDGETS_REL);
if (!existsSync(budgetsFull)) {
  fail(`missing ${BUDGETS_REL}`);
} else {
  const cur = JSON.parse(readFileSync(budgetsFull, "utf8"));
  for (const k of CEILING_KEYS) {
    if (typeof cur[k] !== "number" || !Number.isFinite(cur[k]) || cur[k] < 0) {
      fail(`${BUDGETS_REL}: \`${k}\` must be a finite non-negative number (got ${JSON.stringify(cur[k])})`);
    }
  }
  if (cur.full_turn_folds_max !== 0) {
    fail(`${BUDGETS_REL}: \`full_turn_folds_max\` must stay 0 (every Block variant carries Loc)`);
  }

  const baseShow = spawnSync("git", ["show", `origin/dev:${BUDGETS_REL}`], {
    cwd: root,
    encoding: "utf8",
  });
  if (baseShow.status === 0 && baseShow.stdout.trim()) {
    try {
      const base = JSON.parse(baseShow.stdout);
      const raised = [];
      for (const k of CEILING_KEYS) {
        if (typeof base[k] === "number" && typeof cur[k] === "number" && cur[k] > base[k]) {
          raised.push(`${k} (${base[k]} -> ${cur[k]})`);
        }
      }
      if (raised.length > 0) {
        const why = typeof cur.raised_because === "string" ? cur.raised_because.trim() : "";
        if (!why) {
          fail(
            `${BUDGETS_REL}: ceiling(s) raised above origin/dev without \`raised_because\`: ${raised.join(", ")}`
          );
        }
      }
    } catch (e) {
      fail(`failed to parse origin/dev:${BUDGETS_REL}: ${e.message}`);
    }
  }
}

const workloadFull = join(root, WORKLOAD_REL);
if (!existsSync(workloadFull)) {
  fail(`missing ${WORKLOAD_REL}`);
} else {
  const mod = await import(new URL(`../../${WORKLOAD_REL}`, import.meta.url).href);
  const fixture = mod.generateFixture();
  const actual = {
    sessions: fixture.sessions.length,
    root_messages: fixture.messages[fixture.open]?.length ?? 0,
    stream_events: fixture.stream.events.length,
    running_sessions: fixture.running.length,
  };
  for (const [name, floor] of Object.entries(WORKLOAD_FLOORS)) {
    if (actual[name] < floor) {
      fail(`${WORKLOAD_REL}: generated \`${name}\` shrunk to ${actual[name]} (floor is ${floor})`);
    }
  }
}

console.log(`perf budget ratchet: ${CEILING_KEYS.length} ceilings, ${Object.keys(WORKLOAD_FLOORS).length} workload floors, errors: ${errors}`);
if (errors > 0) process.exit(1);