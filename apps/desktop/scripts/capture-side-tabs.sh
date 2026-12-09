#!/bin/sh
# Stills of the grouped side tabs (`⌘⇧K › Side tabs`): every Filter field and Group labels look,
# the list's edge fades at its top, middle and end, and the whole window, dark and light, at 2x.
# Scene snaps draw the whole window (`--crop` doesn't apply); crop the sidebar's 504 px after.
# `hivemind run --kind render --fetch captures/side-tabs -- sh apps/desktop/scripts/capture-side-tabs.sh`
set -eu
case "$(hostname)" in *Studio*) echo "refusing on $(hostname)" >&2; exit 75;; esac
OUT=${LEASE_OUT:-captures/side-tabs}
mkdir -p "$OUT"
cargo build --locked -p opencode-desktop
TARGET=$(cargo metadata --format-version 1 --no-deps | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')
BIN="$TARGET/debug/opencode-desktop"
COMMON="--fixture apps/desktop/assets/fixture.json --size 1280x820 --scale 2"
# Scrolls the tab list, then leaves the pointer over the chat so no tab shows its hover card.
scroll() { printf '{"events":[{"t":0.3,"type":"move","x":120,"y":520},{"t":0.4,"type":"scroll","x":120,"y":520,"dy":%s,"dur":0.2},{"t":0.9,"type":"move","x":1000,"y":420}]}' "$1" > "$OUT/scroll-$1.json"; echo "$OUT/scroll-$1.json"; }
# A swipe's dy moves the content: negative scrolls down the list.
MID=$(scroll -120); END=$(scroll -6000)
shot() { name=$1; theme=$2; shift 2; "$BIN" $COMMON --scene sidebar-tab-groups-many --theme "$theme" --at 1.4 "$@" --snap "$OUT/$name-$theme.png"; }
# Sidebar sections: Section end on two adjacent sections over loose tabs; each multi-select knob
# on four picks (a run of three and one apart). `SECTIONS_ONLY=1` runs just these.
sec() { name=$1; scene=$2; theme=$3; shift 3; "$BIN" $COMMON --scene "$scene" --theme "$theme" --at 1.4 "$@" --snap "$OUT/$name-$theme.png"; }
for theme in dark light; do
  sec end-spacing sidebar-sections-ends $theme
  sec end-divider sidebar-sections-ends $theme --knob "Section end=Divider"
  sec end-even sidebar-sections-ends $theme --knob "Section end=Divider + even spacing"
  sec end-label sidebar-sections-ends $theme --knob "Section end=Label only"
  sec pick-today sidebar-sections-picked $theme
  sec fill-faint sidebar-sections-picked $theme --knob "Selection fill=Neutral faint"
  sec fill-hairline sidebar-sections-picked $theme --knob "Selection fill=Neutral + hairline"
  sec fill-accent sidebar-sections-picked $theme --knob "Selection fill=Accent tint"
  sec fill-tick sidebar-sections-picked $theme --knob "Selection fill=Left tick"
  sec shape-merged sidebar-sections-picked $theme --knob "Selection shape=Merged runs"
  sec shape-flush sidebar-sections-picked $theme --knob "Selection shape=Flush rows"
  sec bar-compact sidebar-sections-picked $theme --knob "Group bar=Compact chip"
  sec bar-inline sidebar-sections-picked $theme --knob "Group bar=Inline"
done
[ "${SECTIONS_ONLY:-}" ] && { ls -la "$OUT"; exit 0; }
for theme in dark light; do
  shot before $theme
  [ "${FADES_ONLY:-}" ] && { shot fade-mid $theme --pointer --script "$MID"; shot fade-end $theme --pointer --script "$END"; continue; }
  shot fade-mid $theme --pointer --script "$MID"
  shot fade-end $theme --pointer --script "$END"
  for f in "Inline row" Underline Well; do
    n=$(echo "$f" | tr 'A-Z ' 'a-z-')
    shot "filter-$n" $theme --knob "Filter field=$f"
    shot "filter-$n-menus" $theme --knob "Filter field=$f" --knob "Grouping menu=In menus"
  done
  shot filter-today-menus $theme --knob "Grouping menu=In menus"
  shot filter-on-demand $theme --knob "Filter field=On demand"
  "$BIN" $COMMON --scene sidebar-tab-groups-filtering --theme $theme --at 1.4 --knob "Filter field=On demand" --snap "$OUT/filter-on-demand-open-$theme.png"
  for l in Mono Dot "Muted tint" "Icon tint" "Left rule"; do
    n=$(echo "$l" | tr 'A-Z ' 'a-z-')
    shot "labels-$n" $theme --knob "Group labels=$l"
  done
  "$BIN" $COMMON --scene sidebar-tab-groups-many --theme $theme --at 1.4 --snap "$OUT/context-before-$theme.png"
  "$BIN" $COMMON --scene sidebar-tab-groups-many --theme $theme --at 1.4 --knob "Filter field=Inline row" --knob "Grouping menu=In menus" --knob "Group labels=Dot" --snap "$OUT/context-picks-$theme.png"
done
ls -la "$OUT"
