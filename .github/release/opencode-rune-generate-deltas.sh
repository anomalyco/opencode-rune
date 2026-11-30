#!/usr/bin/env bash
# Generates signed-to-signed binary delta patches (ocpatch-v1) from up to the last K=4 distinct
# published releases to the newly signed desktop bundles for macOS (arm64, x64) and Windows
# (x64, arm64).
#
# Runs bidiff + Zstd level 19 ONCE per (platform, prior release) pair, self-verifies the
# reconstructed tree byte-for-byte, and attaches ocpatch-v1 entries to BOTH the primary
# `<target>-zst` (`.tar.zst`) target and the legacy `<target>` (`.zip`) target via fast
# `update-delta reheader` (rewriting only the JSON header without recompressing).
#
# Runs in an unprivileged job (no release environment, secrets, or id-token). Individual history
# fetch or diff failures are logged and skipped so transient history issues never block a release.
set -euo pipefail

: "${RELEASE:?RELEASE base URL required}"
: "${CHANNEL:?CHANNEL required}"
: "${VERSION:?VERSION required}"
: "${UPDATE_DELTA_BIN:?path to update-delta binary required}"
: "${MACOS_DIR:?path to downloaded signed macos artifacts required}"
: "${WINDOWS_DIR:?path to downloaded signed windows artifacts required}"
: "${OUT_DIR:?output directory required}"

RELEASE=${RELEASE%/}
ORIGIN=${RELEASE%/release}
HISTORY_COUNT=${DELTA_HISTORY_COUNT:-4}
MAX_SCAN=${DELTA_MAX_SCAN:-32}
MAX_PERCENT=${DELTA_MAX_PERCENT:-75}
ZSTD_LEVEL=${DELTA_ZSTD_LEVEL:-19}
PARTITIONS=${DELTA_PARTITIONS:-4}
SEMVER_RE='^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-(((0|[1-9][0-9]*)|[0-9]*[a-zA-Z-][0-9a-zA-Z-]*)(\.((0|[1-9][0-9]*)|[0-9]*[a-zA-Z-][0-9a-zA-Z-]*))*))?$'

log() { echo "deltas: $*" >&2; }

if command -v sha256sum > /dev/null; then
  sha256_of() { sha256sum < "$1" | cut -d' ' -f1; }
elif command -v shasum > /dev/null; then
  sha256_of() { shasum -a 256 < "$1" | cut -d' ' -f1; }
else
  log "needs sha256sum or shasum"; exit 1
fi
size_of() { wc -c < "$1" | tr -d ' '; }

mkdir -p "$OUT_DIR"
manifest_out="$OUT_DIR/patches-manifest.json"
printf '{}\n' > "$manifest_out"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

current_json="$work/current.json"
if ! curl -fsS --retry 3 "$RELEASE/opencode/desktop-rune/$CHANNEL.json" -o "$current_json"; then
  log "no live $CHANNEL manifest yet; skipping delta generation"
  exit 0
fi

latest_seq=$(jq -r '.sequence // empty' "$current_json" 2>/dev/null || true)
if [ -z "$latest_seq" ] || ! [[ "$latest_seq" =~ ^[0-9]+$ ]]; then
  log "could not read sequence from live manifest; skipping delta generation"
  exit 0
fi

history_files=()
seq=$latest_seq
scanned=0
while [ "$seq" -ge 1 ] && [ "$scanned" -lt "$MAX_SCAN" ]; do
  hist="$work/history-$seq.json"
  scanned=$((scanned + 1))
  if curl -fsS --retry 3 "$RELEASE/opencode/history/desktop-rune/$CHANNEL/$seq.json" -o "$hist"; then
    hist_ver=$(jq -r '.release.version // empty' "$hist" 2>/dev/null || true)
    if [ -n "$hist_ver" ] && [ "$hist_ver" != "$VERSION" ]; then
      history_files+=("$hist")
    fi
  else
    log "could not fetch history sequence $seq; stopping lookback"
    break
  fi
  seq=$((seq - 1))
done

if [ "${#history_files[@]}" -eq 0 ]; then
  log "no prior releases found for delta generation"
  exit 0
fi

log "scanned ${#history_files[@]} history manifest(s); selecting up to $HISTORY_COUNT distinct base release(s) per platform"

