// Unified Context tab in OpenCode v2 / Anomaly design language:
//   1. Header + full-window ShareBar with 85% auto-compact needle tick
//   2. Compact proportional Map (`tab_map.js`) inside a recessed 3px-padded `surface-1` tray
//   3. Compact temporal strip (`tab_temporal.js`: `Added` | `Total` | `Cache`)
//   4. Full granular Ledger (`tab_ledger.js`: `Session` vs `Setup & rules`), synchronized cross-highlighting + drilldown

const ui = require("@opencode/ui");
const palette = require("./palette");
const sprites = require("./sprites");
const analyze = require("./analyze");
const tabMapMod = require("./tab_map");
const tabTemporalMod = require("./tab_temporal");
const tabLedgerMod = require("./tab_ledger");

let _exporter = null;
const getExporter = () => _exporter || (_exporter = require("./export.js"));
let _rawModal = null;

const LINE = Object.freeze({ size: 13, weight: "regular", lineHeight: 16, tracking: -0.04 });
const LINE_MED = Object.freeze({ size: 13, weight: "medium", lineHeight: 16, tracking: -0.04 });
const SUB = Object.freeze({ size: 12, weight: "regular", lineHeight: 16, tracking: -0.02 });
const MICRO = Object.freeze({ size: 11, weight: "regular", lineHeight: 14, tracking: 0.02 });
const SESSION_SET = new Set(["compaction", "shell", "agents", "codemode", "files", "media", "chat", "reasoning", "notices"]);
const SETUP_SET = new Set(["skills", "cm_catalog", "mcp", "agents_local", "agents_global", "baseline"]);

// Canonical Desktop icons from `rune_theme_opencode::icons::ALL` (matching `plugins/details/lists.js` & timeline).
const CAT_ICON = Object.freeze({
    shell: "console", agents: "branch-out", codemode: "code", files: "file-document",
    chat: "speech-bubble", reasoning: "brain", skills: "graduation-cap", cm_catalog: "bullet-list",
    mcp: "mcp", agents_local: "folder", agents_global: "globe", baseline: "sliders",
    media: "photo", compaction: "archive", notices: "info", unattributed: "outline-dots",
});

function compact(arr) {
    const out = [];
    for (let i = 0; i < arr.length; i++) if (arr[i]) out.push(arr[i]);
    return out;
}

const rText = (text, w, props) => ui.row({ w, justify: "end", align: "center", shrink: false }, [ui.text(text, props)]);
const fmtNum = (env, n) => env.I18n.Number(Math.round(n || 0));
const inlineDot = () => ui.box({ w: 2, h: 2, center: true, shrink: false }, [ui.box({ w: 2, h: 2, radius: 1, fill: "icon-weak" })]);
const bump = (env) => env.refresh();

const SMALL_KEY = "__small";
const HOVER_LEAVE_MS = 115;

// Explicit hover state machine (`idle | active | leaving`) shared with `raw_modal.js`.
const HOVER_IDLE = Object.freeze({ kind: "idle" });
const hoverId = (h) => (h && h.kind !== "idle" ? h.id : null);

function stepHover(h, ev) {
    const cur = h || HOVER_IDLE;
    if (ev.type === "clear") {
        const effects = [];
        if (cur.kind === "leaving" && cur.timer != null) effects.push({ kind: "cancel", timer: cur.timer });
        if (cur.kind !== "idle") effects.push({ kind: "redraw" });
        return { state: HOVER_IDLE, effects };
    }
    if (ev.type === "select") {
        if (cur.kind !== "leaving") return { state: cur, effects: [] };
        const effects = cur.timer != null ? [{ kind: "cancel", timer: cur.timer }] : [];
        if (cur.id === ev.id) return { state: { kind: "active", id: cur.id }, effects };
        effects.push({ kind: "redraw" });
        return { state: HOVER_IDLE, effects };
    }
    if (ev.type === "enter") {
        if (cur.kind === "active" && cur.id === ev.id) return { state: cur, effects: [] };
        const effects = [];
        if (cur.kind === "leaving" && cur.timer != null) effects.push({ kind: "cancel", timer: cur.timer });
        if (hoverId(cur) !== ev.id) effects.push({ kind: "redraw" });
        return { state: { kind: "active", id: ev.id }, effects };
    }
    if (ev.type === "leave") {
        if (cur.kind === "active" && cur.id === ev.id) {
            return { state: { kind: "leaving", id: ev.id, timer: null }, effects: [{ kind: "arm", id: ev.id }] };
        }
        return { state: cur, effects: [] };
    }
    if (ev.type === "timerArmed") {
        if (cur.kind === "leaving" && cur.id === ev.id && cur.timer == null) {
            return { state: { kind: "leaving", id: cur.id, timer: ev.timer }, effects: [] };
        }
        return { state: cur, effects: ev.timer != null ? [{ kind: "cancel", timer: ev.timer }] : [] };
    }
    if (ev.type === "expire" && cur.kind === "leaving" && cur.id === ev.id) {
        return { state: HOVER_IDLE, effects: [{ kind: "redraw" }] };
    }
    return { state: cur, effects: [] };
}

