// Unified Context tab in OpenCode v2 / Anomaly design language:
//   1. Header + full-window ShareBar with `opencode.ai/data` 2x2 dot-matrix headroom & 85% needle tick
//   2. Compact proportional Map inside a recessed 2px-padded `surface-1` tray (concentric radii, top sheen, 1-level zoom)
//   3. Compact temporal strip (`Added` zero-gridline dot-masked bars | `Total` cumulative 1.5px area curve)
//   4. Full granular Ledger (`Session` vs `Setup & rules`), synchronized cross-highlighting + inline drilldown
//
// Design motifs unified from: `plugins/usage/view.js`, `opencode.ai/data`, `anomalyco/opencode-console`, `anoma.ly/hex`.

const ui = require("@opencode/ui");
const json = require("./json");
const palette = require("./palette");
const sprites = require("./sprites");
const analyze = require("./analyze");

const LINE = Object.freeze({ size: 13, weight: "regular", lineHeight: 16, tracking: -0.04 });
const LINE_MED = Object.freeze({ size: 13, weight: "medium", lineHeight: 16, tracking: -0.04 });
const SUB = Object.freeze({ size: 12, weight: "regular", lineHeight: 16, tracking: -0.02 });
const MICRO = Object.freeze({ size: 11, weight: "regular", lineHeight: 14, tracking: 0.02 });
const DIVIDER = Object.freeze({ w: "full", h: 0.5, fill: "border-weak" });
const DIVIDER_STRONG = Object.freeze({ w: "full", h: 0.5, fill: "border-base" });

const SESSION_IDS = ["compaction", "shell", "agents", "codemode", "files", "media", "chat", "reasoning", "notices"];
const SETUP_IDS = ["skills", "cm_catalog", "mcp", "agents_local", "agents_global", "baseline"];

// Canonical Desktop icons from `rune_theme_opencode::icons::ALL` (matching `plugins/details/lists.js` & timeline).
const CAT_ICON = Object.freeze({
    shell: "console",
    agents: "branch-out",
    codemode: "code",
    files: "file-document",
    chat: "speech-bubble",
    reasoning: "brain",
    skills: "graduation-cap",
    cm_catalog: "bullet-list",
    mcp: "mcp",
    agents_local: "folder",
    agents_global: "globe",
    baseline: "sliders",
    media: "photo",
    compaction: "archive",
    notices: "info",
    unattributed: "outline-dots",
});

function compact(arr) {
    const out = [];
    for (let i = 0; i < arr.length; i++) if (arr[i]) out.push(arr[i]);
    return out;
}

function rText(text, w, props) {
    return ui.row({ w, justify: "end", align: "center", shrink: false }, [ui.text(text, props)]);
}

function inlineDot() {
    return ui.box({ w: 2, h: 2, center: true, shrink: false }, [
        ui.box({ w: 2, h: 2, radius: 1, fill: "icon-weak" }),
    ]);
}

function modeBtn(view, key, label, active, onPress) {
    return ui.row(
        {
            key,
            role: "button",
            h: 18,
            px: 4,
            align: "center",
            radius: 3,
            opacity: active ? 0.92 : 0.48,
            hover: "surface-hover",
            hoverTransition: 0.18,
            label,
            onPress: view.Handler(onPress),
        },
        [
            ui.text(label, {
                size: 11,
                weight: active ? "medium" : "regular",
                lineHeight: 14,
                color: active ? "text-muted" : "text-faint",
                noWrap: true,
            }),
        ]
    );
}

// Stealthy bare whisper hint beside row labels (no pill box, no loud badge color).
function subtleHint(text) {
    return ui.text(text, {
        size: 11,
        weight: "regular",
        lineHeight: 16,
        tracking: -0.02,
        tabular: true,
        color: "text-faint",
        opacity: 0.72,
        noWrap: true,
    });
}

function isHoverEnter(ev) {
    if (typeof ev === "boolean") return ev;
    if (ev && typeof ev === "object") {
        if (typeof ev.hovered === "boolean") return ev.hovered;
        if (typeof ev.entered === "boolean") return ev.entered;
        if (typeof ev.inside === "boolean") return ev.inside;
        if (typeof ev.over === "boolean") return ev.over;
        if (typeof ev.hover === "boolean") return ev.hover;
        if (ev.kind === "hover-enter" || ev.kind === "enter") return true;
        if (ev.kind === "hover-leave" || ev.kind === "leave") return false;
    }
    return false;
}

const SMALL_KEY = "__small";
const HOVER_LEAVE_MS = 115;

function cancelHoverLeave(env) {
    if (env.state.hoverTimer != null) {
        clearTimeout(env.state.hoverTimer);
        env.state.hoverTimer = null;
    }
}

function setHover(env, catId, ev) {
    const inside = isHoverEnter(ev);
    if (inside) {
        cancelHoverLeave(env);
        if (env.state.hoveredCat !== catId) {
            env.state.hoveredCat = catId;
            bump(env);
        }
        return;
    }
    if (env.state.hoveredCat === catId) {
        cancelHoverLeave(env);
        const leaving = catId;
        env.state.hoverTimer = setTimeout(() => {
            env.state.hoverTimer = null;
            if (env.state.hoveredCat === leaving) {
                env.state.hoveredCat = null;
                bump(env);
            }
        }, HOVER_LEAVE_MS);
    }
}

function toggleSelect(env, catId) {
    cancelHoverLeave(env);
    env.state.selectedCat = env.state.selectedCat === catId ? null : catId;
    bump(env);
}

// Compute which small buckets fold into the `Setup` tile so hover/click works BOTH ways!
function computeSmallIds(snap) {
    const denom = Math.max(1, snap.measured);
    const ids = [];
    for (const b of snap.buckets) {
        if (b.displayTok > 0 && b.displayTok / denom < 0.018) ids.push(b.id);
    }
    return ids;
}

function focusMatches(focus, catId, smallSet) {
    if (!focus) return false;
    if (focus === SMALL_KEY) return smallSet.has(catId);
    return focus === catId;
}

function focusSpecForSvg(focus, smallIds) {
    if (!focus) return null;
    if (focus === SMALL_KEY) return smallIds.length > 0 ? smallIds.join(",") : null;
    return focus;
}

function newState() {
    return {
        selectedCat: null,
        hoveredCat: null,
        hoverTimer: null,
        timeMode: "added",     // "added" | "total" | "cache"
        showAllCats: Object.create(null),
        rawOpening: 0,
        rawModal: null, // { seq, sid, tab: "text"|"json", filter: "all"|"system"|"messages", state: "loading"|"ready"|"error", data?, error?, collapsed: {} }
        open: Object.create(null),
        rev: 0,
        export: { kind: "idle" },
        db: Object.create(null),
        cache: sprites.newCache(),
        lastLoaded: Object.create(null),
        lastSid: "",
    };
}

// Double-buffered image display: registers Dep.Image on `wantedId` so redraw fires the instant
// off-thread decode lands, while keeping the previous loaded frame visible (zero blank flash!).
function readyImage(env, slot, wantedId) {
    if (wantedId) {
        const st = env.Images.State(wantedId);
        if (st && st.status === "loaded") {
            env.state.lastLoaded[slot] = wantedId;
            return wantedId;
        }
    }
    const prev = env.state.lastLoaded[slot];
    if (prev) {
        const pst = env.Images.State(prev);
        if (pst && pst.status === "loaded") return prev;
        delete env.state.lastLoaded[slot];
    }
    return null;
}

function bump(env) {
    env.state.rev += 1;
    env.refresh();
}

// Squarified binary treemap (`Bruls-Huizing-van Wijk`).
function layoutTreemap(items, x0, y0, w0, h0) {
    const out = [];
    const list = items.filter((it) => it.value > 0).sort((a, b) => b.value - a.value);
    const total = list.reduce((acc, it) => acc + it.value, 0);
    if (list.length === 0 || total <= 0 || w0 <= 0 || h0 <= 0) return out;

    function worstAspect(row, rowSum, side, remSum, remArea) {
        if (rowSum <= 0 || side <= 0 || remSum <= 0 || remArea <= 0) return Infinity;
        const rowArea = (rowSum / remSum) * remArea;
        const thickness = rowArea / side;
        if (thickness <= 0) return Infinity;
        let worst = 0;
        for (const it of row) {
            const a = (it.value / remSum) * remArea;
            const len = a / thickness;
            const r = len > thickness ? len / thickness : thickness / Math.max(0.0001, len);
            if (r > worst) worst = r;
        }
        return worst;
    }

    let x = x0, y = y0, w = w0, h = h0, remSum = total, idx = 0;
    while (idx < list.length) {
        const horiz = w >= h;
        const side = horiz ? h : w;
        const remArea = w * h;
        const row = [list[idx]];
        let rowSum = list[idx].value;
        idx++;
        while (idx < list.length) {
            const cand = list[idx];
            const curW = worstAspect(row, rowSum, side, remSum, remArea);
            row.push(cand);
            const nextW = worstAspect(row, rowSum + cand.value, side, remSum, remArea);
            if (nextW <= curW) { rowSum += cand.value; idx++; }
            else { row.pop(); break; }
        }
        const frac = Math.max(0, Math.min(1, rowSum / Math.max(1e-9, remSum)));
        if (horiz) {
            const stripW = w * frac;
            let cy = y;
            for (const it of row) {
                const ih = h * (it.value / Math.max(1e-9, rowSum));
                out.push({ item: it, x, y: cy, w: stripW, h: ih });
                cy += ih;
            }
            x += stripW; w = Math.max(0, w - stripW);
        } else {
            const stripH = h * frac;
            let cx = x;
            for (const it of row) {
                const iw = w * (it.value / Math.max(1e-9, rowSum));
                out.push({ item: it, x: cx, y, w: iw, h: stripH });
                cx += iw;
            }
            y += stripH; h = Math.max(0, h - stripH);
        }
        remSum -= rowSum;
    }
    return out;
}

// ============================================================================
// EXPORT & LAZY RAW MESSAGES
// ============================================================================
function exportFilename(info, id) {
    let name = id;
    if (info && typeof info === "object") {
        for (const k of ["title", "slug"]) {
            if (typeof info[k] === "string" && info[k] !== "") { name = info[k]; break; }
        }
    }
    const clean = name.toLowerCase().replace(/[^a-z0-9_-]+/g, "-").replace(/--+/g, "-").slice(0, 250).replace(/^-+|-+$/g, "");
    return `${clean || id}.json`;
}

