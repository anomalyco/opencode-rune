#!/usr/bin/env bash
# Headless multi-stream benchmark for OpenCode (Rune) Desktop.
# Replays a synthetic 1,506-session workspace where a 2,100-message / 1,200-step root session
# (code blocks, Mermaid, answered question `q-*`, edit card `p-*`, open `c-*` group, Code Mode
# fan-out, and an active `user-expanded:` disclosure) streams alongside 6 concurrent subagents and
# 4 background root sessions while the vertical sidebar (New Navigation Sessions mode, 1,506
# sessions) resizes, the subagent activity shelf opens/closes, a mock browser tab is open in the
# side panel, the timeline scrolls, and the composer receives keystrokes.
#
# Usage:
#   bash scripts/bench-streaming.sh [--bin PATH] [--warmup N] [--runs N] [--frames N] [--keep-dir DIR]
#                                   [--gate] [--budgets PATH] [--budget-update-p95-ms N]
#                                   [--budget-allocs-p95 N] [--budget-alloc-mb-p95 N]
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

BIN=""
WARMUP="${WARMUP:-1}"
RUNS="${RUNS:-7}"
FRAMES="${FRAMES:-516}"
STEADY_FROM="${STEADY_FROM:-40}"
FPS="${FPS:-60}"
KEEP_DIR=""
SKIP_BUILD=0
GATE_ARGS=()

while [ $# -gt 0 ]; do
  case "$1" in
    --bin) BIN="$2"; shift 2 ;;
    --warmup) WARMUP="$2"; shift 2 ;;
    --runs) RUNS="$2"; shift 2 ;;
    --frames) FRAMES="$2"; shift 2 ;;
    --steady-from) STEADY_FROM="$2"; shift 2 ;;
    --fps) FPS="$2"; shift 2 ;;
    --keep-dir) KEEP_DIR="$2"; shift 2 ;;
    --skip-build) SKIP_BUILD=1; shift ;;
    --gate) GATE_ARGS+=("--gate"); shift ;;
    --budgets|--summary-md|--budget-update-p95-ms|--budget-allocs-p95|--budget-alloc-mb-p95)
      GATE_ARGS+=("$1" "$2"); shift 2 ;;
    *) echo "Unknown argument: $1" >&2; exit 2 ;;
  esac
done

if [ -z "$BIN" ]; then
  TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
  BIN="$TARGET_DIR/perf/opencode-desktop"
  if [ "$SKIP_BUILD" -eq 0 ] || [ ! -x "$BIN" ]; then
    cargo build --profile perf --bin opencode-desktop --features frame-profile >&2
  fi
fi

[ -x "$BIN" ] || { echo "bench-streaming: missing executable $BIN" >&2; exit 1; }

if [ -n "$KEEP_DIR" ]; then
  WORK="$KEEP_DIR"
  rm -rf "$WORK"
  mkdir -p "$WORK"
else
  WORK="$(mktemp -d "${TMPDIR:-/tmp}/opencode-bench-streaming.XXXXXX")"
  trap 'rm -rf "$WORK"' EXIT
fi

bash "$ROOT/scripts/guardrails/run-js.sh" "$ROOT/perf/streaming-workload.mjs" generate "$WORK/workload"
mkdir -p "$WORK/runs"

TOTAL=$((WARMUP + RUNS))
for ((i = 0; i < TOTAL; i++)); do
  IDX="$(printf '%02d' "$i")"
  SEAL="$WORK/seal-$IDX"
  mkdir -p "$SEAL/home" "$SEAL/tmp" "$SEAL/xdg/config/opencode" "$SEAL/xdg/state" "$SEAL/xdg/data" "$SEAL/xdg/cache"
  env -i \
    PATH="/usr/bin:/bin:/usr/sbin:/sbin" \
    HOME="$SEAL/home" \
    TMPDIR="$SEAL/tmp" \
    RUNE_DIRS_ROOT="$SEAL" \
    OPENCODE_RUNE_HOME="$SEAL" \
    XDG_CONFIG_HOME="$SEAL/xdg/config" \
    XDG_STATE_HOME="$SEAL/xdg/state" \
    XDG_DATA_HOME="$SEAL/xdg/data" \
    XDG_CACHE_HOME="$SEAL/xdg/cache" \
    OPENCODE_CONFIG_DIR="$SEAL/xdg/config/opencode" \
    OPENCODE_RUNE_OTEL=0 \
    OPENCODE_BROWSER_MOCK_KEYCHAIN=1 \
    OPENCODE_RUNE_HOLD_UPDATER_DORMANT=1 \
    RUNE_FRAME_LOG="$WORK/runs/frame-$IDX.jsonl" \
    OPENCODE_PERF_FRAMES="$WORK/runs/perf-$IDX.jsonl" \
    "$BIN" \
    --fixture "$WORK/workload/fixture.json" \
    --scene streaming \
    --tab-layout vertical \
    --script "$WORK/workload/script.json" \
    --size 1440x900 \
    --scale 2 \
    --theme dark \
    --frames "$FRAMES" \
    --fps "$FPS" \
    > "$WORK/runs/run-$IDX.log" 2>&1 || {
      cat "$WORK/runs/run-$IDX.log" >&2 || true
      echo "bench-streaming: run $IDX failed" >&2
      exit 1
    }
  if grep -q '^rune: region .* was reused' "$WORK/runs/run-$IDX.log"; then
    grep '^rune: region .* was reused' "$WORK/runs/run-$IDX.log" >&2 || true
    echo "bench-streaming: REGION_WARNINGS detected in run $IDX" >&2
    exit 1
  fi
done

SUM_ARGS=("$WORK/runs" "--warmup" "$WARMUP" "--steady-from" "$STEADY_FROM")
if [ "${#GATE_ARGS[@]}" -gt 0 ]; then
  SUM_ARGS+=("${GATE_ARGS[@]}")
fi
bash "$ROOT/scripts/guardrails/run-js.sh" "$ROOT/perf/streaming-workload.mjs" summarize "${SUM_ARGS[@]}"