function runHoverEffects(holder, effects, onExpire, delayMs) {
    let redraw = false;
    for (let i = 0; i < effects.length; i++) {
        const fx = effects[i];
        if (fx.kind === "cancel") {
            clearTimeout(fx.timer);
        } else if (fx.kind === "arm") {
            const leaving = fx.id;
            const timer = setTimeout(() => onExpire(leaving), delayMs);
            const armed = stepHover(holder.hover, { type: "timerArmed", id: leaving, timer });
            holder.hover = armed.state;
            for (let j = 0; j < armed.effects.length; j++) {
                if (armed.effects[j].kind === "cancel") clearTimeout(armed.effects[j].timer);
            }
        } else if (fx.kind === "redraw") {
            redraw = true;
        }
    }
    return redraw;
}

function clearHover(holder) {
    const res = stepHover(holder.hover, { type: "clear" });
    holder.hover = res.state;
    return runHoverEffects(holder, res.effects);
}

function setHover(env, catId, ev) {
    const res = stepHover(env.state.hover, ev && ev.entered ? { type: "enter", id: catId } : { type: "leave", id: catId });
    env.state.hover = res.state;
    const redraw = runHoverEffects(env.state, res.effects, (leaving) => {
        const exp = stepHover(env.state.hover, { type: "expire", id: leaving });
        env.state.hover = exp.state;
        if (runHoverEffects(env.state, exp.effects)) bump(env);
    }, HOVER_LEAVE_MS);
    if (redraw) bump(env);
}

function toggleSelect(env, catId) {
    const res = stepHover(env.state.hover, { type: "select", id: catId });
    env.state.hover = res.state;
    runHoverEffects(env.state, res.effects);
    env.state.selectedCat = env.state.selectedCat === catId ? null : catId;
    bump(env);
}

// Small buckets that fold into the `Setup` / `Other` tile so hover/click stays bidirectional.
function computeSmallSet(snap) {
    const denom = Math.max(1, snap.measured);
    const set = new Set();
    for (const b of snap.buckets) if (b.displayTok > 0 && b.displayTok / denom < 0.018) set.add(b.id);
    return set;
}

function focusMatches(focus, catId, smallSet) {
    if (!focus) return false;
    return focus === SMALL_KEY ? smallSet.has(catId) : focus === catId;
}

function newState() {
    return {
        selectedCat: null, hover: HOVER_IDLE, timeMode: "added",
        showAllCats: Object.create(null), showAllRev: 0,
        rawOpenSeq: 0, rawOpening: 0, rawModal: null, export: { kind: "idle" },
        db: Object.create(null), cache: sprites.newCache(), lastLoaded: Object.create(null),
        lastSid: "", _derived: null, _mapCache: null, _binsCache: null,
    };
}

// Double-buffered image display using the `{ id, loaded }` record already probed by `sprites.*State`.
function readyImageInfo(env, slot, info) {
    if (info && info.id && info.loaded) {
        env.state.lastLoaded[slot] = info.id;
        return info.id;
    }
    const prev = env.state.lastLoaded[slot];
    if (prev) {
        const pst = env.Images.State(prev);
        if (pst && pst.status === "loaded") return prev;
        delete env.state.lastLoaded[slot];
    }
    return null;
}