function startExport(env, sid) {
    if (!sid) return;
    env.state.export = { kind: "exporting", sessionId: sid };
    bump(env);
    task.spawn(async () => {
        const I18n = env.I18n;
        const failed = (err) => {
            env.state.export = { kind: "idle" };
            bump(env);
            env.Toast.Error(I18n.T("export.failed.title"), err && err !== "" ? err : I18n.T("export.failed.description"));
        };
        // Local sessions: stream directly from opencode.db to ~/Downloads via external `bun`
        // so large sessions never exceed the 64 MB plugin VM heap!
        if (env.Server.IsLocal()) {
            const loc = await analyze.exportSessionLocal(env, sid, "json");
            if (loc && loc.ok) {
                env.state.export = { kind: "idle" };
                bump(env);
                const mb = loc.bytes >= 1048576 ? `${(loc.bytes / 1048576).toFixed(1)} MB` : `${Math.round(loc.bytes / 1024)} KB`;
                env.Toast.Info("Exported session JSON", `${loc.filename} (${mb}) → Downloads`);
                return;
            }
        }
        // Remote fallback: smaller pages, strip huge base64 strings above 6 MB, skip json.pretty above 1.5 MB
        const res = await env.Server.RequestAsync("GET", `/api/session/${sid}`, null, { timeout: 60 });
        if (!res.ok) return failed(res.error);
        const info = json.member(res.text, "data") || res.text;
        const messages = [];
        let totalLen = (info || "").length;
        let strippedMedia = false;
        let cursor = null;
        const MAX_VM_BYTES = 12 * 1024 * 1024;
        do {
            const path = cursor
                ? `/api/session/${sid}/message?limit=40&cursor=${env.Server.EncodeUri(cursor)}`
                : `/api/session/${sid}/message?limit=40&order=asc`;
            const p = await env.Server.RequestAsync("GET", path, null, { timeout: 60 });
            if (!p.ok) return failed(p.error);
            let txt = json.member(p.text, "data") || "[]";
            if (totalLen + txt.length > 6 * 1024 * 1024) {
                const next = txt.replace(/"(data|uri)"\s*:\s*"[^"]{65536,}"/g, (m, k) => {
                    strippedMedia = true;
                    return `"${k}":"[omitted ${Math.round(m.length / 1024)} KB inline media]"`;
                });
                txt = next;
            }
            for (const item of json.items(txt)) {
                if (totalLen + item.length > MAX_VM_BYTES) {
                    cursor = null;
                    break;
                }
                messages.push(item);
                totalLen += item.length + 1;
            }
            if (totalLen >= MAX_VM_BYTES) break;
            const nxt = p.json && p.json.cursor && p.json.cursor.next;
            cursor = typeof nxt === "string" ? nxt : null;
        } while (cursor !== null);
        const raw = `{"info":${info || "{}"},"messages":[${messages.join(",")}]}`;
        const name = exportFilename(res.json && (res.json.data || res.json), sid);
        const body = raw.length <= 1500000 ? json.pretty(raw) : raw;
        const saved = await env.Workspace.SaveDownloadAsync(name, body);
        env.state.export = { kind: "idle" };
        bump(env);
        if (saved.error) env.Toast.Error(I18n.T("export.failed.title"), saved.error);
        else env.Toast.Info(
            I18n.T("export.success.title"),
            strippedMedia ? `${name} (inline media omitted to fit memory)` : I18n.T("export.success.description", { filename: name })
        );
    });
}
// ============================================================================
// COMPACT PROPORTIONAL MAP (`h: 112-128px`, concentric radii, top sheen, dot headroom)
// ============================================================================
function buildMap(env, view, pal, snap, innerW, trackImage, smallIds, smallSet) {
    const sel = env.state.selectedCat;
    const hov = env.state.hoveredCat;
    const focus = hov || sel;
    const mapDenom = Math.max(1, snap.measured);

    const knownItems = [];
    let unattrTok = 0;
    let smallSum = 0;
    let smallAllSetup = true;
    for (const b of snap.buckets) {
        if (b.displayTok <= 0) continue;
        if (b.displayTok / mapDenom < 0.018) { smallSum += b.displayTok; if (!SETUP_IDS.includes(b.id)) smallAllSetup = false; continue; }
        knownItems.push({
            id: `c-${b.id}`,
            cat: b.id,
            label: analyze.bucketLabel(b, palette.cat(pal, b.id).short, snap.media),
            value: b.displayTok,
            share: b.shareUsed,
            kind: b.items.length > 0 ? "cat" : "leaf",
        });
    }
    if (smallSum > 0 && smallSum / mapDenom >= 0.008) {
        knownItems.push({
            id: "c-small",
            cat: SMALL_KEY,
            label: smallAllSetup ? "Setup" : "Other",
            value: smallSum,
            share: smallSum / mapDenom,
            kind: "small",
        });
    }
    if (snap.unattributedTok > 0 && snap.unattributedTok / mapDenom >= 0.015) {
        unattrTok = snap.unattributedTok;
    }

    const trayPad = 3;
    const mapW = Math.max(196, innerW - trayPad * 2 - 1);
    const mapH = innerW >= 500 ? 96 : 88;
    const knownSum = knownItems.reduce((a, it) => a + it.value, 0);
    const grandSum = Math.max(1, knownSum + unattrTok);
    const unattrW = unattrTok > 0 ? mapW * (unattrTok / grandSum) : 0;
    const knownW = Math.max(0, mapW - unattrW);

    // Order left -> right: [Known tiles largest -> smallest] | [Hatched Unattributed] | [Dot-matrix Free]
    const rects = layoutTreemap(knownItems, 0, 0, knownW, mapH);
    if (unattrW > 2) {
        rects.push({
            item: { id: "c-other", cat: "unattributed", label: "Unattributed", value: unattrTok, share: unattrTok / mapDenom, kind: "other" },
            x: knownW,
            y: 0,
            w: unattrW,
            h: mapH,
        });
    }
    const tiles = rects.map((r) => {
        // Outer hitbox spans the EXACT edge-to-edge cell (zero gap between hover zones!).
        const hx = Math.round(r.x);
        const hy = Math.round(r.y);
        const isRightEdge = r.x + r.w >= mapW - 0.5;
        const isBottomEdge = r.y + r.h >= mapH - 0.5;
        const hw = Math.max(2, (isRightEdge ? mapW : Math.round(r.x + r.w)) - hx);
        const hh = Math.max(2, (isBottomEdge ? mapH : Math.round(r.y + r.h)) - hy);
        const pad = 1; // preserves crisp 2px visual tray moat between adjacent cards
        const rw = Math.max(2, hw - pad * 2);
        const rh = Math.max(2, hh - pad * 2);
        const isSmall = r.item.kind === "small";
        const styleCat = isSmall ? "baseline" : r.item.cat;
        const st = palette.cat(pal, styleCat);
        const isFree = r.item.kind === "free";
        const isOther = r.item.kind === "other";
        const interactive = !isFree;
        const isPinned = sel != null && (isSmall ? (sel === SMALL_KEY || smallSet.has(sel)) : sel === r.item.cat);
        const isFocused = focus != null && (isSmall ? (focus === SMALL_KEY || smallSet.has(focus)) : focus === r.item.cat);
        const isDim = focus != null && !isFocused && !isFree;

        let bgImg = null;
        let bgFit = "cover";
        if (isOther) { bgImg = readyImage(env, "shared-hatch", sprites.hatchSvg(env.Images, env.state.cache, pal)); bgFit = "cover"; }
        else if (!isFree && rw >= 12 && rh >= 12) { bgImg = readyImage(env, "shared-sheen", sprites.sheenSvg(env.Images, env.state.cache, pal)); bgFit = "fill"; }

        // Strict full-word-or-icon-only: never abbreviate or ellipsis inside a tile.
        const dispLabel = r.item.label;
        const needW = Math.ceil((dispLabel || "").length * 7.2) + 34;
        const showName = rw >= needW && rh >= 24;
        const showVal = rw >= 48 && rh >= 42;
        const tall = rw >= 90 && rh >= 56;
        const actionHint = isPinned ? " \u00b7 click again for all" : interactive ? " \u00b7 click to filter" : "";
        const iconName = CAT_ICON[styleCat] || "file-document";

        const tileRad = Math.max(2, Math.min(4, Math.floor(Math.min(rw, rh) * 0.45)));
        const bw = isPinned ? 1 : isFocused ? 0.75 : 0.5;
        const innerCard = ui.frame(
            {
                w: "full",
                h: "full",
                radius: tileRad,
                clip: true,
                fill: isFree ? "bg-base" : st.fillHex,
                border: isFocused ? "border-strong" : isFree ? "border-weak" : "border-base",
                borderWidth: bw,
                opacity: isDim ? (hov ? 0.62 : 0.42) : 1,
                hover: interactive ? "surface-hover" : undefined,
                press: interactive ? "surface-press" : undefined,
                hoverTransition: 0.18,
            },
            compact([
                bgImg && ui.image({
                    image: bgImg,
                    fit: bgFit,
                    radius: Math.max(1, tileRad - bw),
                    pin: { left: bw, top: bw, right: bw, bottom: bw },
                }),
                !showName &&
                    !isFree &&
                    rw >= 22 &&
                    rh >= 22 &&
                    (rw >= 46 && rh >= 58
                        ? ui.col(
                              { pin: { left: 7, top: 7, right: 6, bottom: 7 }, justify: "between" },
                              [
                                  ui.icon(iconName, { size: 13, color: isOther ? "text-muted" : st.iconHex }),
                                  ui.text(analyze.fmtPct(r.item.share), {
                                      size: 12,
                                      weight: "medium",
                                      lineHeight: 14,
                                      tracking: -0.03,
                                      tabular: true,
                                      color: isOther ? "text-muted" : "text-chrome",
                                      noWrap: true,
                                  }),
                              ]
                          )
                        : ui.box(
                              { pin: { left: 0, top: 0, right: 0, bottom: 0 }, center: true },
                              [ui.icon(iconName, { size: 14, color: isOther ? "text-muted" : st.iconHex })]
                          )),
                showName &&
                    ui.col(
                        {
                            pin: { left: tall ? 9 : 6, top: tall ? 7 : 5, right: tall ? 8 : 5, bottom: tall ? 7 : 4 },
                            justify: tall ? "between" : "start",
                            gap: 1,
                        },
                        compact([
                            ui.row(
                                { gap: 5, align: "center", w: "full" },
                                compact([
                                    !isFree && ui.icon(iconName, { size: 12, color: isOther ? "text-muted" : st.iconHex }),
                                    ui.text(dispLabel, {
                                        size: 11,
                                        weight: "medium",
                                        lineHeight: 14,
                                        tracking: -0.02,
                                        color: isFree ? "text-faint" : "text-chrome",
                                        truncate: true,
                                        shrink: true,
                                        minW: 0,
                                    }),
                                ])
                            ),
                            showVal &&
                                ui.row({ gap: 5, align: "end" }, compact([
                                    ui.text(analyze.fmtPct(r.item.share), {
                                        size: tall ? 14 : 11,
                                        weight: tall ? "medium" : "regular",
                                        lineHeight: tall ? 16 : 13,
                                        tracking: -0.03,
                                        tabular: true,
                                        color: isFree ? "text-faint" : tall ? "text-chrome" : "text-muted",
                                        noWrap: true,
                                    }),
                                    tall &&
                                        ui.text(analyze.fmtTok(r.item.value), {
                                            size: 10,
                                            lineHeight: 14,
                                            tabular: true,
                                            color: "text-faint",
                                            noWrap: true,
                                        }),
                                ])),
                        ])
                    ),
            ])
        );

        return ui.box(
            {
                key: `um-${r.item.id}`,
                role: interactive ? "button" : undefined,
                label: interactive ? r.item.label : undefined,
                pin: { left: hx, top: hy },
                w: hw,
                h: hh,
                pad,
                help: `${r.item.label} \u00b7 ${analyze.fmtTok(r.item.value)} (${analyze.fmtPct(r.item.share)})${actionHint}`,
                onHover: interactive ? view.Handler((ev) => setHover(env, r.item.cat, ev)) : undefined,
                onPress: interactive ? view.Handler(() => toggleSelect(env, r.item.cat)) : undefined,
            },
            [innerCard]
        );
    });

    // Quiet inline hover/selection readout right on the existing label line (zero layout shift!).
    const bar = ui.row({ w: "full", h: 20, align: "center" }, [
        ui.text("Used context", { ...SUB, color: "text-muted", noWrap: true }),
    ]);

    return ui.col({ key: "sec-map", w: "full", gap: 4 }, [
        bar,
        ui.box(
            { w: "full", pad: trayPad, radius: 7, fill: "surface-1", border: "border-weak", borderWidth: 0.5, clip: true },
            [ui.frame({ key: "um-frame", w: mapW, h: mapH }, tiles)]
        ),
    ]);
}
// ============================================================================
// COMPACT TEMPORAL STRIP (`h: 54px`, dot-matrix headroom, Added | Total toggle)
// ============================================================================
function buildTemporal(env, view, pal, snap, innerW, trackImage, smallSet) {
    const steps = snap.steps || [];
    const mode = env.state.timeMode;
    const chartH = 44;
    const focusKey = env.state.hoveredCat || env.state.selectedCat;
    const n = steps.length;
    // Fixed stable column count bucketed softly so minor resize drags never re-bin bars!
    const maxCols = innerW >= 520 ? 48 : innerW >= 380 ? 36 : 26;
    const cols = Math.max(1, Math.min(maxCols, n));

    const firstIdx = n > 0 ? (steps[0].index || 1) : 1;
    const lastIdx = n > 0 ? (steps[n - 1].index || n) : 0;
    let leftText = n > 0 ? `#${firstIdx} \u00b7 ${analyze.fmtTok(steps[0].prompt)}` : "";
    let midText = "";
    let rightText = n > 0 ? `#${lastIdx} \u00b7 ${analyze.fmtTok(steps[n - 1].prompt)}` : "";

    const sharedDot = readyImage(env, "shared-dot", sprites.dotMatrixSvg(env.Images, env.state.cache, pal));
    const padT = 3, padB = 1;
    const innerH = chartH - padT - padB;
    let plotNode;

    if (mode === "added") {
        const colTotals = new Array(cols).fill(0);
        const colCats = new Array(cols).fill("codemode");
        const colHasFocus = new Array(cols).fill(false);
        const colSwitch = new Array(cols).fill(false);
        let peak = 1, peakIdx = 0;

        if (n > 0) {
            for (let b = 0; b < cols; b++) {
                const s0 = Math.floor((b / cols) * n);
                const s1 = Math.max(s0 + 1, Math.floor(((b + 1) / cols) * n));
                const catSum = Object.create(null);
                let sumPos = 0;
                for (let i = s0; i < Math.min(n, s1); i++) {
                    const st = steps[i];
                    if (st.modelSwitched || st.afterCompaction) colSwitch[b] = true;
                    const isTrueStart = i === 0 && (st.index === 1 || st.index === undefined);
                    const add = Math.max(0, (isTrueStart ? st.prompt : st.delta) || 0);
                    sumPos += add;
                    const c = isTrueStart ? "baseline" : st.primaryCat || "codemode";
                    catSum[c] = (catSum[c] || 0) + (add || 1);
                    if (focusKey && focusMatches(focusKey, c, smallSet)) colHasFocus[b] = true;
                    if (focusKey && Array.isArray(st.items)) {
                        for (let j = 0; j < st.items.length; j++) {
                            if (st.items[j] && focusMatches(focusKey, st.items[j].cat, smallSet)) { colHasFocus[b] = true; break; }
                        }
                    }
                }
                colTotals[b] = sumPos;
                let bestC = "codemode", bestV = -1;
                for (const k of Object.keys(catSum)) if (catSum[k] > bestV) { bestV = catSum[k]; bestC = k; }
                colCats[b] = bestC;
            }
            let restPeak = 0, restIdx = 0;
            for (let b = cols >= 4 ? 1 : 0; b < cols; b++) {
                if (colTotals[b] > restPeak) { restPeak = colTotals[b]; restIdx = b; }
            }
            if (restPeak > 0) { peak = restPeak; peakIdx = restIdx; }
            else { peak = Math.max(1, colTotals[0]); peakIdx = 0; }
        }

        midText = n > 1 ? `peak +${analyze.fmtTok(peak)}` : "";
        const barNodes = [];
        for (let b = 0; b < cols; b++) {
            const tot = colTotals[b];
            if (tot <= 0) {
                barNodes.push(ui.box({ key: `tb-${b}`, grow: 1, minW: 1, h: 1, fill: "surface-3" }));
                continue;
            }
            const bh = Math.max(3, Math.min(innerH, Math.round((tot / peak) * innerH)));
            const catId = colCats[b];
            const st = palette.cat(pal, catId);
            const isPeak = b === peakIdx && focusKey == null;
            const hi = focusKey != null && (colHasFocus[b] || focusMatches(focusKey, catId, smallSet));
            const dim = focusKey != null && !hi;
            barNodes.push(
                ui.box(
                    { key: `tb-${b}`, grow: 1, minW: 1, maxW: 28, h: bh, radius: 1, fill: "surface-1", clip: true },
                    [ui.box({ w: "full", h: "full", radius: 1, fill: hi ? "surface-inverse" : st.dotHex, opacity: dim ? 0.30 : hi || isPeak ? 0.96 : 0.80 })]
                )
            );
        }
        plotNode = ui.frame({ key: "ut-bars", w: "full", h: chartH, shrink: false, clip: true }, compact([
            sharedDot && ui.image({ image: sharedDot, fit: "cover", opacity: 0.72, pin: { left: 0, top: 0, right: 0, bottom: 0 } }),
            n > 0 && ui.row({ pin: { left: 0, right: 0, top: padT, bottom: padB }, gap: 2, align: "end" }, barNodes),
        ]));
    } else if (mode === "cache") {
        // Pure synchronous fluid native GPU bars for 0-100% cache hit rate (zero SVG flicker!).
        leftText = "0\u2013100%";
        midText = snap.cacheMissCount > 0 ? `${snap.sessCachePctText} \u00b7 ${snap.cacheMissCount} misses` : snap.sessCachePctText;
        rightText = `last ${snap.cachePct}%`;
        const barNodes = [];
        for (let b = 0; b < cols; b++) {
            const s0 = Math.floor((b / cols) * n);
            const s1 = Math.max(s0 + 1, Math.floor(((b + 1) / cols) * n));
            let sumRead = 0, sumPrompt = 0, hadMiss = false;
            for (let i = s0; i < Math.min(n, s1); i++) {
                const st = steps[i];
                sumRead += st.cacheRead || 0;
                sumPrompt += st.prompt || 0;
                if (i > 0 && st.prompt > 0 && (st.cacheRead || 0) / st.prompt < 0.5) hadMiss = true;
            }
            const pct = sumPrompt > 0 ? Math.max(0, Math.min(1, sumRead / sumPrompt)) : 0;
            const isMiss = hadMiss && pct < 0.65;
            if (pct <= 0.01) {
                barNodes.push(ui.box({ key: `cb-${b}`, grow: 1, minW: 1, maxW: 28, h: 2, radius: 0.75, fill: b === 0 ? "surface-3" : "status-warning", opacity: b === 0 ? 0.7 : 0.85 }));
            } else {
                const bh = Math.max(3, Math.round(pct * innerH));
                barNodes.push(
                    ui.box(
                        { key: `cb-${b}`, grow: 1, minW: 1, maxW: 28, h: bh, radius: 1, fill: "surface-1", clip: true },
                        [ui.box({ w: "full", h: "full", radius: 1, fill: isMiss ? "status-warning" : "text-muted", opacity: isMiss ? 0.82 : pct >= 0.9 ? 0.85 : 0.62 })]
                    )
                );
            }
        }
        plotNode = ui.frame({ key: "ut-cache", w: "full", h: chartH, shrink: false, clip: true }, compact([
            sharedDot && ui.image({ image: sharedDot, fit: "cover", opacity: 0.72, pin: { left: 0, top: 0, right: 0, bottom: 0 } }),
            n > 0 && ui.row({ pin: { left: 0, right: 0, top: padT, bottom: padB }, gap: 2, align: "end" }, barNodes),
        ]));
    } else {
        const wanted = sprites.totalCurveSvg(env.Images, env.state.cache, pal, steps, snap.limit, snap.compactionTrigger, snap.sig);
        const shown = readyImage(env, "time-total", wanted);
        midText = snap.compactionTrigger ? `compact ${analyze.fmtTok(snap.compactionTrigger)}` : "";
        plotNode = ui.frame({ key: "ut-total", w: "full", h: chartH, shrink: false, clip: true }, compact([
            sharedDot && ui.image({ image: sharedDot, fit: "cover", opacity: 0.5, pin: { left: 0, top: 0, right: 0, bottom: 0 } }),
            shown && ui.image({ image: shown, fit: "fill", pin: { left: 0, top: 0, right: 0, bottom: 0 } }),
        ]));
    }
    void trackImage;

    const title = mode === "added" ? "Added over time" : mode === "total" ? "Cumulative growth" : "Cache hit rate";
    return ui.col({ key: "sec-time", w: "full", gap: 4 }, [
        ui.row({ w: "full", h: 20, align: "center", justify: "between" }, [
            ui.text(title, { ...SUB, color: "text-muted" }),
            ui.row({ gap: 2 }, [
                modeBtn(view, "ut-a", "Added", mode === "added", () => { env.state.timeMode = "added"; bump(env); }),
                modeBtn(view, "ut-t", "Total", mode === "total", () => { env.state.timeMode = "total"; bump(env); }),
                modeBtn(view, "ut-c", "Cache", mode === "cache", () => { env.state.timeMode = "cache"; bump(env); }),
            ]),
        ]),
        ui.col(
            { w: "full", px: 10, pt: 8, pb: 5, gap: 4, radius: 6, fill: "surface-1", border: "border-weak", borderWidth: 0.5, clip: true },
            [
                plotNode,
                ui.row({ w: "full", align: "center", justify: "between" }, [
                    ui.text(leftText, { size: 10, tabular: true, color: "text-faint" }),
                    ui.text(midText, { size: 10, tabular: true, color: "text-faint" }),
                    ui.text(rightText, { size: 10, tabular: true, color: "text-muted" }),
                ]),
            ]
        ),
    ]);
}
// ============================================================================
// GRANULAR LEDGER (`Session` + `Setup & rules` with inline drilldown)
// ============================================================================
function buildLedgerCard(env, view, pal, snap, buckets, innerW, trackImage, includeFooterRows, smallSet) {
    const denom = snap.measured > 0 ? snap.measured : Math.max(1, snap.estTotal);
    const suppressed = snap.reconcile.kind === "mismatch";
    const wide = innerW >= 420;
    const barW = Math.max(44, Math.min(116, Math.round(innerW * (wide ? 0.22 : 0.16))));
    const rows = [];

    const hasOtherRow = includeFooterRows && snap.reconcile.kind === "under" && snap.unattributedTok >= Math.max(400, denom * 0.015);
    const hasMediaRow = includeFooterRows && snap.media.count > 0 && snap.media.measuredTok <= 0;
    for (let bi = 0; bi < buckets.length; bi++) {
        const b = buckets[bi];
        const isFirstRow = bi === 0;
        const hasTopLine = rows.length > 0;
        const st = palette.cat(pal, b.id);
        const isSel = env.state.selectedCat === b.id;
        const isSelGroup = env.state.selectedCat === SMALL_KEY && smallSet.has(b.id);
        const focus = env.state.hoveredCat || env.state.selectedCat;
        const isFocus = focusMatches(focus, b.id, smallSet);
        const isDim = focus != null && !isFocus;

        const ratio = suppressed ? 0 : Math.max(0, Math.min(1, b.displayTok / Math.max(1, denom)));
        const fw = Math.round(ratio * barW);
        const canOpen = (b.items && b.items.length > 0) || b.id === "baseline";
        const isLastRow = bi === buckets.length - 1 && !hasOtherRow && !hasMediaRow && !(isSel && canOpen);
        const rowCorners = isFirstRow && isLastRow ? [5.5, 5.5, 5.5, 5.5] : isFirstRow ? [5.5, 5.5, 0, 0] : isLastRow ? [0, 0, 5.5, 5.5] : undefined;

        let hint = null;
        if (wide) {
            if (b.id === "codemode" && snap.codeInTok + snap.codeOutTok > 0) {
                const inP = Math.round((snap.codeInTok / (snap.codeInTok + snap.codeOutTok)) * 100);
                hint = subtleHint(`${inP}% in`);
            } else if (b.id === "media" && snap.media.count > 0) {
                hint = subtleHint(`${snap.media.count}${snap.media.bytes > 0 ? ` \u00b7 ${analyze.fmtBytes(snap.media.bytes)}` : ""}`);
            } else if (b.id === "skills" && snap.skillLoadedCount > 0) {
                hint = subtleHint(`${snap.skillLoadedCount} loaded`);
            } else if (b.id === "cm_catalog" && snap.cmUpdateCount > 0) {
                hint = subtleHint(`+${snap.cmUpdateCount} ${snap.cmUpdateCount === 1 ? "update" : "updates"}`);
            } else if (b.id === "mcp" && snap.mcpUpdateCount > 0) {
                hint = subtleHint(`+${snap.mcpUpdateCount} ${snap.mcpUpdateCount === 1 ? "update" : "updates"}`);
            }
        }

        rows.push(
            ui.frame(
                {
                    key: `ul-${b.id}`,
                    role: canOpen ? "button" : undefined,
                    w: "full",
                    h: 28,
                    corners: rowCorners,
                    fill: isSel || isSelGroup ? "surface-1" : isFocus ? "surface-hover" : undefined,
                    hover: canOpen ? "surface-hover" : undefined,
                    press: canOpen ? "surface-press" : undefined,
                    hoverTransition: 0.18,
                    label: analyze.bucketLabel(b, st.label, snap.media),
                    onHover: view.Handler((ev) => setHover(env, b.id, ev)),
                    onPress: canOpen ? view.Handler(() => toggleSelect(env, b.id)) : undefined,
                },
                compact([
                    hasTopLine && ui.box({ pin: { left: 0, right: 0, top: 0 }, h: 0.5, fill: "border-weak" }),
                    ui.row(
                        {
                            pin: { left: 0, right: 0, top: 0, bottom: 0 },
                            px: 12,
                            gap: 8,
                            align: "center",
                            opacity: isDim ? (env.state.hoveredCat ? 0.70 : 0.54) : 1,
                        },
                        compact([
                            ui.icon(CAT_ICON[b.id] || "file-document", { size: 13, color: isFocus ? "text-chrome" : st.iconHex }),
                            ui.text(analyze.bucketLabel(b, st.label, snap.media), {
                                ...(isSel || isSelGroup ? LINE_MED : LINE),
                                color: "text-chrome",
                                truncate: true,
                                shrink: true,
                                minW: 0,
                                grow: 1,
                            }),
                            hint,
                            !suppressed &&
                                ui.box(
                                    { w: barW, h: 3, radius: 1.5, fill: "surface-3", shrink: false, clip: true },
                                    fw > 0 ? [ui.box({ w: Math.max(2, fw), h: 3, fill: isFocus ? "surface-inverse" : st.dotHex })] : []
                                ),
                            rText(analyze.fmtTok(snap.measured > 0 && !suppressed ? b.displayTok : b.estTok), 42, { ...LINE_MED, tabular: true, color: "text-chrome", noWrap: true }),
                            rText(suppressed ? "\u2014" : analyze.fmtPct(b.shareUsed), 36, { ...MICRO, tabular: true, color: "text-faint", noWrap: true }),
                        ])
                    ),
                ])
            )
        );

        if (isSel && (canOpen || b.id === "baseline")) {
            const expLast = bi === buckets.length - 1 && !hasOtherRow && !hasMediaRow;
            const list = b.items.slice();
            if (b.id === "baseline" && !list.some((x) => x.id === "srv-sys-base" || (x.ref && x.ref.k === "sys_base"))) {
                list.unshift({
                    id: "sys-base-prompt",
                    label: "Base & model system prompt",
                    tokens: 0,
                    cat: "baseline",
                    unpersisted: true,
                    ref: { k: "sys_unpersisted" },
                });
            }
            const showAll = env.state.showAllCats[b.id] === true;
            const limit = showAll ? list.length : 8;
            const visible = list.slice(0, limit);
            const extraCount = Math.max(0, list.length - visible.length);
            const subNodes = visible.map((it, idx) => {
                const clickable = !!it.ref;
                return ui.row(
                    {
                        key: `ulxi-${b.id}-${idx}`,
                        role: clickable ? "button" : undefined,
                        label: clickable ? `Inspect ${it.label}` : undefined,
                        w: "full",
                        h: 25,
                        pl: 33,
                        pr: 12,
                        gap: 8,
                        align: "center",
                        hover: clickable ? "surface-hover" : undefined,
                        press: clickable ? "surface-press" : undefined,
                        hoverTransition: 0.14,
                        hoverGroup: clickable,
                        onPress: clickable
                            ? view.Handler(() => openRawModal(env, snap.sid, it))
                            : undefined,
                    },
                    compact([
                        ui.text(it.label, {
                            ...SUB,
                            color: it.unpersisted ? "text-muted" : "text-chrome",
                            truncate: true,
                            shrink: true,
                            minW: 0,
                            grow: 1,
                        }),
                        clickable &&
                            ui.icon("chevron-right", {
                                size: 12,
                                color: "icon-weak",
                                revealOnHover: true,
                            }),
                        rText(it.unpersisted ? "default" : analyze.fmtTok(it.tokens), it.unpersisted ? 48 : 42, {
                            ...MICRO,
                            tabular: true,
                            color: it.unpersisted ? "text-faint" : "text-muted",
                            noWrap: true,
                        }),
                    ])
                );
            });
            if (extraCount > 0) {
                subNodes.push(
                    ui.row(
                        {
                            key: `ulxm-${b.id}`,
                            role: "button",
                            w: "full",
                            h: 24,
                            pl: 33,
                            pr: 12,
                            align: "center",
                            hover: "surface-hover",
                            onPress: view.Handler(() => {
                                env.state.showAllCats[b.id] = true;
                                bump(env);
                            }),
                        },
                        [ui.text(`Show ${extraCount} more`, { ...MICRO, color: "text-faint" })]
                    )
                );
            }
            rows.push(
                ui.col(
                    { key: `ulx-${b.id}`, w: "full", py: 3, fill: "surface-1", corners: expLast ? [0, 0, 5.5, 5.5] : undefined },
                    subNodes
                )
            );
        }
    }

    if (includeFooterRows) {
        if (snap.reconcile.kind === "under" && snap.unattributedTok >= Math.max(400, denom * 0.015)) {
            const uRatio = snap.unattributedTok / denom;
            const uW = Math.round(uRatio * barW);
            const hId = readyImage(env, "shared-hatch", sprites.hatchSvg(env.Images, env.state.cache, pal));
            const isSel = env.state.selectedCat === "unattributed";
            if (rows.length > 0) rows.push(ui.box(DIVIDER_STRONG));
            rows.push(
                ui.row(
                    {
                        key: "ul-other",
                        role: "button",
                        w: "full",
                        h: 30,
                        px: 12,
                        gap: 8,
                        align: "center",
                        fill: isSel ? "surface-1" : env.state.hoveredCat === "unattributed" ? "surface-hover" : undefined,
                        hover: "surface-hover",
                        press: "surface-press",
                        hoverTransition: 0.18,
                        opacity: (env.state.hoveredCat || env.state.selectedCat) && (env.state.hoveredCat || env.state.selectedCat) !== "unattributed" ? 0.52 : 1,
                        label: "Unattributed",
                        onHover: view.Handler((ev) => setHover(env, "unattributed", ev)),
                        onPress: view.Handler(() => toggleSelect(env, "unattributed")),
                    },
                    compact([
                        ui.icon(CAT_ICON.unattributed, { size: 13, color: isSel ? "text-chrome" : "text-muted" }),
                        ui.text("Unattributed", { ...LINE, color: "text-muted", shrink: true, minW: 0, grow: 1 }),
                    wide && !snap.baseRendered && snap.source === "api" && ui.text("initial setup not over HTTP", { ...MICRO, color: "text-faint", noWrap: true, help: "Stock remote server doesn't expose initial AGENTS.md, skills index, MCP instructions, tool catalog, or tool schemas over HTTP yet (needs /api/experimental/session/:id/context/usage)." }),
                        ui.box(
                            { w: barW, h: 3, radius: 1.5, fill: "surface-3", shrink: false, clip: true },
                            uW > 0 && hId ? [ui.image({ image: hId, w: uW, h: 3, fit: "cover" })] : []
                        ),
                        rText(analyze.fmtTok(snap.unattributedTok), 42, { ...LINE, tabular: true, color: "text-muted", noWrap: true }),
                        rText(analyze.fmtPct(uRatio), 36, { ...MICRO, tabular: true, color: "text-faint", noWrap: true }),
                    ])
                )
            );
            if (isSel) {
                const bits = [snap.source === "api" ? "Remote API omits initial setup (AGENTS.md, skill index, MCP baseline) plus schemas & tokenizer variance" : "Difference between model total and text estimates (schemas, tokenizer variance"];
                if (snap.media.count > 0) bits.push(`${snap.media.count} image tiles`);
                if (snap.reasoningNativeBytes > 0) bits.push(`${analyze.fmtBytes(snap.reasoningNativeBytes)} encrypted thinking`);
                rows.push(
                    ui.box({ key: "ul-other-x", w: "full", pl: 31, pr: 12, py: 6, fill: "surface-1", corners: !hasMediaRow ? [0, 0, 5.5, 5.5] : undefined }, [
                        ui.text(bits.join(", ") + ").", { ...MICRO, color: "text-faint", wrap: true }),
                    ])
                );
            }
        }
        if (snap.media.count > 0 && snap.media.measuredTok <= 0) {

            const dimTip = snap.media.sampleDims.length > 0 ? ` (${snap.media.sampleDims[0]})` : "";
            rows.push(ui.box(DIVIDER));
            rows.push(
                ui.row(
                    { key: "ul-img", w: "full", h: 25, px: 12, gap: 8, align: "center", help: `Image tile tokens are opaque to the client${dimTip}.` },
                    compact([
                        ui.icon(CAT_ICON.media, { size: 13, color: pal.cats.media.iconHex }),
                        ui.text(`${snap.media.count} images`, { ...SUB, color: "text-muted", shrink: true, minW: 0, grow: 1 }),
                        ui.text(`${analyze.fmtBytes(snap.media.bytes)}${wide ? dimTip : ""}`, { ...MICRO, tabular: true, color: "text-faint", noWrap: true }),
                    ])
                )
            );
        }
    }

    return ui.col(
        { w: "full", radius: 6, fill: "bg-base", border: "border-base", borderWidth: 0.5, clip: true, pad: 0.5 },
        rows
    );
}

