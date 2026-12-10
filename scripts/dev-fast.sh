#!/usr/bin/env bash
# Fast edit-compile-run loop for OpenCode (Rune) on macOS/Linux.
# Uses the `dev-fast` profile (`debug = 0` on workspace crates, 64 codegen units, `rune` at `-O2`),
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
  CARGO_HOME_DIR="${CARGO_HOME:-$HOME/.cargo}"
  CARGO_CFG=""
  if [ -f "$CARGO_HOME_DIR/config" ]; then
    CARGO_CFG="$CARGO_HOME_DIR/config"
  elif [ -f "$CARGO_HOME_DIR/config.toml" ]; then
    CARGO_CFG="$CARGO_HOME_DIR/config.toml"
  fi
  CFG_HAS_BASEDIRS="0"
  CFG_BASEDIRS=""
  CFG_HAS_VERBATIM="0"
  CFG_VERBATIM=""
  CFG_HAS_BUILD_RF="0"
  CFG_UNPARSEABLE="0"

  if [ -n "$CARGO_CFG" ]; then
    # Quote-aware TOML scan for [build].rustflags and [env].SCCACHE_BASEDIRS* (handles bare and
    # quoted TOML keys, strips # comments outside quotes, and flags inline tables / dotted keys
    # as unparseable instead of guessing).
    while IFS=$'\t' read -r k v; do
      case "$k" in
        HAS_BUILD_RF) CFG_HAS_BUILD_RF="1" ;;
        UNPARSEABLE)  CFG_UNPARSEABLE="1" ;;
        BASEDIRS)     CFG_HAS_BASEDIRS="1"; CFG_BASEDIRS="$v" ;;
        VERBATIM)     CFG_HAS_VERBATIM="1"; CFG_VERBATIM="$v" ;;
      esac
    done < <(awk '
      function strip_comment(s,    i, c, in_s, in_d, esc, out) {
        in_s = 0; in_d = 0; esc = 0; out = ""
        for (i = 1; i <= length(s); i++) {
          c = substr(s, i, 1)
          if (esc) { out = out c; esc = 0; continue }
          if (in_d && c == "\\") { out = out c; esc = 1; continue }
          if (!in_s && c == "\"") { in_d = !in_d; out = out c; continue }
          if (!in_d && c == "\x27") { in_s = !in_s; out = out c; continue }
          if (!in_s && !in_d && c == "#") { break }
          out = out c
        }
        gsub(/^[[:space:]]+|[[:space:]]+$/, "", out)
        return out
      }
      function unquote_key(k) {
        gsub(/^[[:space:]]+|[[:space:]]+$/, "", k)
        if (k ~ /^\x27[^\x27]*\x27$/ || k ~ /^"[^"\\]*"$/) {
          return substr(k, 2, length(k) - 2)
        }
        return k
      }
      function parse_toml_str(v,    body) {
        if (v ~ /^\x27[^\x27]*\x27$/) return substr(v, 2, length(v) - 2)
        if (v ~ /^"([^"\\]|\\.)*"$/) {
          body = substr(v, 2, length(v) - 2)
          gsub(/\\"/, "\"", body)
          gsub(/\\\\/, "\\", body)
          return body
        }
        return "\x01UNPARSEABLE"
      }
      {
        line = strip_comment($0)
        if (line == "") next
        if (line ~ /^\[[^\[\]]+\]$/) {
          hdr = substr(line, 2, length(line) - 2)
          if (hdr ~ /(SCCACHE_BASEDIRS|SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS|rustflags)/) {
            print "UNPARSEABLE\t1"
          }
          sec = unquote_key(hdr)
          next
        }
        eq = index(line, "=")
        if (eq > 0) {
          key = unquote_key(substr(line, 1, eq - 1))
          raw = substr(line, eq + 1); gsub(/^[[:space:]]+|[[:space:]]+$/, "", raw)
          if (sec == "build" && key == "rustflags") {
            print "HAS_BUILD_RF\t1"; next
          }
          if (sec == "env" && (key == "SCCACHE_BASEDIRS" || key == "SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS")) {
            val = parse_toml_str(raw)
            if (val == "\x01UNPARSEABLE") {
              print "UNPARSEABLE\t1"
            } else if (key == "SCCACHE_BASEDIRS") {
              print "BASEDIRS\t" val
            } else {
              print "VERBATIM\t" val
            }
            next
          }
        }
        if (line ~ /(SCCACHE_BASEDIRS|SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS|build["\x27]?[[:space:]]*\.[[:space:]]*["\x27]?rustflags)/) {
          print "UNPARSEABLE\t1"
        }
      }
    ' "$CARGO_CFG")
  fi

  EXPLICIT_EMPTY_BASEDIRS="0"
  if [ -n "${SCCACHE_BASEDIRS+x}" ] && [ -z "$SCCACHE_BASEDIRS" ]; then
    EXPLICIT_EMPTY_BASEDIRS="1"
  elif [ -z "${SCCACHE_BASEDIRS+x}" ] && [ "$CFG_HAS_BASEDIRS" = "1" ] && [ -z "$CFG_BASEDIRS" ]; then
    EXPLICIT_EMPTY_BASEDIRS="1"
  fi

  if [ "$CFG_UNPARSEABLE" = "1" ]; then
    echo "dev-fast: user Cargo config uses an inline table or unsupported TOML form for sccache/rustflags; skipping OPENCODE_DEV_SCCACHE injection to preserve settings." >&2
  elif [ "$EXPLICIT_EMPTY_BASEDIRS" = "1" ]; then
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