// Cached hover-independent snapshot derivations so hovering never re-filters/re-sums buckets.
function getDerived(state, snap) {
    if (state._derived && state._derived.snap === snap) return state._derived;
    const smallSet = computeSmallSet(snap);
    const denom = snap.measured > 0 ? snap.measured : Math.max(1, snap.estTotal);
    const suppressed = snap.reconcile.kind === "mismatch";
    const useDisp = snap.measured > 0 && !suppressed;
    const railDenom = snap.limit && snap.limit > 0 ? Math.max(snap.limit, snap.measured) : Math.max(1, snap.measured);
    const safeD = Math.max(1, railDenom);

    const railSegs = [], sessionBuckets = [], setupBuckets = [];
    let shownSum = 0, sessionSum = 0, setupSum = 0, hasMediaBucket = false;
    for (let i = 0; i < snap.buckets.length; i++) {
        const b = snap.buckets[i];
        if (b.id === "media" && b.estTok > 0) hasMediaBucket = true;
        if (b.displayTok > 0 && b.displayTok / safeD >= 0.0025) {
            railSegs.push({ cat: b.id, value: b.displayTok });
            shownSum += b.displayTok;
        }
        const tok = useDisp ? b.displayTok : b.estTok;
        if (SESSION_SET.has(b.id)) { sessionBuckets.push(b); sessionSum += tok; }
        if (SETUP_SET.has(b.id)) { setupBuckets.push(b); setupSum += tok; }
    }
    if (snap.unattributedTok > 0 && snap.unattributedTok / safeD >= 0.0025) {
        railSegs.push({ cat: "unattributed", value: snap.unattributedTok });
        shownSum += snap.unattributedTok;
    }
    const hasNotch = !!(snap.compactionTrigger && snap.compactionTrigger > 0 && snap.compactionTrigger < safeD);
    const d = {
        snap, smallSet, denom, suppressed, useDisp, railSegs,
        railRemFree: Math.max(0, safeD - shownSum),
        hasNotch, notchRatio: hasNotch ? snap.compactionTrigger / safeD : 0,
        sessionBuckets, setupBuckets, sessionSum, setupSum,
        hasOtherRow: snap.reconcile.kind === "under" && snap.unattributedTok >= Math.max(400, denom * 0.015),
        hasMediaRow: snap.media.count > 0 && !hasMediaBucket,
        hasUnattrTile: snap.unattributedTok > 0 && snap.unattributedTok / Math.max(1, snap.measured) >= 0.015,
        showCache: snap.measured > 0 && (snap.cacheStepCount > 1 || snap.cacheRead > 0),
        cacheLow: snap.cacheStepCount >= 3 && snap.sessCachePct < 50,
    };
    state._derived = d;
    return d;
}

function getRawModal() {
    if (_rawModal === null) {
        _rawModal = require("./raw_modal.js").create({ CAT_ICON, SUB, rText, compact, bump, fmtNum, HOVER_IDLE, hoverId, stepHover, runHoverEffects, clearHover });
    }
    return _rawModal;
}

const SHARED = {
    LINE, LINE_MED, SUB, MICRO, SETUP_SET, CAT_ICON, SMALL_KEY,
    compact, rText, bump, setHover, toggleSelect, focusMatches, getRawModal,
};
const tabMap = tabMapMod.create(SHARED);
const tabTemporal = tabTemporalMod.create(SHARED);
const tabLedger = tabLedgerMod.create(SHARED);