// ============================================================================
// MAIN UNIFIED PANEL
// ============================================================================
function panel(env, view, props) {
    const sid = props.sessionId || "";
    if (env.state.lastSid !== sid) {
        env.state.lastSid = sid;
        cancelHoverLeave(env);
        env.state.selectedCat = null;
        env.state.hoveredCat = null;
        env.state.lastLoaded = Object.create(null);
    }

    const session = env.Sessions.Get(sid);
    const pal = palette.resolve(env.Theme);
    const snap = analyze.load(env, env.state.db, sid, session);

    const width = props.width || 440;
    const padX = width < 380 ? 14 : 20;
    const innerW = Math.max(210, Math.floor(width - padX * 2));
    const exporting = env.state.export.kind === "exporting" && env.state.export.sessionId === sid;
    const trackImage = (id) => { if (id) env.Images.State(id); };

    // 1. TIGHT HEADER + FULL-WINDOW NEEDLE RAIL
    const pctNum = snap.usagePct != null ? snap.usagePct : 0;
    const heroHelp = snap.limit
        ? `${analyze.fmtExact(snap.measured)} / ${analyze.fmtExact(snap.limit)} tokens`
        : `${analyze.fmtExact(snap.measured)} tokens`;

    const warnTag = snap.overflow
        ? ui.text("Over limit", { ...MICRO, color: "status-danger-strong", noWrap: true })
        : null;

    const railSegs = snap.buckets.filter((b) => b.displayTok > 0).map((b) => ({ cat: b.id, value: b.displayTok }));
    if (snap.unattributedTok > 0) railSegs.push({ cat: "unattributed", value: snap.unattributedTok });
    const railDenom = snap.limit && snap.limit > 0 ? Math.max(snap.limit, snap.measured) : Math.max(1, snap.measured);
    const smallIds = computeSmallIds(snap);
    const smallSet = new Set(smallIds);
    const focusKey = env.state.hoveredCat || env.state.selectedCat;
    let railNode;
    if (snap.reconcile.kind !== "mismatch" && snap.measured > 0) {
        const safeD = Math.max(1, railDenom);
        const segNodes = [];
        let shownSum = 0;
        for (let i = 0; i < railSegs.length; i++) {
            const seg = railSegs[i];
            if (seg.value / safeD < 0.0025) continue;
            shownSum += seg.value;
            const st = palette.cat(pal, seg.cat);
            const hi = focusMatches(focusKey, seg.cat, smallSet);
            const dim = focusKey != null && !hi;
            segNodes.push(
                ui.box({
                    key: `rs-${seg.cat}`,
                    grow: seg.value,
                    h: 4,
                    radius: 1,
                    fill: seg.cat === "unattributed" ? "surface-3" : hi ? "surface-inverse" : st.dotHex,
                    opacity: dim ? (env.state.hoveredCat ? 0.36 : 0.28) : hi ? 1 : 0.92,
                })
            );
        }
        const remFree = Math.max(0, safeD - shownSum);
        if (remFree > 0) segNodes.push(ui.spacer({ grow: remFree }));

        const hasNotch = snap.compactionTrigger && snap.compactionTrigger > 0 && snap.compactionTrigger < safeD;
        const notchRatio = hasNotch ? snap.compactionTrigger / safeD : 0;
        railNode = ui.frame(
            {
                key: "u-rail",
                w: "full",
                h: 8,
                shrink: false,
                help: snap.compactionTrigger ? `Tick marks default 15% auto-compact reserve (${analyze.fmtTok(snap.compactionTrigger)})` : undefined,
            },
            compact([
                ui.box({ pin: { left: 0, right: 0, top: 2 }, h: 4, radius: 1.5, fill: "surface-2" }),
                ui.row({ pin: { left: 0, right: 0, top: 2 }, h: 4, gap: 1, align: "center" }, segNodes),
                hasNotch &&
                    ui.row({ pin: { left: 0, right: 0, top: 0, bottom: 0 }, align: "center" }, [
                        ui.spacer({ grow: notchRatio }),
                        ui.box({ key: "rs-notch", w: 1.5, h: 8, radius: 0.75, fill: "text-faint", opacity: 0.85, shrink: false }),
                        ui.spacer({ grow: Math.max(0.001, 1 - notchRatio) }),
                    ]),
            ])
        );
    } else {
        railNode = ui.box({ w: "full", h: 4, radius: 1.5, fill: "surface-2", shrink: false });
    }
    const showCache = snap.measured > 0 && (snap.cacheStepCount > 1 || snap.cacheRead > 0);
    const cacheLow = snap.cacheStepCount >= 3 && snap.sessCachePct < 50;
    const writeNote = snap.sessCacheWrite > 0 ? ` \u00b7 ${analyze.fmtTok(snap.sessCacheWrite)} write` : "";
    const scopeLbl = snap.compacted ? "since compaction" : "full session";
    const stepLbl = `${snap.cacheStepCount} ${snap.cacheStepCount === 1 ? "request" : "requests"}`;
    const missBit = snap.cacheMissCount > 0 ? ` \u00b7 ${snap.cacheMissCount} ${snap.cacheMissCount === 1 ? "miss" : "misses"} (<50%)` : "";
    const cacheHelp = `Share of input tokens served from cache (${scopeLbl} \u00b7 ${stepLbl})\n${analyze.fmtExact(snap.sessCacheRead)} read \u00b7 ${analyze.fmtExact(snap.sessCacheIn)} fresh${writeNote}\nLast request: ${snap.cachePct}%${missBit}`;
    const cacheActive = env.state.timeMode === "cache";

    const hGap = (w) => ui.box({ w, h: 1, shrink: false });
    const inlineCache = showCache && innerW >= 380;
    const stackCache = showCache && !inlineCache;
    const tokLabel = snap.limit
        ? (innerW < 270 ? analyze.fmtTok(snap.measured) : `${analyze.fmtTok(snap.measured)} / ${analyze.fmtTok(snap.limit)}`)
        : "";
    const cacheBtn = (compactRow) =>
        ui.row(
            {
                key: "u-cache-btn",
                role: "button",
                h: compactRow ? 18 : 22,
                px: compactRow ? 0 : 5,
                radius: 4,
                align: "center",
                opacity: cacheActive ? 1 : 0.78,
                hover: "surface-hover",
                hoverTransition: 0.18,
                label: `Cache hit ${snap.sessCachePctText}`,
                help: cacheHelp,
                onPress: view.Handler(() => {
                    env.state.timeMode = cacheActive ? "added" : "cache";
                    bump(env);
                }),
            },
            [
                ui.text(`Cache hit ${snap.sessCachePctText}`, {
                    ...(compactRow ? MICRO : LINE),
                    tabular: true,
                    color: cacheLow ? "status-warning" : cacheActive ? "text-chrome" : "text-faint",
                    noWrap: true,
                }),
            ]
        );

    const header = ui.col({ key: "u-head", w: "full", gap: stackCache ? 6 : 8 }, compact([
        ui.row({ w: "full", align: "center", justify: "between", gap: 8 }, [
            ui.row({ align: "center", gap: 0, help: heroHelp, shrink: true, minW: 0 }, compact([
                ui.progressCircle({ appearance: "indicator", size: 16, strokeWidth: 2, percentage: pctNum, overlay: "surface-press" }),
                hGap(7),
                ui.text(snap.usagePct != null ? `${snap.usagePct}%` : analyze.fmtTok(snap.measured), {
                    size: 16,
                    weight: "medium",
                    lineHeight: 20,
                    tracking: -0.04,
                    tabular: true,
                    color: "text-chrome",
                    noWrap: true,
                }),
                tokLabel && hGap(7),
                tokLabel && inlineDot(),
                tokLabel && hGap(7),
                tokLabel &&
                    ui.text(tokLabel, {
                        ...LINE,
                        tabular: true,
                        color: "text-muted",
                        noWrap: true,
                    }),
                inlineCache && hGap(7),
                inlineCache && inlineDot(),
                // 2px box + 5px button left pad = exact 7.0px visual gap matching left side of dot!
                inlineCache && hGap(2),
                inlineCache && cacheBtn(false),
                inlineCache && warnTag && hGap(4),
                inlineCache && warnTag,
            ])),
            ui.row({ gap: 2, align: "center", shrink: false }, [
                ui.row(
                    {
                        key: "ctx-raw-toggle",
                        role: "button",
                        h: 24,
                        px: 7,
                        center: true,
                        radius: 4,
                        fill: env.state.rawModal ? "surface-2" : undefined,
                        hover: "surface-hover",
                        hoverTransition: 0.18,
                        onPress: sid === "" ? undefined : view.Handler(() => openRawModal(env, sid)),
                    },
                    [ui.text("Raw", { size: 11, color: env.state.rawModal ? "text-chrome" : "text-faint", opacity: env.state.rawOpening ? 0.45 : 1, noWrap: true })]
                ),
                ui.row(
                    {
                        key: "ctx-export",
                        role: "button",
                        h: 24,
                        w: 24,
                        center: true,
                        radius: 4,
                        opacity: exporting || sid === "" ? 0.45 : 1,
                        hover: "surface-hover",
                        hoverTransition: 0.18,
                        label: "Export session JSON",
                        help: "Export session JSON",
                        onPress: exporting || sid === "" ? undefined : view.Handler(() => startExport(env, sid)),
                    },
                    [ui.icon("download", { size: 13, color: "icon-weak" })]
                ),
            ]),
        ]),
        railNode,
        stackCache &&
            ui.row({ w: "full", align: "center", justify: "between", gap: 6 }, compact([
                cacheBtn(true),
                warnTag,
            ])),
    ]));

    // 2. LOADING / ERROR / EMPTY / MISMATCH GUARD
    const body = [];
    if (snap.source === "loading") {
        body.push(
            ui.col(
                { key: "u-loading", w: "full", py: 32, px: 16, center: true, gap: 6, radius: 6, fill: "bg-base", border: "border-base", borderWidth: 0.5 },
                [
                    ui.text(snap.note ? `Reading active context (${snap.note})\u2026` : "Reading active context\u2026", { ...SUB, color: "text-muted" }),
                ]
            )
        );
    } else if (snap.source === "error") {
        body.push(
            ui.col(
                { key: "u-error", w: "full", py: 28, px: 16, center: true, gap: 8, radius: 6, fill: "bg-base", border: "border-base", borderWidth: 0.5 },
                [
                    ui.text("Could not load breakdown", { ...LINE_MED, color: "text-chrome" }),
                    snap.note && ui.text(snap.note, { ...MICRO, color: "text-faint", wrap: true }),
                    ui.row(
                        {
                            role: "button",
                            h: 24,
                            px: 10,
                            center: true,
                            radius: 4,
                            fill: "surface-2",
                            hover: "surface-hover",
                            label: "Retry",
                            onPress: view.Handler(() => { delete env.state.db[sid]; bump(env); }),
                        },
                        [ui.text("Retry", { ...MICRO, color: "text-chrome" })]
                    ),
                ].filter(Boolean)
            )
        );
    } else if (snap.reconcile.kind === "no_request" && snap.baseEstTok <= 0) {
        body.push(
            ui.col(
                { w: "full", py: 32, px: 16, center: true, gap: 4, radius: 6, fill: "bg-base", border: "border-base", borderWidth: 0.5 },
                [
                    ui.text("No context yet", { ...LINE_MED, color: "text-chrome" }),
                    ui.text("Send a message to see what fills the window.", { ...SUB, color: "text-muted" }),
                ]
            )
        );
    } else {
        if (snap.reconcile.kind !== "mismatch" && snap.measured > 0) {
            body.push(buildMap(env, view, pal, snap, innerW, trackImage, smallIds, smallSet));
        } else if (snap.reconcile.kind === "mismatch") {
            body.push(
                ui.box(
                    { w: "full", px: 12, py: 8, radius: 6, fill: "surface-1", border: "border-base", borderWidth: 0.5 },
                    [ui.text(`Estimates exceed model total by ${snap.reconcile.overPct}%. Showing unscaled counts.`, { ...MICRO, color: "status-warning", wrap: true })]
                )
            );
        }

        if (snap.steps.length > 0) {
            if (snap.reconcile.kind === "drift") {
            body.push(ui.text(`Breakdown scaled down ${snap.reconcile.overPct}% to match provider prompt total (cross-model tokenizer drift).`, { ...MICRO, color: "text-faint", wrap: true }));
        }
        body.push(buildTemporal(env, view, pal, snap, innerW, trackImage, smallSet));
        }

        // Partition buckets cleanly into `Session` (conversation/tool work) vs `Setup & rules` (killable config & reconnect churn).
        const sessionBuckets = snap.buckets.filter((b) => SESSION_IDS.includes(b.id));
        const setupBuckets = snap.buckets.filter((b) => SETUP_IDS.includes(b.id));
        const useDisp = snap.measured > 0 && snap.reconcile.kind !== "mismatch";
        const sessionSum = sessionBuckets.reduce((a, b) => a + (useDisp ? b.displayTok : b.estTok), 0);
        const setupSum = setupBuckets.reduce((a, b) => a + (useDisp ? b.displayTok : b.estTok), 0);

        if (sessionBuckets.length > 0) {
            body.push(
                ui.col({ key: "sec-sess", w: "full", gap: 4 }, [
                    ui.row({ w: "full", h: 20, align: "center", justify: "between" }, [
                        ui.text("Session", { ...SUB, color: "text-muted" }),
                        ui.text(analyze.fmtTok(sessionSum), { ...MICRO, tabular: true, color: "text-faint" }),
                    ]),
                    buildLedgerCard(env, view, pal, snap, sessionBuckets, innerW, trackImage, setupBuckets.length === 0, smallSet),
                ])
            );
        }

        if (setupBuckets.length > 0) {
            body.push(
                ui.col({ key: "sec-setup", w: "full", gap: 4 }, [
                    ui.row({ w: "full", h: 20, align: "center", justify: "between" }, [
                        ui.text("Setup & rules", { ...SUB, color: "text-muted" }),
                        ui.text(analyze.fmtTok(setupSum), { ...MICRO, tabular: true, color: "text-faint" }),
                    ]),
                    buildLedgerCard(env, view, pal, snap, setupBuckets, innerW, trackImage, true, smallSet),
                ])
            );
        }
    }



    return ui.col({ key: "context-tab", w: "full", h: "full", pt: props.placement === "mobile" ? 0 : 6 }, [
        ui.col({ key: "context-scroll", w: "full", grow: 1, minH: 0, scrollY: true }, [
            ui.col(
                { key: "session-usage-content", w: "full", px: padX, pt: 10, pb: 18, gap: 9 },
                [header].concat(body)
            ),
        ]),
    ]);
}

