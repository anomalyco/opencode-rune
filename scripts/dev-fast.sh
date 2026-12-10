#!/usr/bin/env bash
# Fast edit-compile-run loop for OpenCode (Rune) on macOS/Linux.
# Uses the `dev-fast` profile (debug = 0 on workspace crates, 64 codegen units, `rune` at -O2),
# skips optional stories and the office feature crate via `--no-default-features --features knobs`,
# and enables plugin hot reload.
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
  CARGO_CFG="${CARGO_HOME:-$HOME/.cargo}/config.toml"
  CFG_BASEDIRS=""
  CFG_VERBATIM=""
  CFG_HAS_BUILD_RF="0"
  if [ -f "$CARGO_CFG" ]; then
    CFG_BASEDIRS="$(awk -F= '/^[[:space:]]*\[env\]/{in_e=1;next} /^[[:space:]]*\[/{in_e=0} in_e && $1 ~ /^[[:space:]]*SCCACHE_BASEDIRS[[:space:]]*$/ {v=substr($0,index($0,"=")+1); gsub(/^[[:space:]]*["'\'']|["'\''][[:space:]]*$/,"",v); print v; exit}' "$CARGO_CFG" || true)"
    CFG_VERBATIM="$(awk -F= '/^[[:space:]]*\[env\]/{in_e=1;next} /^[[:space:]]*\[/{in_e=0} in_e && $1 ~ /^[[:space:]]*SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS[[:space:]]*$/ {v=substr($0,index($0,"=")+1); gsub(/^[[:space:]]*["'\'']|["'\''][[:space:]]*$/,"",v); print v; exit}' "$CARGO_CFG" || true)"
    if awk '/^[[:space:]]*\[build\]/{in_b=1;next} /^[[:space:]]*\[/{in_b=0} in_b && /^[[:space:]]*rustflags[[:space:]]*=/{found=1} END{exit !found}' "$CARGO_CFG"; then
      CFG_HAS_BUILD_RF="1"
    fi
  fi

  # Honor explicit empty SCCACHE_BASEDIRS opt-out (skip both basedir and /w remap).
  if [ -n "${SCCACHE_BASEDIRS+x}" ] && [ -z "$SCCACHE_BASEDIRS" ]; then
    echo "dev-fast: SCCACHE_BASEDIRS is explicitly empty; skipping basedir and --remap-path-prefix injection." >&2
  else
    BASEDIRS="$ROOT"
    for src in "${SCCACHE_BASEDIRS:-}" "$CFG_BASEDIRS"; do
      [ -z "$src" ] && continue
      IFS=':' read -r -a parts <<< "$src"
      for p in "${parts[@]}"; do
        [ -z "$p" ] && continue
        case ":$BASEDIRS:" in
          *":$p:"*) ;;
          *) BASEDIRS="$BASEDIRS:$p" ;;
        esac
      done
    done
    export SCCACHE_BASEDIRS="$BASEDIRS"

    # Merge shell + Cargo [env] verbatim env-deps and ensure CARGO_MANIFEST_DIR/PATH stay verbatim.
    VERBATIM=""
    for src in "${SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS:-}" "$CFG_VERBATIM" "CARGO_MANIFEST_DIR,CARGO_MANIFEST_PATH"; do
      [ -z "$src" ] && continue
      IFS=',' read -r -a items <<< "$src"
      for item in "${items[@]}"; do
        item="$(printf '%s' "$item" | sed 's/^[[:space:]]*//; s/[[:space:]]*$//')"
        [ -z "$item" ] && continue
        case ",$VERBATIM," in
          *",$item,"*) ;;
          *) VERBATIM="${VERBATIM:+$VERBATIM,}$item" ;;
        esac
      done
    done
    export SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS="$VERBATIM"

    if [ -n "${RUSTFLAGS+x}" ] || [ -n "${CARGO_ENCODED_RUSTFLAGS+x}" ] || [ -n "${CARGO_BUILD_RUSTFLAGS+x}" ] || [ "$CFG_HAS_BUILD_RF" = "1" ]; then
      echo "dev-fast: RUSTFLAGS / CARGO_ENCODED_RUSTFLAGS / build.rustflags is set; skipping --remap-path-prefix injection." >&2
    else
      HOST_TRIPLE="$(rustc -vV | sed -n 's/^host: //p')"
      RF_VAR="CARGO_TARGET_$(printf '%s' "$HOST_TRIPLE" | tr '[:lower:]-.' '[:upper:]__')_RUSTFLAGS"
      if [ -n "${!RF_VAR+x}" ]; then
        echo "dev-fast: $RF_VAR is set; skipping --remap-path-prefix injection." >&2
      else
        ESCAPED_ROOT="$(printf '%s' "$ROOT" | sed 's/\\/\\\\/g; s/"/\\"/g')"
        CARGO_ARGS+=(--config "target.${HOST_TRIPLE}.rustflags=[\"--remap-path-prefix=${ESCAPED_ROOT}=/w\"]")
      fi
    fi
  fi
fi

exec cargo "${CARGO_ARGS[@]}" -- --live --plugin-hot "$@"
