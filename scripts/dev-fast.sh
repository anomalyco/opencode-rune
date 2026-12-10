#!/usr/bin/env bash
# Fast edit-compile-run loop for OpenCode (Rune) on macOS/Linux.
# Uses the `dev-fast` profile (no DWARF, 64 codegen units, `rune` at -O2), skips optional stories
# and the office feature crate via `--no-default-features --features knobs`, and enables plugin hot reload.
#
# Usage:
#   scripts/dev-fast.sh [app args...]
#   OPENCODE_DEV_OFFICE=1 scripts/dev-fast.sh [app args...]
#   OPENCODE_DEV_SCCACHE=1 scripts/dev-fast.sh [app args...]
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd -P)"
cd "$ROOT"

FEATURES="knobs"
if [ "${OPENCODE_DEV_OFFICE:-0}" = "1" ]; then
  FEATURES="knobs,office"
fi

CARGO_ARGS=(run --profile dev-fast -p opencode-desktop --no-default-features --features "$FEATURES")

if [ "${OPENCODE_DEV_SCCACHE:-0}" = "1" ]; then
  # Honor explicit empty SCCACHE_BASEDIRS opt-out; otherwise include the canonical physical root.
  if [ -z "${SCCACHE_BASEDIRS+x}" ]; then
    export SCCACHE_BASEDIRS="$ROOT"
  elif [ -n "$SCCACHE_BASEDIRS" ]; then
    case ":$SCCACHE_BASEDIRS:" in
      *":$ROOT:"*) ;;
      *) export SCCACHE_BASEDIRS="$ROOT:$SCCACHE_BASEDIRS" ;;
    esac
  fi

  # Keep CARGO_MANIFEST_DIR & CARGO_MANIFEST_PATH verbatim so live plugins stay worktree-local.
  VERBATIM="${SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS:-}"
  for req in CARGO_MANIFEST_DIR CARGO_MANIFEST_PATH; do
    case ",$VERBATIM," in
      *",$req,"*) ;;
      *) VERBATIM="${VERBATIM:+$VERBATIM,}$req" ;;
    esac
  done
  export SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS="$VERBATIM"

  if [ -n "${RUSTFLAGS+x}" ] || [ -n "${CARGO_ENCODED_RUSTFLAGS+x}" ]; then
    echo "dev-fast: RUSTFLAGS or CARGO_ENCODED_RUSTFLAGS is set; skipping --remap-path-prefix injection." >&2
  else
    HOST_TRIPLE="$(rustc -vV | sed -n 's/^host: //p')"
    RF_VAR="CARGO_TARGET_$(printf '%s' "$HOST_TRIPLE" | tr '[:lower:]-.' '[:upper:]__')_RUSTFLAGS"
    if [ -n "${!RF_VAR+x}" ]; then
      echo "dev-fast: $RF_VAR is set; skipping --remap-path-prefix injection." >&2
    else
      # Escape backslashes and double quotes for a TOML basic string inside a 1-element array.
      ESCAPED_ROOT="$(printf '%s' "$ROOT" | sed 's/\\/\\\\/g; s/"/\\"/g')"
      CARGO_ARGS+=(--config "target.${HOST_TRIPLE}.rustflags=[\"--remap-path-prefix=${ESCAPED_ROOT}=/w\"]")
    fi
  fi
fi

exec cargo "${CARGO_ARGS[@]}" -- --live --plugin-hot "$@"