function findMatchingRawPart(items, target) {
    if (!Array.isArray(items) || items.length === 0 || !target) return items[0] || null;
    const t = target.ref || null;
    const tLbl = String(target.label || target.title || "").toLowerCase();
    const tCat = String(target.cat || "");

    if (t) {
        if (t.k === "sys_unpersisted" || t.k === "sys_base") {
            return items.find((x) => x.wire === "system[0]") || items.find((x) => x.slot === "system") || items[0];
        }
        if (t.k === "raw_tools_note") {
            return items.find((x) => x.slot === "tools") || items[0];
        }
        if (t.k === "tool" && t.mid) {
            const exact = t.cid && items.find((x) => x.ref && x.ref.k === "tool" && x.ref.mid === t.mid && x.ref.cid === t.cid);
            if (exact) return exact;
            const byName = t.name && items.find((x) => x.ref && x.ref.k === "tool" && x.ref.mid === t.mid && x.ref.name === t.name);
            if (byName) return byName;
            const byMid = items.find((x) => x.ref && x.ref.mid === t.mid);
            if (byMid) return byMid;
        }
        if (t.k === "uskill" && t.mid) {
            const hit = items.find((x) => x.ref && x.ref.k === "uskill" && x.ref.mid === t.mid && (!t.name || x.ref.name === t.name));
            if (hit) return hit;
        }
        if (t.k === "img" && t.mid) {
            const exact = typeof t.idx === "number" && items.find((x) => x.ref && x.ref.k === "img" && x.ref.mid === t.mid && x.ref.idx === t.idx);
            if (exact) return exact;
            const byCat = items.find((x) => x.cat === "media" && x.ref && x.ref.mid === t.mid);
            if (byCat) return byCat;
        }
        if (t.mid) {
            const exactIdx = typeof t.idx === "number" && items.find((x) => x.ref && x.ref.k === t.k && x.ref.mid === t.mid && x.ref.idx === t.idx);
            if (exactIdx) return exactIdx;
            const exact = items.find((x) => x.ref && x.ref.k === t.k && x.ref.mid === t.mid);
            if (exact) return exact;
            const sameMsg = items.find((x) => x.ref && x.ref.mid === t.mid);
            if (sameMsg) return sameMsg;
        }
        if (t.k === "ag" && typeof t.idx === "number") {
            const hit = items.find((x) => x.ref && x.ref.k === "ag" && x.ref.idx === t.idx);
            if (hit) return hit;
        }
        if (t.k === "inst" && t.key) {
            const hit = items.find((x) => (x.ref && x.ref.k === "inst" && x.ref.key === t.key) || (x.wire && x.wire.includes(t.key)));
            if (hit) return hit;
        }
        if (t.k === "cm") {
            const hit = items.find((x) => (x.ref && x.ref.k === "raw_cm") || (x.wire && x.wire.includes("core/codemode")));
            if (hit) return hit;
        }
        if (t.k === "mcp") {
            const hit = items.find((x) => (x.ref && x.ref.k === "raw_mcp") || (x.wire && x.wire.includes("core/mcp-guidance")));
            if (hit) return hit;
        }
        if (t.k === "sk") {
            const hit = items.find((x) => (x.ref && x.ref.k === "raw_skills") || (x.wire && x.wire.includes("core/skill-guidance")));
            if (hit) return hit;
        }
        if (t.k === "ref") {
            const hit = items.find((x) => (x.ref && x.ref.k === "raw_refs") || (x.wire && x.wire.includes("core/reference-guidance")));
            if (hit) return hit;
        }
        if (t.k === "srv_sys") {
            const src = String(t.source || "").toLowerCase();
            const hasIdx = typeof t.idx === "number";
            if (src && hasIdx) {
                const bySrcIdx = items.find((x) => x.slot === "system" && x.ref && String(x.ref.source || "").toLowerCase() === src && x.ref.idx === t.idx);
                if (bySrcIdx) return bySrcIdx;
                const byWireIdx = items.find((x) => x.slot === "system" && String(x.wire || "").toLowerCase().includes(`${src}[${t.idx}]`));
                if (byWireIdx) return byWireIdx;
            }
            if (tLbl) {
                const byExact = items.find((x) => x.slot === "system" && String(x.title || "").toLowerCase() === tLbl);
                if (byExact) return byExact;
                const bySub = items.find((x) => x.slot === "system" && String(x.title || "").toLowerCase().includes(tLbl));
                if (bySub) return bySub;
            }
            if (t.name) {
                const tn = String(t.name).toLowerCase();
                const byName = items.find((x) => x.slot === "system" && ((x.ref && String(x.ref.name || "").toLowerCase() === tn) || String(x.title || "").toLowerCase().includes(tn)));
                if (byName) return byName;
            }
            if (src) {
                const bySrcCat = items.find((x) => x.slot === "system" && x.cat === (t.cat || tCat) && ((x.ref && String(x.ref.source || "").toLowerCase() === src) || String(x.wire || "").toLowerCase().includes(src)));
                if (bySrcCat) return bySrcCat;
                const bySrc = items.find((x) => x.slot === "system" && ((x.ref && String(x.ref.source || "").toLowerCase() === src) || String(x.wire || "").toLowerCase().includes(src)));
                if (bySrc) return bySrc;
            }
            const byCat = items.find((x) => x.slot === "system" && x.cat === (t.cat || tCat));
            if (byCat) return byCat;
        }
    }
    if (tLbl) {
        const hit = items.find((x) => (!tCat || x.cat === tCat) && String(x.title || "").toLowerCase() === tLbl) ||
            items.find((x) => (!tCat || x.cat === tCat) && String(x.title || "").toLowerCase().includes(tLbl));
        if (hit) return hit;
    }
    return items.find((x) => tCat && x.cat === tCat) || items[0];
}

