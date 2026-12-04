# Streaming Frame-Cost Benchmark (`scripts/bench-streaming.sh`)

Reproducible headless benchmark and capacity budget gate for OpenCode (Rune) Desktop while a heavy multi-agent workspace streams.

## Workload (`perf/streaming-workload.mjs`)

100% synthetic, deterministic, and sealed from user data (`HOME`, `RUNE_DIRS_ROOT`, `OPENCODE_CONFIG_DIR` isolated per run):

- **1,506 workspace sessions** across 60 projects (`600` root sessions + `900` historical completed subagents + `6` live streaming subagents), displayed in **New Navigation (`Sessions` mode)** in the vertical sidebar.
- **2,098-message root transcript** (`150` historical multi-step turns + `1` active `1,200`-step orchestrator turn) containing fenced Rust/TypeScript code blocks, Mermaid diagrams, Markdown tables, 36-call Code Mode `execute` fan-outs, and `<background-result>` subagent notices.
- **All active row/disclosure shapes mounted simultaneously in the viewport:**
  - Answered question card (`q-*` `Block::Question`)
  - Separate file edit diff card (`p-*` `Block::Calls` under `Detailed` timeline preset)
  - Open activity group (`c-call_bench_open_grp` `Block::Group` expanded)
  - 6 live subagent rows (`a-*` `Block::Subagent`)
  - Streaming prose/code/Mermaid (`TurnText`), live reasoning (`th-*`), and `TurnTail` Working status lane
  - Active `user-expanded:` prompt disclosure (`fold_user = true`, expanded >12-line user prompt)
- **11 interleaved concurrent streams (`879` SSE events over 8.0s):** parent root session + 6 child subagents + 4 background root sessions (`session.text.delta`, `session.reasoning.delta`, `session.tool.*`, `session.inbox.*`, `session.synthetic`, `session.usage.updated`).
- **Live UI interactions (`--script`):** mock browser tab open in side panel (`⌃⌘B`), subagent activity shelf open & close (`activity-chip`), vertical sidebar resize drag (`sidebar-resize`), composer typing (`prompt`), and historical scroll + return to tail.

## Metrics

Measured across steady streaming frames (`k >= 40`, `476` frames/run at 60 fps, after 1 warm-up run and 7 measured runs):

- **Frame update & phase CPU (`RUNE_FRAME_LOG`):** `update_p50_ms`, `update_p95_ms`, `update_max_ms`, `cpu_p50_ms`, `cpu_p95_ms`, `view_cpu_mean_ms`, `commit_cpu_mean_ms`, `layout_cpu_mean_ms`, `text_cpu_mean_ms`, `frames_over_16_7_ms`.
- **Input responsiveness:** `input_encode_p50_ms`, `input_encode_p95_ms`, `paced_input_p50_ms`, `paced_input_p95_ms`.
- **Allocator pressure (`RUNE_FRAME_LOG` + `OPENCODE_PERF_FRAMES`):** `allocs_p50`, `allocs_p95`, `alloc_mb_p50`, `alloc_mb_p95`, `footprint_peak_mb`.
- **Deterministic integer work counters (`OPENCODE_PERF_FRAMES`):**
  - `full_turn_folds_total` / `full_turn_folds_max` — whole-turn `fold_with_flags` fallbacks during row builds
  - `projected_msgs_p50` / `projected_msgs_p95` — transcript messages projected per frame
  - `hashed_msgs_p50` / `hashed_msgs_p95` — transcript messages hashed in `shape()` / `group_hash` per frame
  - `cloned_rows_p95` — `RowSpec`s cloned across projection seam windows per frame
  - `row_builds_p50` / `row_builds_p95` — `RowSpec::build` executions (memo misses + unmemoized rows) per frame
  - `capsule_scans_total` — full-transcript scans in `running_subagents` / `scripts`
  - `timeline_misses_total` / `sidebar_misses_total` — `"timeline-fade"` and `"sidebar-contents"` region rebuilds

## Running

```bash
# Full benchmark (1 warm-up + 7 measured runs)
bash scripts/bench-streaming.sh --warmup 1 --runs 7

# Check against ratcheted capacity budgets in perf/budgets.json
bash scripts/bench-streaming.sh --warmup 1 --runs 3 --gate --budgets perf/budgets.json
```

## Three-Layer Regression Guard

1. **Layer 0 — Static Hot-Path Guardrails (`scripts/guardrails.sh`, < 100 ms):**
   - `scripts/guardrails/timeline-invalidation.mjs` + `scripts/perf-invalidation-allow.txt`: exact allow-list over `projection::Global`, `"timeline-fade"`, and `"sidebar-contents"`, rejecting `clock`, `now_ms`, `Instant::now`, `SystemTime::now`, `.expanded().iter().any(...)`, `family_transcript_version`, and global `transcripts` version reads.
   - `scripts/guardrails/perf-budget-ratchet.mjs`: verifies `perf/budgets.json` ceilings never rise above `origin/dev` without `raised_because`, and verifies `perf/streaming-workload.mjs` scale constants never shrink.
2. **Layer 1 — Shipping-Binary Capacity Budget (`perf/budgets.json` in `build-macos`):**
   - Runs `scripts/bench-streaming.sh --bin <built .app> --warmup 1 --runs 3 --gate --budgets perf/budgets.json --summary-md "$GITHUB_STEP_SUMMARY"` directly against the packaged macOS arm64 binary with zero extra Rust compile, gating on deterministic `TimelineWork` counters (`full_turn_folds_max == 0`, `projected_msgs_p50 == 0`, `projected_msgs_p95 <= 16`, `cloned_rows_p95 <= 32`, `capsule_scans_total <= 4`, `row_builds_p95 <= 8`, `sidebar_misses_total <= 80`) and mimalloc byte budgets (`alloc_mb_p50 <= 2.2 MB`, `alloc_mb_p95 <= 13.5 MB`).
3. **Layer 2 — Debug Runtime Invariant Warnings (`RUNE_PERF_WARN`):**
   - In debug builds (`crates/session-view/src/timeline/work_counters.rs`), warns once to stderr if `RowSpec::build` ever falls back to whole-turn `fold_with_flags` or if `group_hash` hashes `> 256` messages on a steady frame (`RUNE_PERF_WARN=0` silences).