function buildCacheBtn(env, view, pal, snap, cacheActive, cacheLow, compactRow) {
    const writeNote = snap.sessCacheWrite > 0 ? ` \u00b7 ${analyze.fmtTok(snap.sessCacheWrite)} write` : "";
    const missBit = snap.cacheMissCount > 0 ? ` \u00b7 ${snap.cacheMissCount} ${snap.cacheMissCount === 1 ? "miss" : "misses"} (<50%)` : "";
    const help = `Share of input tokens served from cache (${snap.compacted ? "since compaction" : "full session"} \u00b7 ${snap.cacheStepCount} ${snap.cacheStepCount === 1 ? "request" : "requests"})\n${fmtNum(env, snap.sessCacheRead)} read \u00b7 ${fmtNum(env, snap.sessCacheIn)} fresh${writeNote}\nLast request: ${snap.cachePct}%${missBit}`;
    const textCol = cacheLow ? (cacheActive ? "status-warning" : palette.withAlpha(pal.warning, 0.78)) : cacheActive ? "text-chrome" : palette.withAlpha(pal.textFaint, 0.78);
    return ui.row(
        {
            key: "u-cache-btn", role: "button", h: compactRow ? 18 : 22, px: compactRow ? 0 : 5, radius: 4, align: "center",
            hover: "surface-hover", hoverTransition: 0.18, label: `Cache hit ${snap.sessCachePctText}`, help,
            onPress: view.Handler(() => { env.state.timeMode = cacheActive ? "added" : "cache"; bump(env); }),
        },
        [ui.text(`Cache hit ${snap.sessCachePctText}`, { ...(compactRow ? MICRO : LINE), tabular: true, color: textCol, noWrap: true })]
    );
}

function buildShareRail(view, pal, snap, derived, smallSet, focusKey, hov) {
    if (derived.suppressed || snap.measured <= 0) {
        return view.Memo("ctx-rail-empty", pal.key, () => ui.box({ w: "full", h: 4, radius: 1.5, fill: "surface-2", shrink: false }));
    }
    const segs = derived.railSegs;
    let railHiMask = 0;
    if (focusKey != null) {
        for (let i = 0; i < segs.length; i++) if (focusMatches(focusKey, segs[i].cat, smallSet)) railHiMask |= (1 << i);
    }
    const railMode = focusKey == null ? 0 : (hov ? 2 : 1);
    return view.Memo("ctx-rail", `${snap.rev}:${pal.key}:${railMode}:${railHiMask}`, () => {
        const segNodes = [];
        for (let i = 0; i < segs.length; i++) {
            const seg = segs[i];
            const hi = (railHiMask & (1 << i)) !== 0;
            const dim = railMode !== 0 && !hi;
            const segAlpha = dim ? (railMode === 2 ? 0.36 : 0.28) : hi ? 1 : 0.92;
            const baseCol = seg.cat === "unattributed" ? pal.layer3 : hi ? pal.surfaceInverse : palette.cat(pal, seg.cat).dot;
            const segFill = segAlpha < 1
                ? palette.withAlpha(baseCol, segAlpha)
                : (seg.cat === "unattributed" ? "surface-3" : hi ? "surface-inverse" : palette.cat(pal, seg.cat).dotHex);
            segNodes.push(ui.box({ key: `rs-${seg.cat}`, grow: seg.value, h: 4, radius: 1, fill: segFill }));
        }
        if (derived.railRemFree > 0) segNodes.push(ui.spacer({ grow: derived.railRemFree }));
        return ui.frame(
            {
                key: "u-rail", w: "full", h: 8, shrink: false,
                help: snap.compactionTrigger ? `Tick marks auto-compact trigger (${analyze.fmtTok(snap.compactionTrigger)})` : undefined,
            },
            compact([
                ui.box({ pin: { left: 0, right: 0, top: 2 }, h: 4, radius: 1.5, fill: "surface-2" }),
                ui.row({ pin: { left: 0, right: 0, top: 2 }, h: 4, gap: 1, align: "center" }, segNodes),
                derived.hasNotch && ui.row({ pin: { left: 0, right: 0, top: 0, bottom: 0 }, align: "center" }, [
                    ui.spacer({ grow: derived.notchRatio }),
                    ui.box({ key: "rs-notch", w: 1.5, h: 8, radius: 0.75, fill: palette.withAlpha(pal.textFaint, 0.85), shrink: false }),
                    ui.spacer({ grow: Math.max(0.001, 1 - derived.notchRatio) }),
                ]),
            ])
        );
    });
}