function buildRailEntries(allItems, filter) {
    const visible = allItems.filter((it) => filter === "all" || it.slot === filter);
    const slotCount = { system: 0, tools: 0, messages: 0 };
    const slotTok = { system: 0, tools: 0, messages: 0 };
    for (let i = 0; i < allItems.length; i++) {
        const s = allItems[i].slot;
        if (slotCount[s] !== undefined) { slotCount[s] += 1; slotTok[s] += allItems[i].estTok || 0; }
    }
    const entries = [];
    let lastSlot = null;
    for (let i = 0; i < visible.length; i++) {
        const it = visible[i];
        if (it.slot !== lastSlot) {
            lastSlot = it.slot;
            entries.push({
                kind: "header",
                key: `rr-h-${it.slot}`,
                slot: it.slot,
                first: i === 0,
                count: slotCount[it.slot] || 0,
                tokens: slotTok[it.slot] || 0,
            });
        }
        entries.push({ kind: "item", key: `rr-i-${it.idx}`, item: it });
    }
    return entries;
}

function rowIndexForPart(entries, partIdx) {
    for (let i = 0; i < entries.length; i++) {
        if (entries[i].kind === "item" && entries[i].item.idx === partIdx) return i;
    }
    return undefined;
}

function releaseRawPreviews(env, rm) {
    if (!rm || !Array.isArray(rm.previewIds) || rm.previewIds.length === 0) return;
    for (let i = 0; i < rm.previewIds.length; i++) {
        const id = rm.previewIds[i];
        if (id) {
            try { env.Images.Release(id); } catch (_e) {}
        }
    }
    rm.previewIds = [];
}