resolve_download_url() {
  local raw=$1
  case "$raw" in
    https://*) printf '%s\n' "$raw" ;;
    /release/*) printf '%s%s\n' "$ORIGIN" "$raw" ;;
    *) return 1 ;;
  esac
}

zip_has_appledouble() {
  local zip_path=$1 list_file=$2
  if unzip -Z1 "$zip_path" > "$list_file" 2>/dev/null && grep -q '^__MACOSX/' "$list_file"; then
    rm -f "$list_file"
    return 0
  fi
  rm -f "$list_file"
  return 1
}

unpack_bundle_root() {
  local base_target=$1 archive_path=$2 dest=$3
  mkdir -p "$dest"
  case "$archive_path" in
    *.tar.zst)
      tar --zstd -xf "$archive_path" -C "$dest" || return 1
      ;;
    *.zip)
      if [[ "$base_target" == macos-* ]] && zip_has_appledouble "$archive_path" "$dest.ziplist"; then
        log "$base_target: $archive_path contains __MACOSX AppleDouble entries; skipping to preserve xattrs"
        return 1
      fi
      unzip -q "$archive_path" -d "$dest" || return 1
      ;;
    *)
      log "$base_target: unsupported archive extension $archive_path"
      return 1
      ;;
  esac
  case "$base_target" in
    macos-*)
      local apps=()
      while IFS= read -r -d '' app; do apps+=("$app"); done < <(find "$dest" -maxdepth 1 -type d -name '*.app' -print0)
      if [ "${#apps[@]}" -ne 1 ]; then
        log "$base_target: expected 1 .app in $archive_path, found ${#apps[@]}"
        return 1
      fi
      printf '%s\n' "${apps[0]}"
      ;;
    windows-*)
      if [ ! -f "$dest/opencode-desktop.exe" ]; then
        log "$base_target: unpacked archive $archive_path lacks opencode-desktop.exe"
        return 1
      fi
      printf '%s\n' "$dest"
      ;;
    *)
      return 1
      ;;
  esac
}

verify_trees_match() {
  local expected_dir=$1 actual_dir=$2
  python3 - "$expected_dir" "$actual_dir" <<'PY'
import hashlib, os, stat, sys

def snapshot(root):
    out = {}
    for cur, dirs, files in os.walk(root):
        dirs.sort()
        files.sort()
        for name in dirs:
            full = os.path.join(cur, name)
            rel = os.path.relpath(full, root).replace(os.sep, "/")
            if os.path.islink(full):
                out[rel] = ("symlink", os.readlink(full))
        for name in files:
            full = os.path.join(cur, name)
            rel = os.path.relpath(full, root).replace(os.sep, "/")
            st = os.lstat(full)
            if stat.S_ISLNK(st.st_mode):
                out[rel] = ("symlink", os.readlink(full))
            else:
                h = hashlib.sha256()
                with open(full, "rb") as f:
                    for chunk in iter(lambda: f.read(65536), b""):
                        h.update(chunk)
                exec_bit = bool(st.st_mode & 0o111)
                out[rel] = ("file", st.st_size, h.hexdigest(), exec_bit)
    return out

exp = snapshot(sys.argv[1])
act = snapshot(sys.argv[2])
if exp != act:
    print(f"tree mismatch: expected {len(exp)} entries, got {len(act)}", file=sys.stderr)
    sys.exit(1)
PY
}

append_patch() {
  local target=$1 from_sha=$2 from_ver=$3 filename=$4 patch_size=$5 patch_sha=$6
  local tmp="$work/manifest.tmp.json"
  jq \
    --arg target "$target" \
    --arg from_sha256 "$from_sha" \
    --arg from_version "$from_ver" \
    --arg format "ocpatch-v1" \
    --arg file "$filename" \
    --argjson size "$patch_size" \
    --arg sha256 "$patch_sha" \
    '.[$target] = ((.[$target] // []) + [{
      from_sha256: $from_sha256,
      from_version: $from_version,
      format: $format,
      file: $file,
      size: $size,
      sha256: $sha256
    }])' "$manifest_out" > "$tmp"
  mv "$tmp" "$manifest_out"
}

for base_target in macos-arm64 macos-x64 windows-x64 windows-arm64; do
  zst_target="${base_target}-zst"
  case "$base_target" in
    macos-*)
      arch=${base_target#macos-}
      stem="$MACOS_DIR/sign-opencode-rune-macos-$arch/OpenCode-Rune-$VERSION-macos-$arch"
      ;;
    windows-*)
      arch=${base_target#windows-}
      stem="$WINDOWS_DIR/sign-opencode-rune-windows/OpenCode-Rune-$VERSION-windows-$arch"
      ;;
  esac
  new_zip="$stem.zip"
  new_zst="$stem.tar.zst"
  if [ ! -f "$new_zst" ] && [ ! -f "$new_zip" ]; then
    log "$base_target: missing signed archives ($new_zst / $new_zip); skipping"
    continue
  fi

  has_new_zst=0
  new_zst_sha=""
  new_zst_size=0
  if [ -f "$new_zst" ]; then
    has_new_zst=1
    new_zst_sha=$(sha256_of "$new_zst")
    new_zst_size=$(size_of "$new_zst")
  fi

  has_new_zip=0
  new_zip_sha=""
  new_zip_size=0
  if [ -f "$new_zip" ]; then
    if [[ "$base_target" == macos-* ]] && zip_has_appledouble "$new_zip" "$work/new-$base_target.ziplist"; then
      log "$base_target: $new_zip contains __MACOSX AppleDouble entries; skipping zip-target patches"
    else
      has_new_zip=1
      new_zip_sha=$(sha256_of "$new_zip")
      new_zip_size=$(size_of "$new_zip")
    fi
  fi

  if [ "$has_new_zst" = 1 ]; then
    new_root=$(unpack_bundle_root "$base_target" "$new_zst" "$work/new/$base_target") || continue
  elif [ "$has_new_zip" = 1 ]; then
    new_root=$(unpack_bundle_root "$base_target" "$new_zip" "$work/new/$base_target") || continue
  else
    continue
  fi

  # Pre-scan history to detect any version mapped to multiple distinct SHAs on either target.
  declare -A ver_zst_sha=()
  declare -A ver_zip_sha=()
  declare -A ambiguous_ver=()
  for hist in "${history_files[@]}"; do
    hv=$(jq -r '.release.version // empty' "$hist" 2>/dev/null) || continue
    [[ "$hv" =~ $SEMVER_RE ]] && [ "${#hv}" -le 128 ] || continue
    hz=$(jq -r --arg t "$zst_target" '.release.targets[$t].sha256 // empty' "$hist" 2>/dev/null) || hz=""
    hp=$(jq -r --arg t "$base_target" '.release.targets[$t].sha256 // empty' "$hist" 2>/dev/null) || hp=""
    if [[ "$hz" =~ ^[0-9a-f]{64}$ ]]; then
      if [ -n "${ver_zst_sha[$hv]:-}" ] && [ "${ver_zst_sha[$hv]}" != "$hz" ]; then
        ambiguous_ver["$hv"]=1
      else
        ver_zst_sha["$hv"]="$hz"
      fi
    fi
    if [[ "$hp" =~ ^[0-9a-f]{64}$ ]]; then
      if [ -n "${ver_zip_sha[$hv]:-}" ] && [ "${ver_zip_sha[$hv]}" != "$hp" ]; then
        ambiguous_ver["$hv"]=1
      else
        ver_zip_sha["$hv"]="$hp"
      fi
    fi
  done

  seen_vers=" $VERSION "
  seen_zst_shas=" $new_zst_sha "
  seen_zip_shas=" $new_zip_sha "
  generated=0
  for hist in "${history_files[@]}"; do
    [ "$generated" -lt "$HISTORY_COUNT" ] || break
    from_ver=$(jq -r '.release.version // empty' "$hist" 2>/dev/null) || continue
    [[ "$from_ver" =~ $SEMVER_RE ]] && [ "${#from_ver}" -le 128 ] || continue
    if [ -n "${ambiguous_ver[$from_ver]:-}" ]; then
      log "$base_target: skipping ambiguous version $from_ver (multiple SHAs in history)"
      continue
    fi
    case "$seen_vers" in *" $from_ver "*) continue ;; esac

    old_zst_sha=$(jq -r --arg t "$zst_target" '.release.targets[$t].sha256 // empty' "$hist" 2>/dev/null) || old_zst_sha=""
    old_zst_url=$(jq -r --arg t "$zst_target" '.release.targets[$t].url // empty' "$hist" 2>/dev/null) || old_zst_url=""
    old_zip_sha=$(jq -r --arg t "$base_target" '.release.targets[$t].sha256 // empty' "$hist" 2>/dev/null) || old_zip_sha=""
    old_zip_url=$(jq -r --arg t "$base_target" '.release.targets[$t].url // empty' "$hist" 2>/dev/null) || old_zip_url=""
    [[ "$old_zst_sha" =~ ^[0-9a-f]{64}$ ]] || { old_zst_sha=""; old_zst_url=""; }
    [[ "$old_zip_sha" =~ ^[0-9a-f]{64}$ ]] || { old_zip_sha=""; old_zip_url=""; }

    # Prefer downloading the smaller prior .tar.zst when published; fall back to .zip for pre-#1747 history.
    dl_sha="" dl_url="" dl_ext=""
    if [ -n "$old_zst_sha" ] && [ -n "$old_zst_url" ]; then
      dl_sha="$old_zst_sha"; dl_url="$old_zst_url"; dl_ext="tar.zst"
    elif [ -n "$old_zip_sha" ] && [ -n "$old_zip_url" ]; then
      dl_sha="$old_zip_sha"; dl_url="$old_zip_url"; dl_ext="zip"
    else
      continue
    fi

    # Determine from_sha256 for the -zst target (uses prior -zst sha when present, else prior .zip sha
    # so users upgrading from a pre-#1747 .zip build still match from_sha256 directly on -zst).
    zst_from_sha="${old_zst_sha:-$old_zip_sha}"
    want_zst=0
    if [ "$has_new_zst" = 1 ] && [ -n "$zst_from_sha" ]; then
      case "$seen_zst_shas" in *" $zst_from_sha "*) ;; *) want_zst=1 ;; esac
    fi
    want_zip=0
    if [ "$has_new_zip" = 1 ] && [ -n "$old_zip_sha" ]; then
      case "$seen_zip_shas" in *" $old_zip_sha "*) ;; *) want_zip=1 ;; esac
    fi
    if [ "$want_zst" = 0 ] && [ "$want_zip" = 0 ]; then
      continue
    fi

    download_url=$(resolve_download_url "$dl_url") || {
      log "$base_target: unsupported URL $dl_url for $from_ver; skipping"
      continue
    }
    seen_vers="$seen_vers$from_ver "

    old_archive="$work/old-$base_target-${dl_sha:0:12}.$dl_ext"
    if ! curl -fsS --retry 3 "$download_url" -o "$old_archive"; then
      log "$base_target: failed to download prior release $from_ver ($download_url); skipping"
      rm -f "$old_archive"
      continue
    fi
    actual_old_sha=$(sha256_of "$old_archive")
    if [ "$actual_old_sha" != "$dl_sha" ]; then
      log "$base_target: prior release $from_ver SHA-256 mismatch ($actual_old_sha != $dl_sha); skipping"
      rm -f "$old_archive"
      continue
    fi

    old_extract="$work/old-$base_target-${dl_sha:0:12}"
    if ! old_root=$(unpack_bundle_root "$base_target" "$old_archive" "$old_extract"); then
      rm -rf "$old_archive" "$old_extract"
      continue
    fi
    rm -f "$old_archive"

    # Compute the compressed bidiff payload ONCE, targeting -zst (or .zip if -zst is absent).
    primary_from="" primary_to=""
    if [ "$want_zst" = 1 ]; then
      primary_from="$zst_from_sha"; primary_to="$new_zst_sha"
    else
      primary_from="$old_zip_sha"; primary_to="$new_zip_sha"
    fi
    base_patch="$work/base-$base_target-${dl_sha:0:12}.ocpatch"
    verify_dir="$work/verify-$base_target-${dl_sha:0:12}"

    if "$UPDATE_DELTA_BIN" diff "$old_root" "$new_root" "$base_patch" \
        --from-sha256 "$primary_from" \
        --to-sha256 "$primary_to" \
        --level "$ZSTD_LEVEL" \
        --partitions "$PARTITIONS" \
        --chunk-mb 4; then
      if "$UPDATE_DELTA_BIN" apply "$old_root" "$base_patch" "$verify_dir" --expect-from-sha256 "$primary_from" --expect-to-sha256 "$primary_to" \
          && verify_trees_match "$new_root" "$verify_dir"; then
        added_any=0

        if [ "$want_zst" = 1 ]; then
          zst_name="OpenCode-Rune-$from_ver-to-$VERSION-$zst_target.ocpatch"
          zst_path="$OUT_DIR/$zst_name"
          cp "$base_patch" "$zst_path"
          zst_psize=$(size_of "$zst_path")
          zst_psha=$(sha256_of "$zst_path")
          if [ $((zst_psize * 100)) -ge $((new_zst_size * MAX_PERCENT)) ]; then
            log "$zst_target ($from_ver -> $VERSION): patch ($zst_psize B) >= ${MAX_PERCENT}% of tar.zst ($new_zst_size B); skipping"
            rm -f "$zst_path"
          elif [ "$zst_psha" = "$new_zst_sha" ] || [ "$zst_psha" = "$zst_from_sha" ]; then
            log "$zst_target ($from_ver -> $VERSION): degenerate patch digest; skipping"
            rm -f "$zst_path"
          else
            pct=$((zst_psize * 100 / new_zst_size))
            log "$zst_target ($from_ver -> $VERSION): $zst_name ($zst_psize B, ${pct}% of tar.zst $new_zst_size B) verified"
            append_patch "$zst_target" "$zst_from_sha" "$from_ver" "$zst_name" "$zst_psize" "$zst_psha"
            seen_zst_shas="$seen_zst_shas$zst_from_sha "
            added_any=1
          fi
        fi

        if [ "$want_zip" = 1 ]; then
          zip_name="OpenCode-Rune-$from_ver-to-$VERSION-$base_target.ocpatch"
          zip_path="$OUT_DIR/$zip_name"
          zip_ok=1
          if [ "$want_zst" = 1 ]; then
            if ! "$UPDATE_DELTA_BIN" reheader "$base_patch" "$zip_path" --from-sha256 "$old_zip_sha" --to-sha256 "$new_zip_sha" || ! "$UPDATE_DELTA_BIN" inspect "$zip_path" >/dev/null; then
              log "$base_target ($from_ver -> $VERSION): reheader failed; skipping zip patch"
              rm -f "$zip_path"
              zip_ok=0
            fi
          else
            cp "$base_patch" "$zip_path" || zip_ok=0
          fi
          if [ "$zip_ok" = 1 ]; then
            zip_psize=$(size_of "$zip_path")
            zip_psha=$(sha256_of "$zip_path")
            if [ $((zip_psize * 100)) -ge $((new_zip_size * MAX_PERCENT)) ]; then
              log "$base_target ($from_ver -> $VERSION): patch ($zip_psize B) >= ${MAX_PERCENT}% of zip ($new_zip_size B); skipping"
              rm -f "$zip_path"
            elif [ "$zip_psha" = "$new_zip_sha" ] || [ "$zip_psha" = "$old_zip_sha" ]; then
              log "$base_target ($from_ver -> $VERSION): degenerate patch digest; skipping"
              rm -f "$zip_path"
            else
              pct=$((zip_psize * 100 / new_zip_size))
              log "$base_target ($from_ver -> $VERSION): $zip_name ($zip_psize B, ${pct}% of zip $new_zip_size B) verified"
              append_patch "$base_target" "$old_zip_sha" "$from_ver" "$zip_name" "$zip_psize" "$zip_psha"
              seen_zip_shas="$seen_zip_shas$old_zip_sha "
              added_any=1
            fi
          fi
        fi

        if [ "$added_any" = 1 ]; then
          generated=$((generated + 1))
        fi
      else
        log "$base_target ($from_ver -> $VERSION): apply or tree verification failed; discarding patch"
      fi
    else
      log "$base_target ($from_ver -> $VERSION): diff failed; skipping"
    fi
    rm -rf "$base_patch" "$old_extract" "$verify_dir"
  done
  unset ver_zst_sha ver_zip_sha ambiguous_ver
  rm -rf "$work/new/$base_target"
done

log "delta manifest written to $manifest_out"