function panel(env, view, props) {
    const sid = props.sessionId || "";
    if (env.state.lastSid !== sid) {
        env.state.lastSid = sid;
        clearHover(env.state);
        env.state.rawOpening = 0;
        env.state.selectedCat = null;
        env.state.lastLoaded = Object.create(null);
    }

    // Read host services outside `view.Memo` so `Dep::Session`, `Dep::Theme`, `Dep::Locale`,
    // `Dep::Model`, and `Dep::Image` subscriptions remain live across memo hits.
    const session = env.Sessions.Get(sid);
    const pal = palette.resolve(env.Theme);
    const localeId = env.I18n.Locale().id;
    const snap = analyze.load(env, env.state.db, sid, session);
    const derived = getDerived(env.state, snap);

    const width = props.width || 440;
    const padX = width < 380 ? 14 : 20;
    const innerW = Math.max(210, Math.floor(width - padX * 2));
    const sel = env.state.selectedCat;
    const hov = hoverId(env.state.hover);
    const timeMode = env.state.timeMode;
    const rawOpen = !!env.state.rawModal;
    const rawOpening = !!env.state.rawOpening;
    const exporting = env.state.export.kind === "exporting" && env.state.export.sessionId === sid;

    // Resolve shared SVG sprites ONCE per render (2–3 bridge calls instead of 30+ per tile).
    const showContent = snap.source !== "loading" && snap.source !== "error" && !(snap.reconcile.kind === "no_request" && snap.baseEstTok <= 0);
    const showMap = showContent && !derived.suppressed && snap.measured > 0;
    const showSteps = showContent && snap.steps.length > 0;
    const needHatch = showContent && ((showMap && derived.hasUnattrTile) || derived.hasOtherRow);
    const sheenImg = showMap ? readyImageInfo(env, "shared-sheen", sprites.sheenState(env.Images, env.state.cache, pal)) : null;
    const hatchImg = needHatch ? readyImageInfo(env, "shared-hatch", sprites.hatchState(env.Images, env.state.cache, pal)) : null;
    const dotImg = showSteps ? readyImageInfo(env, "shared-dot", sprites.dotMatrixState(env.Images, env.state.cache, pal)) : null;
    const totalImg = showSteps && timeMode === "total"
        ? readyImageInfo(env, "time-total", sprites.totalCurveState(env.Images, env.state.cache, pal, snap.steps, snap.limit, snap.compactionTrigger, snap.rev))
        : null;
    const refreshErr = snap.source !== "error" ? analyze.refreshError(env.state.db, sid) : null;

    // Outer memo short-circuits the entire panel in 1 hit when an update only touched `rawDialog`.
    const outerVer = `${snap.rev}:${refreshErr || ""}:${pal.key}:${localeId}:${padX}:${innerW}:${sel || ""}:${hov || ""}:${timeMode}:${env.state.showAllRev}:${rawOpen ? 1 : 0}:${rawOpening ? 1 : 0}:${exporting ? 1 : 0}:${sheenImg || 0}:${hatchImg || 0}:${dotImg || 0}:${totalImg || 0}`;
    const contentNode = view.Memo("ctx-panel-content", outerVer, () => {
        const { smallSet, showCache, cacheLow } = derived;
        const focusKey = hov || sel;
        const cacheActive = timeMode === "cache";
        const inlineCache = showCache && innerW >= 380;
        const stackCache = showCache && !inlineCache;
        const narrowTok = innerW < 270;

        const headTop = view.Memo(
            "ctx-head-top",
            `${snap.rev}:${sid ? 1 : 0}:${pal.key}:${localeId}:${narrowTok ? 1 : 0}:${inlineCache ? 1 : 0}:${cacheActive ? 1 : 0}:${rawOpen ? 1 : 0}:${rawOpening ? 1 : 0}:${exporting ? 1 : 0}`,
            () => {
                const heroHelp = snap.limit ? `${fmtNum(env, snap.measured)} / ${fmtNum(env, snap.limit)} tokens` : `${fmtNum(env, snap.measured)} tokens`;
                const warnTag = snap.overflow ? ui.text("Over limit", { ...MICRO, color: "status-danger-strong", noWrap: true }) : null;
                const hGap = (w) => ui.box({ w, h: 1, shrink: false });
                const tokLabel = snap.limit ? (narrowTok ? analyze.fmtTok(snap.measured) : `${analyze.fmtTok(snap.measured)} / ${analyze.fmtTok(snap.limit)}`) : "";
                const rawTextCol = rawOpening
                    ? palette.withAlpha(rawOpen ? pal.textStrong : pal.textFaint, 0.45)
                    : (rawOpen ? "text-chrome" : "text-faint");
                const exportDisabled = exporting || sid === "";
                return ui.row({ w: "full", align: "center", justify: "between", gap: 8 }, [
                    ui.row({ align: "center", gap: 0, help: heroHelp, shrink: true, minW: 0 }, compact([
                        ui.progressCircle({ appearance: "indicator", size: 16, strokeWidth: 2, percentage: snap.usagePct != null ? snap.usagePct : 0, overlay: "surface-press" }),
                        hGap(7),
                        ui.text(snap.usagePct != null ? `${snap.usagePct}%` : analyze.fmtTok(snap.measured), {
                            size: 16, weight: "medium", lineHeight: 20, tracking: -0.04, tabular: true, color: "text-chrome", noWrap: true,
                        }),
                        tokLabel && hGap(7), tokLabel && inlineDot(), tokLabel && hGap(7),
                        tokLabel && ui.text(tokLabel, { ...LINE, tabular: true, color: "text-muted", noWrap: true }),
                        inlineCache && hGap(7), inlineCache && inlineDot(), inlineCache && hGap(2),
                        inlineCache && buildCacheBtn(env, view, pal, snap, cacheActive, cacheLow, false),
                        inlineCache && warnTag && hGap(4), inlineCache && warnTag,
                    ])),
                    ui.row({ gap: 2, align: "center", shrink: false }, [
                        ui.row(
                            {
                                key: "ctx-raw-toggle", role: "button", h: 24, px: 7, center: true, radius: 4,
                                fill: rawOpen ? "surface-2" : undefined, hover: "surface-hover", hoverTransition: 0.18,
                                onPress: sid === "" ? undefined : view.Handler(() => getRawModal().openRawModal(env, sid)),
                            },
                            [ui.text("Raw", { size: 11, color: rawTextCol, noWrap: true })]
                        ),
                        ui.row(
                            {
                                key: "ctx-export", role: "button", h: 24, w: 24, center: true, radius: 4,
                                hover: "surface-hover", hoverTransition: 0.18, label: "Export session JSON", help: "Export session JSON",
                                onPress: exportDisabled ? undefined : view.Handler(() => getExporter().startExport(env, sid, bump)),
                            },
                            [ui.icon("download", { size: 13, color: exportDisabled ? palette.withAlpha(pal.iconWeak, 0.45) : "icon-weak" })]
                        ),
                    ]),
                ]);
            }
        );

        const railNode = buildShareRail(view, pal, snap, derived, smallSet, focusKey, hov);
        const headCache = stackCache
            ? view.Memo("ctx-head-cache", `${snap.rev}:${pal.key}:${localeId}:${cacheActive ? 1 : 0}`, () => {
                const warnTag = snap.overflow ? ui.text("Over limit", { ...MICRO, color: "status-danger-strong", noWrap: true }) : null;
                return ui.row({ w: "full", align: "center", justify: "between", gap: 6 }, compact([buildCacheBtn(env, view, pal, snap, cacheActive, cacheLow, true), warnTag]));
            })
            : null;
        const header = ui.col({ key: "u-head", w: "full", gap: stackCache ? 6 : 8 }, compact([headTop, railNode, headCache]));

        const body = [];
        const statusCard = (key, py, gap, children) => ui.col(
            { key, w: "full", py, px: 16, center: true, gap, radius: 6, fill: "bg-base", border: "border-base", borderWidth: 0.5 },
            children
        );
        if (snap.source === "loading") {
            body.push(statusCard("u-loading", 32, 6, [ui.text("Reading active context\u2026", { ...SUB, color: "text-muted" })]));
        } else if (snap.source === "error") {
            body.push(statusCard("u-error", 28, 8, compact([
                ui.text("Could not load breakdown", { ...LINE_MED, color: "text-chrome" }),
                snap.note && ui.text(snap.note, { ...MICRO, color: "text-faint", wrap: true, w: "full", minW: 0, shrink: true }),
                ui.row({ role: "button", h: 24, px: 10, center: true, radius: 4, fill: "surface-2", hover: "surface-hover", label: "Retry", onPress: view.Handler(() => { analyze.retry(env.state.db, sid); bump(env); }) }, [ui.text("Retry", { ...MICRO, color: "text-chrome" })]),
            ])));
        } else if (snap.reconcile.kind === "no_request" && snap.baseEstTok <= 0) {
            body.push(statusCard(undefined, 32, 4, [
                ui.text("No context yet", { ...LINE_MED, color: "text-chrome" }),
                ui.text("Send a message to see what fills the window.", { ...SUB, color: "text-muted" }),
            ]));
        } else {
            if (refreshErr) {
                body.push(view.Memo("ctx-refresh-err", `${pal.key}:${refreshErr}`, () => ui.row(
                    { w: "full", minW: 0, px: 10, py: 6, gap: 8, align: "center", justify: "between", radius: 6, fill: "surface-1", border: "border-base", borderWidth: 0.5 },
                    [
                        ui.text(`Refresh failed: ${refreshErr}`, { ...MICRO, color: "status-warning", wrap: true, w: "full", minW: 0, shrink: true, grow: 1 }),
                        ui.row({ role: "button", h: 22, px: 8, center: true, radius: 4, fill: "surface-2", hover: "surface-hover", shrink: false, label: "Retry", onPress: view.Handler(() => { analyze.retry(env.state.db, sid); bump(env); }) }, [ui.text("Retry", { ...MICRO, color: "text-chrome", noWrap: true })]),
                    ]
                )));
            }
            if (showMap) body.push(tabMap.buildMap(env, view, pal, snap, innerW, smallSet, sel, hov, sheenImg, hatchImg));
            else if (derived.suppressed) {
                body.push(view.Memo("ctx-mismatch", `${snap.rev}:${pal.key}`, () => ui.col(
                    { w: "full", minW: 0, px: 12, py: 8, radius: 6, fill: "surface-1", border: "border-base", borderWidth: 0.5 },
                    [ui.text(`Estimates exceed model total by ${snap.reconcile.overPct}%. Showing unscaled counts.`, { ...MICRO, color: "status-warning", wrap: true, w: "full", minW: 0, shrink: true })]
                )));
            }
            if (snap.reconcile.kind === "drift") {
                body.push(view.Memo("ctx-drift", `${snap.rev}:${pal.key}`, () =>
                    ui.text(`Breakdown scaled down ${snap.reconcile.overPct}% to match provider prompt total (cross-model tokenizer drift).`, { ...MICRO, color: "text-faint", wrap: true, w: "full", minW: 0, shrink: true })
                ));
            }
            if (showSteps) body.push(tabTemporal.buildTemporal(env, view, pal, snap, innerW, smallSet, focusKey, dotImg, totalImg));
            if (derived.sessionBuckets.length > 0) body.push(tabLedger.buildLedgerSection(env, view, pal, snap, derived, "sec-sess", "Session", derived.sessionBuckets, derived.sessionSum, innerW, derived.setupBuckets.length === 0, sel, hov, hatchImg));
            if (derived.setupBuckets.length > 0) body.push(tabLedger.buildLedgerSection(env, view, pal, snap, derived, "sec-setup", "Setup & rules", derived.setupBuckets, derived.setupSum, innerW, true, sel, hov, hatchImg));
        }

        return ui.col({ key: "session-usage-content", w: "full", px: padX, pt: 10, pb: 18, gap: 9 }, [header].concat(body));
    });

    return ui.col({ key: "context-tab", w: "full", h: "full", pt: props.placement === "mobile" ? 0 : 6 }, [
        ui.col({ key: "context-scroll", w: "full", grow: 1, minH: 0, scrollY: true }, [contentNode]),
    ]);
}

module.exports = {
    newState,
    panel,
    rawDialog: (env, view) => getRawModal().rawDialog(env, view),
    closeRawModal: (env) => { if (_rawModal !== null) _rawModal.closeRawModal(env); },
};