function hydratePreviewImages(env, rm, rawImages) {
    releaseRawPreviews(env, rm);
    if (!Array.isArray(rawImages) || rawImages.length === 0) return [];
    const out = [];
    for (let i = 0; i < rawImages.length; i++) {
        const im = rawImages[i];
        if (!im) continue;
        let imageId = null;
        if (!im.nonImage && !im.omitted && typeof im.dataUrl === "string" && im.dataUrl.length > 0) {
            try {
                imageId = env.Images.Load(im.dataUrl, { maxSize: 800 }) || null;
            } catch (_e) {
                try { imageId = env.Images.Load(im.dataUrl) || null; } catch (_e2) {}
            }
            if (imageId) rm.previewIds.push(imageId);
        }
        out.push({
            name: im.name || "image",
            mime: im.mime || "image",
            bytes: im.bytes || 0,
            width: im.width || 0,
            height: im.height || 0,
            omitted: !!im.omitted,
            nonImage: !!im.nonImage,
            modality: im.modality || "",
            imageId,
        });
    }
    return out;
}

function applyLoadedPart(env, rm, part, res) {
    if (res && res.ok) {
        const hasImgs = Array.isArray(res.images) && res.images.length > 0;
        const previews = hasImgs ? hydratePreviewImages(env, rm, res.images) : (releaseRawPreviews(env, rm), []);
        const text = res.text !== undefined && res.text !== "" ? res.text : (hasImgs ? "" : "(empty)");
        const entry = { text, meta: res.meta || part.meta || "", chars: res.chars || part.chars || 0, hasImgs };
        // Never keep base64 images inside the 8-part text cache — image parts always load on demand!
        if (!hasImgs) {
            const keys = rm.partCacheOrder;
            if (!rm.partCache[part.idx]) {
                keys.push(part.idx);
                if (keys.length > 8) delete rm.partCache[keys.shift()];
            }
            rm.partCache[part.idx] = entry;
        }
        rm.partState = { idx: part.idx, status: "ready", text: entry.text, meta: entry.meta, chars: entry.chars, images: previews };
    } else {
        releaseRawPreviews(env, rm);
        rm.partState = { idx: part.idx, status: "error", text: "", meta: "", chars: 0, images: [], error: (res && res.error) || "Could not load part." };
    }
}

function loadRawPart(env, rm, part, scrollIntoView) {
    if (!rm || !part) return;
    rm.selectedIdx = part.idx;
    rm.toolTab = "all";
    rm.toolScrollSec = "input";
    if (scrollIntoView && rm.data && Array.isArray(rm.data.items)) {
        const entries = buildRailEntries(rm.data.items, rm.filter);
        const ri = rowIndexForPart(entries, part.idx);
        if (ri !== undefined) rm.scrollToRow = ri;
    } else {
        rm.scrollToRow = undefined;
    }
    const cached = rm.partCache[part.idx];
    if (cached && !cached.hasImgs) {
        releaseRawPreviews(env, rm);
        rm.partState = { idx: part.idx, status: "ready", text: cached.text, meta: cached.meta, chars: cached.chars, images: [] };
        rm.partLoading = false;
        bump(env);
        return;
    }
    const pSeq = (rm.partSeq = (rm.partSeq || 0) + 1);
    // Keep prior part softly visible while fetching the next part so stepping < > never flashes a blank frame!
    rm.partLoading = true;
    bump(env);
    task.spawn(async () => {
        const res = await analyze.fetchItemText(env, rm.sid, part);
        if (!env.state.rawModal || env.state.rawModal.seq !== rm.seq || rm.partSeq !== pSeq) return;
        rm.partLoading = false;
        applyLoadedPart(env, rm, part, res);
        bump(env);
    });
}

function openRawModal(env, sid, targetItem) {
    if (!sid) return;
    const seq = (env.state.rawOpening = (env.state.rawOpening || 0) + 1);
    bump(env);
    // Delay opening the modal until BOTH the ordered index AND the focused part's content are loaded
    // so the dialog appears in one complete, flicker-free frame!
    task.spawn(async () => {
        const idxRes = await analyze.fetchRawIndex(env, sid);
        if (env.state.rawOpening !== seq) return;
        if (!idxRes || !idxRes.ok) {
            env.state.rawOpening = 0;
            bump(env);
            env.Toast.Error("Could not open raw context", (idxRes && idxRes.error) || "Request failed.");
            return;
        }
        const items = Array.isArray(idxRes.items) ? idxRes.items : [];
        const picked = items.length > 0 ? (targetItem ? findMatchingRawPart(items, targetItem) : items[0]) : null;
        const partRes = picked ? await analyze.fetchItemText(env, sid, picked) : null;
        if (env.state.rawOpening !== seq) return;

        // Release any previous modal's preview images before swapping
        if (env.state.rawModal) releaseRawPreviews(env, env.state.rawModal);

        const entries = buildRailEntries(items, "all");
        const scrollRow = picked && targetItem ? rowIndexForPart(entries, picked.idx) : undefined;
        const rm = {
            seq,
            sid,
            filter: "all",
            state: "ready",
            data: idxRes,
            error: "",
            selectedIdx: picked ? picked.idx : 0,
            hoveredIdx: null,
            scrollToRow: scrollRow,
            partSeq: 1,
            partLoading: false,
            partState: null,
            partCache: Object.create(null),
            partCacheOrder: [],
            previewIds: [],
            toolTab: "all",
            toolScrollSec: "input",
        };
        if (picked && partRes) applyLoadedPart(env, rm, picked, partRes);
        env.state.rawOpening = 0;
        env.state.rawModal = rm;
        bump(env);
        env.Dialog.Open("raw");
    });
}

function closeRawModal(env) {
    if (env.state.rawModal) {
        releaseRawPreviews(env, env.state.rawModal);
        env.state.rawModal = null;
    }
}

function buildImagePreviews(env, images) {
    if (!Array.isArray(images) || images.length === 0) return [];
    const cards = [];
    for (let i = 0; i < images.length; i++) {
        const im = images[i];
        const fmt = String(im.mime || "image").replace(/^image\//, "").toUpperCase();
        const st = im.imageId ? env.Images.State(im.imageId) : null;
        const w = (st && st.width) || im.width || 0;
        const h = (st && st.height) || im.height || 0;
        const maxW = 480, maxH = 320;
        let boxW = maxW, boxH = 180;
        if (w > 0 && h > 0) {
            const sc = Math.min(1, maxW / w, maxH / h);
            boxW = Math.max(48, Math.round(w * sc));
            boxH = Math.max(48, Math.round(h * sc));
        }
        const meta = compact([
            im.name,
            fmt,
            im.bytes > 0 ? analyze.fmtBytes(im.bytes) : "",
            w > 0 && h > 0 ? `${w}\u00d7${h}` : "",
        ]).join(" \u00b7 ");

        if (im.nonImage) {
            const modLbl = im.modality === "pdf" ? "PDF document" : im.modality === "audio" ? "Audio clip" : im.modality === "video" ? "Video clip" : "Binary attachment";
            const subLine = compact([
                im.mime,
                im.bytes > 0 ? analyze.fmtBytes(im.bytes) : "",
                "Sent natively as binary part",
            ]).join(" \u00b7 ");
            cards.push(
                ui.row(
                    {
                        key: `rp-media-${i}`,
                        w: "full",
                        px: 14,
                        py: 12,
                        gap: 10,
                        align: "center",
                        fill: "bg-base",
                        radius: 6,
                        border: "border-weak",
                        borderWidth: 0.5,
                    },
                    [
                        ui.icon("file-document", { size: 15, color: "icon-weak" }),
                        ui.col({ grow: 1, shrink: true, minW: 0, gap: 2 }, [
                            ui.text(im.name || modLbl, { size: 12.5, weight: "medium", color: "text-chrome", truncate: true }),
                            ui.text(subLine, { size: 11, tabular: true, color: "text-faint", truncate: true }),
                        ]),
                    ]
                )
            );
            continue;
        }
        let body;
        if (im.omitted) {
            body = ui.box({ w: "full", h: 72, center: true, fill: "surface-2", radius: 6 }, [
                ui.text("Preview skipped (over 4 MB)", { size: 11, color: "text-faint" }),
            ]);
        } else if (st && st.status === "loaded" && im.imageId) {
            body = ui.box(
                { w: "full", py: 10, px: 10, center: true, fill: "bg-base", radius: 6, border: "border-weak", borderWidth: 0.5, clip: true },
                [ui.image({ image: im.imageId, w: boxW, h: boxH, fit: "contain", radius: 4 })]
            );
        } else if (st && st.status === "failed") {
            body = ui.box({ w: "full", h: 64, center: true, fill: "surface-2", radius: 6 }, [
                ui.text("Could not decode image", { size: 11, color: "text-faint" }),
            ]);
        } else {
            body = ui.box({ w: "full", h: 120, center: true, fill: "bg-base", radius: 6, border: "border-weak", borderWidth: 0.5 }, [
                ui.text("Decoding thumbnail\u2026", { size: 11, color: "text-faint" }),
            ]);
        }
        cards.push(
            ui.col({ key: `rp-img-${i}-${im.imageId || 0}`, w: "full", gap: 6 }, [
                body,
                ui.text(meta, { size: 10.5, tabular: true, color: "text-faint", truncate: true }),
            ])
        );
    }
    return cards;
}
function rawFilterTab(view, key, label, active, onPress) {
    return ui.box(
        {
            key,
            role: "button",
            label,
            h: 26,
            px: 8,
            center: true,
            radius: 5,
            fill: active ? "surface-2" : undefined,
            hover: active ? "surface-2" : "surface-hover",
            press: "surface-press",
            hoverTransition: 0.12,
            onPress: view.Handler(onPress),
        },
        [
            ui.text(label, {
                size: 12,
                tracking: -0.02,
                weight: active ? "medium" : "regular",
                color: active ? "text-chrome" : "text-muted",
                noWrap: true,
            }),
        ]
    );
}

function rawActionBtn(view, key, icon, label, disabled, onPress) {
    return ui.row(
        {
            key,
            role: "button",
            label,
            h: 26,
            px: 9,
            gap: 5,
            center: true,
            radius: 5,
            opacity: disabled ? 0.42 : 1,
            hover: disabled ? undefined : "surface-hover",
            press: disabled ? undefined : "surface-press",
            hoverTransition: 0.12,
            onPress: disabled ? undefined : view.Handler(onPress),
        },
        [
            ui.icon(icon, { size: 12, color: "icon-weak" }),
            ui.text(label, { size: 11.5, tracking: -0.01, color: "text-muted", noWrap: true }),
        ]
    );
}

function buildOrderTape(env, view, pal, rm, allItems, totalTok) {
    const safeTot = Math.max(1, totalTok);
    // Calm, low-churn tape: coalesce microscopic adjacent parts so long sessions read as macro phases (~65-80 bands).
    const bins = [];
    const minShare = allItems.length > 180 ? 0.011 : allItems.length > 80 ? 0.006 : 0.003;
    for (let i = 0; i < allItems.length; i++) {
        const it = allItems[i];
        const w = Math.max(1, it.estTok || 0);
        const isSel = it.idx === rm.selectedIdx;
        const prev = bins.length > 0 ? bins[bins.length - 1] : null;
        if (
            !isSel &&
            prev &&
            !prev.hasSel &&
            prev.slot === it.slot &&
            w / safeTot < minShare &&
            prev.weight / safeTot < minShare * 2.4
        ) {
            prev.weight += w;
            prev.endIdx = it.idx;
            prev.count += 1;
            if (w > prev.maxW) { prev.maxW = w; prev.rep = it; }
        } else {
            bins.push({
                slot: it.slot,
                weight: w,
                maxW: w,
                startIdx: it.idx,
                endIdx: it.idx,
                count: 1,
                rep: it,
                hasSel: isSel,
            });
        }
    }

    const segs = [];
    let prevSlot = null;
    for (let i = 0; i < bins.length; i++) {
        const b = bins[i];
        if (prevSlot !== null && prevSlot !== b.slot) {
            segs.push(ui.box({ key: `rt-div-${i}`, w: 1, h: 12, mx: 2, fill: "border-strong", opacity: 0.7, shrink: false }));
        }
        prevSlot = b.slot;
        const st = palette.cat(pal, b.rep.cat);
        const isSel = rm.selectedIdx >= b.startIdx && rm.selectedIdx <= b.endIdx;
        const isHov = rm.hoveredIdx !== null && rm.hoveredIdx >= b.startIdx && rm.hoveredIdx <= b.endIdx;
        const anyFocus = rm.hoveredIdx !== null;
        const target = b.rep;
        // Restrained achromatic-first feel: calm muted bands at rest (0.48), crisp pigment on hover, inverse white on selected.
        segs.push(
            ui.box({
                key: `rt-b-${i}`,
                role: "button",
                label: target.title,
                grow: b.weight,
                minW: isSel ? 3 : 1.5,
                h: isSel ? 12 : isHov ? 10 : 6,
                radius: 1.5,
                fill: isSel ? "surface-inverse" : st.dotHex,
                opacity: isSel ? 1 : isHov ? 0.96 : anyFocus ? 0.22 : 0.46,
                onHover: view.Handler((ev) => {
                    const enter = !!(ev && ev.entered);
                    const next = enter ? target.idx : (rm.hoveredIdx === target.idx ? null : rm.hoveredIdx);
                    if (next !== rm.hoveredIdx) { rm.hoveredIdx = next; bump(env); }
                }),
                onPress: view.Handler(() => { if (rm.filter !== "all" && rm.filter !== target.slot) rm.filter = "all"; loadRawPart(env, rm, target, true); }),
            })
        );
    }

    const active = allItems[rm.hoveredIdx !== null ? rm.hoveredIdx : rm.selectedIdx] || allItems[0];
    const activeCat = active ? palette.cat(pal, active.cat) : null;
    const offPct = active && safeTot > 0 ? Math.round((active.offsetTok / safeTot) * 100) : 0;

    return ui.col(
        { w: "full", gap: 6, shrink: false },
        [
            ui.frame({ w: "full", h: 12 }, [
                ui.box({ pin: { left: 0, right: 0, top: 3 }, h: 6, radius: 1.5, fill: "surface-2" }),
                ui.row({ pin: { left: 0, right: 0, top: 0, bottom: 0 }, gap: 1, align: "center" }, segs),
            ]),
            ui.row({ w: "full", h: 14, align: "center", justify: "between", gap: 12 }, [
                active
                    ? ui.row({ gap: 6, align: "center", shrink: true, minW: 0 }, compact([
                        activeCat && ui.box({ w: 5, h: 5, radius: 1.5, fill: activeCat.dotHex, opacity: 0.9, shrink: false }),
                        ui.text(active.title, { size: 11, color: "text-muted", truncate: true, shrink: true, minW: 0 }),
                        active.estTok > 0 && ui.text(analyze.fmtTok(active.estTok), { size: 11, tabular: true, color: "text-faint", noWrap: true }),
                    ]))
                    : ui.spacer({ grow: 1 }),
                ui.text(active ? `${offPct}%` : "", {
                    size: 11,
                    tabular: true,
                    color: "text-faint",
                    noWrap: true,
                    help: active ? `Position in sent prompt (~${analyze.fmtTok(active.offsetTok)} tokens before this part)` : undefined,
                }),
            ]),
        ]
    );
}

function parseToolPayload(text) {
    const raw = String(text || "");
    if (!raw.startsWith("── INPUT ──\n")) return null;
    const outSep = "\n\n── OUTPUT ──\n";
    const errSep = "\n\n── ERROR ──\n";
    const oi = raw.indexOf(outSep);
    if (oi < 0) return null;
    const inp = raw.slice("── INPUT ──\n".length, oi);
    const rest = raw.slice(oi + outSep.length);
    const ei = rest.indexOf(errSep);
    const out = ei >= 0 ? rest.slice(0, ei) : rest;
    const err = ei >= 0 ? rest.slice(ei + errSep.length) : "";
    const countLines = (s) => (s ? s.split(/\r?\n/).length + Math.floor(s.length / 72) : 1);
    const lIn = countLines(inp), lOut = countLines(out), lErr = err ? countLines(err) : 0;
    const lTot = Math.max(1, lIn + lOut + lErr);
    return {
        inp,
        out,
        err,
        inTok: inp.length > 0 ? Math.max(1, Math.round(inp.length / 3.1)) : 0,
        outTok: out.length > 0 ? Math.max(1, Math.round(out.length / 3.1)) : 0,
        errTok: err.length > 0 ? Math.max(1, Math.round(err.length / 3.1)) : 0,
        outFrac: lIn / lTot,
        errFrac: (lIn + lOut) / lTot,
    };
}

function stickySecBtn(view, key, label, tok, active, scrollHere, danger, onPress) {
    const fg = danger
        ? (active || scrollHere ? "status-danger" : "text-faint")
        : active
            ? "text-chrome"
            : scrollHere
                ? "text-chrome"
                : "text-faint";
    return ui.row(
        {
            key,
            role: "button",
            label,
            h: 22,
            px: 6,
            gap: 5,
            center: true,
            radius: 4,
            fill: active ? "surface-2" : undefined,
            hover: active ? "surface-2" : "surface-hover",
            press: "surface-press",
            hoverTransition: 0,
            onPress: view.Handler(onPress),
        },
        compact([
            ui.text(label, {
                size: 11,
                weight: active || scrollHere ? "medium" : "regular",
                color: fg,
                noWrap: true,
            }),
            tok > 0 &&
                ui.text(analyze.fmtTok(tok), {
                    size: 10.5,
                    tabular: true,
                    color: "text-faint",
                    opacity: active || scrollHere ? 0.9 : 0.6,
                    noWrap: true,
                }),
        ])
    );
}
function rawDialog(env, view) {
    const rm = env.state.rawModal;
    if (!rm) {
        return ui.col({ w: "full", h: "full", center: true }, [
            ui.text("No session selected.", { ...SUB, color: "text-faint" }),
        ]);
    }
    const pal = palette.resolve(env.Theme);
    const data = rm.data;
    const allItems = (data && Array.isArray(data.items)) ? data.items : [];
    const totalTok = (data && data.totalEstTok) || 0;

    const summaryText = data
        ? `${allItems.length} parts \u00b7 ${data.measuredPrompt > 0 ? analyze.fmtTok(data.measuredPrompt) : `~${analyze.fmtTok(totalTok)}`}`
        : "";

    let mainNode;
    if (rm.state === "loading") {
        mainNode = ui.box({ w: "full", grow: 1, minH: 200, center: true }, [
            ui.text("Loading request order\u2026", { ...SUB, color: "text-faint" }),
        ]);
    } else if (rm.state === "error" || !data) {
        mainNode = ui.box({ w: "full", grow: 1, minH: 200, center: true, px: 24 }, [
            ui.text(rm.error || "Unavailable.", { ...SUB, color: "text-muted", wrap: true }),
        ]);
    } else {
        const railEntries = buildRailEntries(allItems, rm.filter);
        const firstItemEntry = railEntries.find((e) => e.kind === "item");
        const renderRailRow = (ri) => {
            const ent = railEntries[ri];
            if (!ent) return ui.box({ w: "full", h: 32 });
            if (ent.kind === "header") {
                const sLabel = ent.slot === "system" ? "System" : ent.slot === "tools" ? "Tools" : "Messages";
                const sTokStr = ent.tokens > 0 ? analyze.fmtTok(ent.tokens) : "";
                return ui.row(
                    {
                        key: ent.key,
                        w: "full",
                        h: ent.first ? 28 : 40,
                        pt: ent.first ? 0 : 12,
                        pb: 2,
                        px: 8,
                        align: "center",
                        justify: "between",
                        shrink: false,
                    },
                    compact([
                        ui.text(`${sLabel}  ${ent.count}`, { size: 11, weight: "medium", color: "text-faint" }),
                        sTokStr && ui.text(sTokStr, { size: 11, tabular: true, color: "text-faint" }),
                    ])
                );
            }
            const it = ent.item;
            const st = palette.cat(pal, it.cat);
            const isSel = it.idx === rm.selectedIdx;
            const isHov = it.idx === rm.hoveredIdx;
            return ui.row(
                {
                    key: ent.key,
                    role: "button",
                    label: it.title,
                    w: "full",
                    h: 32,
                    px: 8,
                    gap: 9,
                    radius: 6,
                    align: "center",
                    shrink: false,
                    fill: isSel ? "surface-2" : isHov ? "surface-hover" : undefined,
                    hover: isSel ? "surface-2" : "surface-hover",
                    press: "surface-press",
                    hoverTransition: 0,
                    onHover: view.Handler((ev) => {
                        const enter = !!(ev && ev.entered);
                        const next = enter ? it.idx : (rm.hoveredIdx === it.idx ? null : rm.hoveredIdx);
                        if (next !== rm.hoveredIdx) { rm.hoveredIdx = next; bump(env); }
                    }),
                    onPress: view.Handler(() => loadRawPart(env, rm, it, false)),
                },
                [
                    ui.box({
                        w: 5,
                        h: 5,
                        radius: 1.5,
                        fill: st.dotHex,
                        opacity: isSel || isHov ? 1 : 0.52,
                        shrink: false,
                    }),
                    ui.text(it.title, {
                        size: 12.5,
                        tracking: -0.02,
                        weight: isSel ? "medium" : "regular",
                        color: isSel ? "text-chrome" : "text-muted",
                        truncate: true,
                        shrink: true,
                        minW: 0,
                        grow: 1,
                    }),
                    rText(it.estTok > 0 ? analyze.fmtTok(it.estTok) : "—", 36, {
                        size: 11,
                        tabular: true,
                        weight: isSel ? "medium" : "regular",
                        color: isSel ? "text-chrome" : "text-faint",
                        opacity: isSel ? 1 : 0.78,
                        noWrap: true,
                    }),
                ]
            );
        };
        const railRowVersions = railEntries.map((ent) =>
            ent.kind === "header"
                ? `h:${ent.count}:${ent.tokens}`
                : `${ent.item.idx === rm.selectedIdx ? 1 : 0}:${ent.item.idx === rm.hoveredIdx ? 1 : 0}`
        );
        const sel = allItems[rm.selectedIdx] || (firstItemEntry ? firstItemEntry.item : null);
        const selSt = sel ? palette.cat(pal, sel.cat) : null;
        const ps = rm.partState && sel && (rm.partState.idx === sel.idx || rm.partLoading) ? rm.partState : null;
        const isSwapping = !!rm.partLoading && (!rm.partState || (sel && rm.partState.idx !== sel.idx));
        const hasPrev = sel && sel.idx > 0;
        const hasNext = sel && sel.idx < allItems.length - 1;

        let readerBody;
        if (!sel) {
            readerBody = ui.box({ w: "full", grow: 1, center: true }, [
                ui.text("Select a part to inspect.", { ...SUB, color: "text-faint" }),
            ]);
        } else if (!ps || ps.status === "loading") {
            readerBody = ui.box({ w: "full", grow: 1, center: true }, [
                ui.text("Loading\u2026", { ...SUB, color: "text-faint" }),
            ]);
        } else if (ps.status === "error") {
            readerBody = ui.box({ w: "full", grow: 1, center: true, px: 28 }, [
                ui.text(ps.error || "Unavailable.", { ...SUB, color: "text-muted", wrap: true }),
            ]);
        }
        const toolParsed = ps && ps.status === "ready" ? parseToolPayload(ps.text) : null;
        const tMode = toolParsed ? (rm.toolTab || "all") : "all";
        const copyText = toolParsed
            ? (tMode === "input" ? toolParsed.inp : tMode === "output" ? toolParsed.out : tMode === "error" ? toolParsed.err : ps.text)
            : (ps && ps.text) || "";
        const copyLabel = toolParsed && tMode !== "all" ? `Copy ${tMode}` : "Copy";
        const imgCards = ps && ps.status === "ready" ? buildImagePreviews(env, ps.images) : [];

        if (!sel || !ps || ps.status !== "ready") {
            // keep existing readerBody
        } else if (toolParsed) {
            let contentNodes;
            if (tMode === "input") {
                contentNodes = [
                    ui.text(toolParsed.inp || "(empty)", { size: 12, mono: true, lineHeight: 20, wrap: true, selectable: true, color: "text-chrome" }),
                ];
            } else if (tMode === "output") {
                contentNodes = compact([
                    ui.text(toolParsed.out || "(empty)", { size: 12, mono: true, lineHeight: 20, wrap: true, selectable: true, color: "text-chrome" }),
                    ...imgCards,
                ]);
            } else if (tMode === "error" && toolParsed.err) {
                contentNodes = [
                    ui.text(toolParsed.err, { size: 12, mono: true, lineHeight: 20, wrap: true, selectable: true, color: "status-danger" }),
                ];
            } else {
                contentNodes = [
                    ui.col({ w: "full", gap: 8 }, [
                        ui.text("Input", { size: 11, weight: "medium", color: "text-faint" }),
                        ui.text(toolParsed.inp || "(empty)", { size: 12, mono: true, lineHeight: 20, wrap: true, selectable: true, color: "text-chrome" }),
                    ]),
                    ui.box({ w: "full", h: 0.5, fill: "border-weak", my: 4 }),
                    ui.col({ w: "full", gap: 8 }, [
                        ui.text("Output", { size: 11, weight: "medium", color: "text-faint" }),
                        ui.text(toolParsed.out || "(empty)", { size: 12, mono: true, lineHeight: 20, wrap: true, selectable: true, color: "text-muted" }),
                    ]),
                ];
                if (imgCards.length > 0) {
                    contentNodes.push(...imgCards);
                }
                if (toolParsed.err) {
                    contentNodes.push(ui.box({ w: "full", h: 0.5, fill: "border-weak", my: 4 }));
                    contentNodes.push(ui.col({ w: "full", gap: 8 }, [
                        ui.text("Error", { size: 11, weight: "medium", color: "status-danger" }),
                        ui.text(toolParsed.err, { size: 12, mono: true, lineHeight: 20, wrap: true, selectable: true, color: "status-danger" }),
                    ]));
                }
            }
            const scrollHandler = tMode === "all"
                ? view.Handler((ev) => {
                    const fy = ev && typeof ev.fy === "number" ? ev.fy : 0;
                    let sec = "input";
                    if (toolParsed.err && fy >= Math.max(0.05, toolParsed.errFrac - 0.04)) sec = "error";
                    else if (fy >= Math.max(0.05, toolParsed.outFrac - 0.04)) sec = "output";
                    if (sec !== rm.toolScrollSec) {
                        rm.toolScrollSec = sec;
                        bump(env);
                    }
                })
                : undefined;
            readerBody = ui.col(
                { key: `rp-body-${ps.idx}-${tMode}`, w: "full", grow: 1, minH: 0, scrollY: true, onScroll: scrollHandler, px: 24, py: 18, gap: 12, opacity: isSwapping ? 0.45 : 1 },
                contentNodes
            );
        } else {
            readerBody = ui.col(
                { key: `rp-body-${ps.idx}`, w: "full", grow: 1, minH: 0, scrollY: true, px: 24, py: 18, gap: 14, opacity: isSwapping ? 0.45 : 1 },
                compact([
                    ps.text && ui.text(ps.text, {
                        size: 12,
                        mono: true,
                        lineHeight: 20,
                        wrap: true,
                        selectable: true,
                        color: "text-chrome",
                    }),
                    ...imgCards,
                ])
            );
        }

        const stickyBar = toolParsed
            ? ui.row(
                {
                    w: "full",
                    h: 32,
                    px: 18,
                    gap: 4,
                    align: "center",
                    justify: "between",
                    fill: "surface-1",
                    shrink: false,
                },
                [
                    ui.row({ gap: 2, align: "center" }, compact([
                        stickySecBtn(view, "ts-all", "All", 0, tMode === "all", false, false, () => {
                            rm.toolTab = "all";
                            bump(env);
                        }),
                        stickySecBtn(view, "ts-in", "Input", toolParsed.inTok, tMode === "input", tMode === "all" && rm.toolScrollSec === "input", false, () => {
                            rm.toolTab = tMode === "input" ? "all" : "input";
                            bump(env);
                        }),
                        stickySecBtn(view, "ts-out", "Output", toolParsed.outTok, tMode === "output", tMode === "all" && rm.toolScrollSec === "output", false, () => {
                            rm.toolTab = tMode === "output" ? "all" : "output";
                            bump(env);
                        }),
                        toolParsed.err &&
                            stickySecBtn(view, "ts-err", "Error", toolParsed.errTok, tMode === "error", tMode === "all" && rm.toolScrollSec === "error", true, () => {
                                rm.toolTab = tMode === "error" ? "all" : "error";
                                bump(env);
                            }),
                    ])),
                ].filter(Boolean)
            )
            : null;

        // Crisp, untruncated reader subtitle — exact chars & offset tucked cleanly into tooltip!
        const ch = (ps && ps.chars) || (sel && sel.chars) || 0;
        const selSubShort = sel
            ? compact([sel.wire, sel.estTok > 0 ? `~${analyze.fmtExact(sel.estTok)} tok` : "request-time"]).join(" \u00b7 ")
            : "";
        const selSubHelp = sel
            ? compact([
                ch > 0 ? `${analyze.fmtExact(ch)} chars` : "",
                totalTok > 0 ? `offset ~${analyze.fmtExact(sel.offsetTok)} tok` : "",
                (ps && ps.meta) || sel.meta || "",
            ]).join(" \u00b7 ")
            : undefined;

        mainNode = ui.col({ w: "full", grow: 1, minH: 0, gap: 16 }, [
            buildOrderTape(env, view, pal, rm, allItems, totalTok),
            ui.row({ w: "full", grow: 1, minH: 0, gap: 18 }, [
                // Windowed borderless sidebar list with automatic scrollToIndex when opened from a Ledger row, tape click, or < > stepper!
                railEntries.length > 0
                    ? ui.virtualList({
                        key: `rr-vlist-${rm.filter}`,
                        w: 276,
                        shrink: false,
                        h: "full",
                        pr: 4,
                        gap: 1,
                        count: railEntries.length,
                        estimatedRowHeight: 32,
                        version: `${rm.seq}:${rm.filter}:${railEntries.length}:${pal.key}`,
                        rowVersions: railRowVersions,
                        rowKey: (ri) => (railEntries[ri] ? railEntries[ri].key : String(ri)),
                        renderRow: renderRailRow,
                        scrollToIndex: rm.scrollToRow,
                    })
                    : ui.box({ w: 276, shrink: false, h: "full", py: 32, center: true }, [
                        ui.text("No parts in this section.", { ...SUB, color: "text-faint" }),
                    ]),
                // Single elevated editorial reading sheet
                ui.col(
                    {
                        w: "full",
                        grow: 1,
                        minW: 0,
                        h: "full",
                        radius: 8,
                        fill: "surface-1",
                        border: "border-weak",
                        borderWidth: 0.5,
                        clip: true,
                    },
                    compact([
                        sel &&
                            ui.row(
                                {
                                    w: "full",
                                    h: 60,
                                    pl: 24,
                                    pr: 15,
                                    gap: 12,
                                    align: "center",
                                    justify: "between",
                                    shrink: false,
                                },
                                [
                                    ui.col({ grow: 1, shrink: true, minW: 0, gap: 3 }, [
                                        ui.row({ gap: 8, align: "center" }, compact([
                                            selSt && ui.icon(CAT_ICON[sel.cat] || "file-document", { size: 13, color: selSt.iconHex }),
                                            ui.text(sel.title, {
                                                size: 13.5,
                                                tracking: -0.03,
                                                weight: "medium",
                                                color: "text-chrome",
                                                truncate: true,
                                                shrink: true,
                                                minW: 0,
                                            }),
                                        ])),
                                        ui.text(selSubShort, {
                                            size: 11,
                                            tabular: true,
                                            color: "text-faint",
                                            truncate: true,
                                            shrink: true,
                                            minW: 0,
                                            help: selSubHelp || undefined,
                                        }),
                                    ]),
                                    ui.row({ gap: 4, align: "center", shrink: false }, compact([
                                        ui.box(
                                            {
                                                key: "rp-prev",
                                                role: "button",
                                                label: "Previous part",
                                                w: 26,
                                                h: 26,
                                                center: true,
                                                radius: 5,
                                                opacity: hasPrev ? 1 : 0.25,
                                                hover: hasPrev ? "surface-hover" : undefined,
                                                press: hasPrev ? "surface-press" : undefined,
                                                onPress: hasPrev ? view.Handler(() => { const t = allItems[sel.idx - 1]; if (rm.filter !== "all" && rm.filter !== t.slot) rm.filter = "all"; loadRawPart(env, rm, t, true); }) : undefined,
                                            },
                                            [ui.text("\u2039", { size: 15, color: "text-muted" })]
                                        ),
                                        ui.box(
                                            {
                                                key: "rp-next",
                                                role: "button",
                                                label: "Next part",
                                                w: 26,
                                                h: 26,
                                                center: true,
                                                radius: 5,
                                                opacity: hasNext ? 1 : 0.25,
                                                hover: hasNext ? "surface-hover" : undefined,
                                                press: hasNext ? "surface-press" : undefined,
                                                onPress: hasNext ? view.Handler(() => { const t = allItems[sel.idx + 1]; if (rm.filter !== "all" && rm.filter !== t.slot) rm.filter = "all"; loadRawPart(env, rm, t, true); }) : undefined,
                                            },
                                            [ui.text("\u203a", { size: 15, color: "text-muted" })]
                                        ),
                                        rawActionBtn(
                                            view,
                                            "rp-copy",
                                            "copy",
                                            "Copy",
                                            !(ps && ps.status === "ready" && copyText),
                                            () => {
                                                if (!copyText) return;
                                                env.System.CopyText(copyText);
                                                env.Toast.Info(copyLabel === "Copy" ? "Copied part" : `Copied ${tMode}`, sel.title);
                                            }
                                        ),
                                    ])),
                                ]
                            ),
                        sel && ui.box({ w: "full", h: 0.5, fill: "border-weak", shrink: false }),
                        stickyBar,
                        stickyBar && ui.box({ w: "full", h: 0.5, fill: "border-weak", opacity: 0.65, shrink: false }),
                        readerBody,
                    ])
                ),
            ]),
        ]);
    }

    return ui.col({ key: "ctx-raw-dlg", w: "full", h: "full" }, [
        ui.dialogHeader({
            title: "Raw context",
            closeLabel: "Close",
            wrapTitle: false,
        }),
        ui.col({ w: "full", grow: 1, minH: 0, px: 24, pt: 2, pb: 22, gap: 16 }, [
            ui.row({ w: "full", h: 28, align: "center", justify: "between", gap: 12, shrink: false }, compact([
                ui.row({ gap: 2, align: "center" }, [
                    rawFilterTab(view, "rm-f-all", "All", rm.filter === "all", () => { rm.filter = "all"; rm.scrollToRow = rowIndexForPart(buildRailEntries(allItems, "all"), rm.selectedIdx); bump(env); }),
                    rawFilterTab(view, "rm-f-sys", "System", rm.filter === "system", () => { rm.filter = "system"; rm.scrollToRow = 0; bump(env); }),
                    rawFilterTab(view, "rm-f-tls", "Tools", rm.filter === "tools", () => { rm.filter = "tools"; rm.scrollToRow = 0; bump(env); }),
                    rawFilterTab(view, "rm-f-msg", "Messages", rm.filter === "messages", () => { rm.filter = "messages"; rm.scrollToRow = rowIndexForPart(buildRailEntries(allItems, "messages"), rm.selectedIdx) ?? 0; bump(env); }),
                ]),
                summaryText && ui.text(summaryText, { size: 11, tabular: true, color: "text-faint", opacity: 0.8, noWrap: true }),
            ])),
            mainNode,
        ]),
    ]);
}
module.exports = { newState, panel, rawDialog, closeRawModal };