// Adaptive Swiss instrument layouts for `plugins/perf/`:
//   1. Bottom · Full  — Flush 3-column deck (48% Frame+Alloc | 27% Stages+Caches | 25% Memory)
//   2. Bottom · Tape  — Ultra-slim 52pt horizontal 0–8 ms seismograph tape
//   3. Right  · Full  — Stacked vertical column (Frame+Alloc -> Stages+Caches -> Memory)
//   4. Right  · Tape  — Sleek ~58pt vertical 0–8 ms seismograph wall tape
//
// Strict vermilion restraint (~92% serene obsidian & bone even during breach):
//   - ONLY the 5px status LED dot (when verdict === "breach"),
//   - ONLY bar pixels strictly beyond 5.0 ms (in `charts.js`),
//   - ONLY the #1 eligible culprit arc & matching 5px swatch square (when verdict === "breach").
//   - Everything else stays calm monochrome (RAM climb slope & cold cache <85% use muted amber).

const ui = require("@opencode/ui");
const charts = require("./charts");

const SECTION_LABEL = Object.freeze({
    size: 9.5,
    weight: "semibold",
    tracking: 0.7,
    mono: true,
    color: "text-weaker",
    noWrap: true,
    dir: "ltr",
});

const META_MONO = Object.freeze({
    size: 10.5,
    mono: true,
    tabular: true,
    color: "text-weak",
    noWrap: true,
    dir: "ltr",
});

const QUIET_MONO = Object.freeze({
    size: 9.5,
    mono: true,
    tabular: true,
    color: "text-weaker",
    noWrap: true,
    dir: "ltr",
});

const AXIS_TICK = Object.freeze({
    size: 8.5,
    mono: true,
    tabular: true,
    color: "text-weaker",
    noWrap: true,
    textAlign: "end",
    dir: "ltr",
});

const STAGE_DEFS = Object.freeze([
    { key: "text", label: "Text", rampIndex: 4 },
    { key: "layout", label: "Layout", rampIndex: 3 },
    { key: "paint", label: "Paint", rampIndex: 2 },
    { key: "view", label: "View", rampIndex: 1 },
    { key: "encodeSubmit", label: "Encode", rampIndex: 0 },
]);

const STAGE_PRETTY = Object.freeze({
    systemFontFallback: "FontFallback",
    glyphAtlas: "GlyphAtlas",
    textWarm: "TextWarm",
    text: "Shape",
    layout: "Layout",
    apply: "Apply",
    paint: "Paint",
    view: "View",
    commit: "Commit",
    encode: "Encode",
    submit: "Submit",
    upload: "Upload",
    runtime: "Runtime",
    other: "Other",
});

const STAGE_TO_GROUP = Object.freeze({
    text: "text",
    glyphAtlas: "text",
    textWarm: "text",
    systemFontFallback: "text",
    layout: "layout",
    apply: "layout",
    paint: "paint",
    view: "view",
    commit: "view",
    upload: "encodeSubmit",
    encode: "encodeSubmit",
    submit: "encodeSubmit",
});

function vermilionHex(dark) {
    return ui.hex(dark ? "#f17471ff" : "#b82d35ff");
}

function mutedAmberHex(dark) {
    return ui.hex(dark ? "#d8a862ff" : "#8f5f16ff");
}

function ledDot(key, dark, verdict, activityKind) {
    const fill =
        verdict === "breach"
            ? vermilionHex(dark)
            : activityKind === "phantomWake"
              ? mutedAmberHex(dark)
              : ui.hex(dark ? "#8e8e9cff" : "#6c6c78ff");
    return ui.box({ key, w: 5, h: 5, radius: 2.5, fill, shrink: false });
}

function fmt1(v) {
    return typeof v === "number" && isFinite(v) ? v.toFixed(1) : "—";
}

function fmt2(v) {
    return typeof v === "number" && isFinite(v) ? v.toFixed(2) : "—";
}

function fmtBinShort(bin) {
    if (!bin || typeof bin.lowerMs !== "number" || !isFinite(bin.lowerMs)) return "—";
    if (bin.upperExclusiveMs == null) return `≥${Math.round(bin.lowerMs)}`;
    return bin.lowerMs.toFixed(1);
}

function fmtBinRange(bin) {
    if (!bin || typeof bin.lowerMs !== "number" || !isFinite(bin.lowerMs)) return "none";
    if (bin.upperExclusiveMs == null) return `>=${bin.lowerMs.toFixed(2)} ms`;
    return `[${bin.lowerMs.toFixed(2)}, ${bin.upperExclusiveMs.toFixed(2)}) ms`;
}

function fmtMb(bytes) {
    if (typeof bytes !== "number" || !isFinite(bytes)) return "—";
    const mb = bytes / (1024 * 1024);
    if (mb >= 1024) return `${(mb / 1024).toFixed(2)}G`;
    return `${Math.round(mb)}M`;
}

function fmtAllocMean(frames) {
    if (!Array.isArray(frames) || frames.length === 0) return "—";
    let sum = 0;
    let count = 0;
    for (let i = 0; i < frames.length; i++) {
        const b = frames[i]?.uiAllocBytes;
        if (typeof b === "number" && isFinite(b)) {
            sum += b;
            count++;
        }
    }
    if (count === 0) return "—";
    const kb = sum / count / 1024;
    if (kb >= 1024) return `${(kb / 1024).toFixed(1)}M/f`;
    return `${Math.round(kb)}K/f`;
}

function latestInputMs(frames) {
    if (!Array.isArray(frames)) return null;
    for (let i = frames.length - 1; i >= 0; i--) {
        const v = frames[i]?.inputToFrameMs;
        if (typeof v === "number" && isFinite(v)) return v;
    }
    return null;
}

function fmtActivity(act, compact) {
    if (!act) return "—";
    switch (act.kind) {
        case "rest":
            return "rest";
        case "idle":
            return "idle";
        case "active": {
            const hz = typeof act.drawnHz === "number" && isFinite(act.drawnHz) ? Math.round(act.drawnHz) : 0;
            return compact ? `${hz}Hz` : `${hz} Hz`;
        }
        case "phantomWake": {
            const hz = typeof act.unchangedHz === "number" && isFinite(act.unchangedHz) ? Math.round(act.unchangedHz) : 0;
            return compact ? `!${hz}Hz` : `wake ${hz} Hz`;
        }
        default:
            return compact ? "…" : "warming";
    }
}

function fmtCachePct(counts, integerOnly) {
    if (!counts) return { text: "—", cold: false, total: 0 };
    const total = (counts.hits || 0) + (counts.misses || 0);
    if (total <= 0 || typeof counts.hitRate !== "number" || !isFinite(counts.hitRate)) {
        return { text: "—", cold: false, total: 0 };
    }
    const pct = Math.max(0, Math.min(100, counts.hitRate * 100));
    const cold = total >= 50 && pct < 85;
    return {
        text: integerOnly ? `${Math.round(pct)}%` : `${pct.toFixed(1)}%`,
        cold,
        total,
    };
}

function combinedCacheSummary(caches, integerOnly) {
    if (!caches) return { text: "—", cold: false };
    const memo = caches.memo || { hits: 0, misses: 0 };
    const paint = caches.paint || { hits: 0, misses: 0 };
    const hits = (memo.hits || 0) + (paint.hits || 0);
    const misses = (memo.misses || 0) + (paint.misses || 0);
    const total = hits + misses;
    if (total <= 0) return { text: "—", cold: false };
    const pct = (hits / total) * 100;
    return {
        text: integerOnly ? `${Math.round(pct)}%` : `${pct.toFixed(1)}%`,
        cold: total >= 50 && pct < 85,
    };
}

function extractStageRows(win, mode) {
    const spikeDetail = win.heldPeak || win.worst || (win.recentBreaches && win.recentBreaches[win.recentBreaches.length - 1]) || null;
    const src = mode === "spike" && spikeDetail && spikeDetail.stages ? spikeDetail.stages : win.meanStages;
    const groupMs = (src && src.groupMs) || {};

    let totalMs = 0;
    const rows = STAGE_DEFS.map((def) => {
        const ms = typeof groupMs[def.key] === "number" && isFinite(groupMs[def.key]) ? groupMs[def.key] : 0;
        totalMs += ms;
        return { key: def.key, label: def.label, rampIndex: def.rampIndex, ms };
    });

    rows.sort((a, b) => b.ms - a.ms);
    for (let i = 0; i < rows.length; i++) {
        rows[i].pct = totalMs > 0.0001 ? Math.round((rows[i].ms / totalMs) * 100) : 0;
    }

    const domRaw = mode === "spike" && src && src.largestWorkStage ? src.largestWorkStage : win.dominantBreachStage;
    const mappedGroup = domRaw ? STAGE_TO_GROUP[domRaw] : null;
    const culpritKey =
        mappedGroup && rows.some((r) => r.key === mappedGroup && r.ms > 0.0001)
            ? mappedGroup
            : rows[0] && rows[0].ms > 0.0001
              ? rows[0].key
              : null;

    const topRow = rows[0] && rows[0].ms > 0.0001 ? rows[0] : null;
    const culpritGroupLabel = culpritKey
        ? (STAGE_DEFS.find((d) => d.key === culpritKey)?.label || culpritKey)
        : null;
    const subPretty = domRaw ? STAGE_PRETTY[domRaw] || domRaw : null;
    const callout =
        culpritGroupLabel && subPretty && subPretty.toLowerCase() !== culpritGroupLabel.toLowerCase()
            ? `${culpritGroupLabel} · ${subPretty}`
            : culpritGroupLabel || "—";

    return { rows, totalMs, culpritKey, topRow, callout, isSpike: mode === "spike" && !!spikeDetail };
}

function latestMemory(proc) {
    if (!proc || proc.status === "unsupported") {
        return { supported: false, waiting: false, latest: null, slopeMbS: null, restDropMb: null };
    }
    const samples = Array.isArray(proc.samples) ? proc.samples : [];
    const latest = samples.length > 0 ? samples[samples.length - 1] : null;
    const slopeMbS =
        typeof proc.rssBytesPerSecond === "number" && isFinite(proc.rssBytesPerSecond)
            ? proc.rssBytesPerSecond / (1024 * 1024)
            : null;
    const restDropMb =
        typeof proc.lastRestRssDropBytes === "number" && isFinite(proc.lastRestRssDropBytes)
            ? Math.round(proc.lastRestRssDropBytes / (1024 * 1024))
            : null;
    return {
        supported: true,
        waiting: proc.status === "waiting" || !latest,
        latest,
        slopeMbS,
        restDropMb,
    };
}

function buildCopyReport(snap) {
    const w = snap.window;
    const l = w.latency;
    const p = snap.process;
    const mem = latestMemory(p);
    const memoC = fmtCachePct(w.caches && w.caches.memo, false).text;
    const paintC = fmtCachePct(w.caches && w.caches.paint, false).text;
    const appC = fmtCachePct(w.caches && w.caches.app, false).text;
    const lines = [
        `OpenCode Performance Snapshot`,
        `verdict: ${l.verdict} (${l.breaches}/${l.count} >= ${fmt1(l.budgetMs)} ms, min ${l.minimumSamples})`,
        `capture: ${w.capture} | activity: ${fmtActivity(w.activity, false)}`,
        `p50: ${fmtBinRange(l.p50)} | p95: ${fmtBinRange(l.p95)} | p99: ${fmtBinRange(l.p99)} | p99.5: ${fmtBinRange(l.p995)}`,
        `mean: ${fmt2(l.meanMs)} ms | max: ${fmt2(l.maxMs)} ms | alloc: ${fmtAllocMean(w.frames)}`,
        `caches: memo ${memoC} | paint ${paintC} | app ${appC}`,
        `dominantBreachStage: ${w.dominantBreachStage || "none"} (eligible ${w.eligibleStageFrames})`,
    ];
    if (!mem.supported) {
        lines.push(`process: unsupported (web)`);
    } else if (mem.waiting) {
        lines.push(`process: waiting`);
    } else {
        const s = mem.latest;
        const rss = fmtMb(s.residentBytes ?? s.footprintBytes);
        const peak = fmtMb(s.residentPeakBytes ?? s.footprintPeakBytes);
        const heap = fmtMb(s.heapLiveBytes);
        const commit = fmtMb(s.privateCommitBytes ?? s.anonymousResidentBytes);
        const slope = mem.slopeMbS !== null ? `${mem.slopeMbS >= 0 ? "+" : ""}${mem.slopeMbS.toFixed(2)} MB/s` : "n/a";
        const rest = mem.restDropMb !== null ? `${mem.restDropMb >= 0 ? "-" : "+"}${Math.abs(mem.restDropMb)}M` : "n/a";
        lines.push(`process: rss ${rss} | heap ${heap} | commit ${commit} | peak ${peak} | slope ${slope} | rest ${rest}`);
    }
    return lines.join("\n");
}

function chipBtn(key, label, active, dark, onPress, help) {
    const activeFill = ui.hex(dark ? "#ffffff16" : "#00000010");
    return ui.row(
        {
            key,
            role: "button",
            label,
            help: help || label,
            h: 19,
            px: 5.5,
            radius: 4,
            align: "center",
            fill: active ? activeFill : null,
            hover: "surface-hover",
            press: "surface-press",
            hoverTransition: "instant",
            shrink: false,
            onPress,
        },
        [
            ui.text(label, {
                size: 9.5,
                weight: active ? "semibold" : "medium",
                mono: true,
                color: active ? "text-strong" : "text-weak",
                noWrap: true,
                dir: "ltr",
            }),
        ]
    );
}

function controlChips(env, snap, dark, compactToggleLabel, onToggleCompact) {
    const capture = snap.window.capture;
    const isFrozen = capture === "frozen";
    const isArmed = capture === "armed";
    const ctrl = (action, arg) => {
        if (typeof env.Diagnostics.PerfControl !== "function") return;
        if (arg === undefined) env.Diagnostics.PerfControl(action);
        else env.Diagnostics.PerfControl(action, arg);
    };
    return [
        chipBtn("perf-btn-mode", compactToggleLabel, false, dark, onToggleCompact, "Switch between Full deck and compact Tape"),
        chipBtn("perf-btn-trig", "Trig", isArmed, dark, () => ctrl("capture", isArmed ? "live" : "armed"), "Arm breach trigger (freeze on first frame >= 5.0 ms)"),
        chipBtn("perf-btn-pause", isFrozen ? "Resume" : "Pause", isFrozen, dark, () => ctrl("capture", isFrozen ? "live" : "frozen"), "Freeze or resume this window monitor"),
        chipBtn("perf-btn-reset", "Reset", false, dark, () => ctrl("clear"), "Clear this window's rolling capture history"),
        chipBtn("perf-btn-copy", "Copy", false, dark, () => {
            env.System.CopyText(buildCopyReport(snap));
            env.Toast.Info("Copied performance snapshot");
        }, "Copy plain-text performance snapshot"),
    ];
}

function renderStageRows(stageData, dark, highlightCulprit, compactRow) {
    const ramp = charts.STAGE_RAMPS[dark ? "dark" : "light"];
    return stageData.rows.map((row) => {
        const isCulprit = highlightCulprit && row.key === stageData.culpritKey;
        const swatchFill = isCulprit ? vermilionHex(dark) : ui.hex(`${ramp[row.rampIndex]}ff`);
        return ui.row(
            {
                key: `perf-st-${row.key}`,
                h: compactRow ? 14.5 : 16,
                gap: 6,
                align: "center",
                w: "full",
            },
            [
                ui.box({ key: `perf-sw-${row.key}`, w: 5, h: 5, radius: 1, fill: swatchFill, shrink: false }),
                ui.text(row.label, {
                    size: 10,
                    weight: row.ms > 0 && row.key === stageData.rows[0]?.key ? "medium" : "regular",
                    mono: true,
                    color: "text-base",
                    noWrap: true,
                    grow: 1,
                    dir: "ltr",
                }),
                ui.text(`${row.pct}%`, {
                    size: 9.5,
                    mono: true,
                    tabular: true,
                    color: "text-weaker",
                    w: 26,
                    textAlign: "end",
                    noWrap: true,
                    dir: "ltr",
                }),
                ui.text(fmt2(row.ms), {
                    size: 9.5,
                    mono: true,
                    tabular: true,
                    color: "text-weak",
                    w: 30,
                    textAlign: "end",
                    noWrap: true,
                    dir: "ltr",
                }),
            ]
        );
    });
}

function renderCacheLine(key, caches, dark, includeApp) {
    const memo = fmtCachePct(caches && caches.memo, false);
    const paint = fmtCachePct(caches && caches.paint, false);
    const app = fmtCachePct(caches && caches.app, false);
    const items = [
        ui.text("memo", QUIET_MONO),
        ui.text(memo.text, {
            size: 9.5,
            mono: true,
            tabular: true,
            color: memo.cold ? mutedAmberHex(dark) : "text-weak",
            noWrap: true,
            dir: "ltr",
        }),
        ui.text("·", QUIET_MONO),
        ui.text("paint", QUIET_MONO),
        ui.text(paint.text, {
            size: 9.5,
            mono: true,
            tabular: true,
            color: paint.cold ? mutedAmberHex(dark) : "text-weak",
            noWrap: true,
            dir: "ltr",
        }),
    ];
    if (includeApp) {
        items.push(
            ui.text("·", QUIET_MONO),
            ui.text("app", QUIET_MONO),
            ui.text(app.text, {
                size: 9.5,
                mono: true,
                tabular: true,
                color: app.cold ? mutedAmberHex(dark) : "text-weak",
                noWrap: true,
                dir: "ltr",
            })
        );
    }
    return ui.row({ key, gap: 4, align: "center", clip: true }, items);
}

function metricPair(key, label, value, valueColor) {
    return ui.row({ key, w: "full", justify: "between", align: "center", h: 15 }, [
        ui.text(label, QUIET_MONO),
        ui.text(value, {
            size: 10,
            mono: true,
            tabular: true,
            color: valueColor || "text-base",
            noWrap: true,
            dir: "ltr",
        }),
    ]);
}

function memSlopeBadge(mem, dark, shortForm) {
    if (!mem.supported) {
        return ui.text("web · n/a", QUIET_MONO);
    }
    if (mem.waiting) {
        return ui.text("sampling…", QUIET_MONO);
    }
    if (mem.slopeMbS !== null && mem.slopeMbS >= 0.25) {
        const txt = shortForm ? `+${mem.slopeMbS.toFixed(1)}/s` : `+${mem.slopeMbS.toFixed(1)}M/s`;
        return ui.text(txt, {
            size: shortForm ? 9 : 9.5,
            mono: true,
            tabular: true,
            color: mutedAmberHex(dark),
            noWrap: true,
            dir: "ltr",
        });
    }
    if (mem.restDropMb !== null && mem.restDropMb !== 0) {
        const sign = mem.restDropMb > 0 ? "−" : "+";
        const txt = shortForm ? `${sign}${Math.abs(mem.restDropMb)}M` : `rest ${sign}${Math.abs(mem.restDropMb)}M`;
        return ui.text(txt, {
            size: shortForm ? 9 : 9.5,
            mono: true,
            tabular: true,
            color: "text-weak",
            noWrap: true,
            dir: "ltr",
        });
    }
    if (mem.slopeMbS !== null && mem.slopeMbS <= -0.25) {
        const txt = shortForm ? `${mem.slopeMbS.toFixed(1)}/s` : `${mem.slopeMbS.toFixed(1)}M/s`;
        return ui.text(txt, QUIET_MONO);
    }
    return ui.text("steady", QUIET_MONO);
}

// ── 1. Bottom · Full (Flush 3-column horizontal Swiss deck) ──────────────────────────────────────
function renderBottomFull(env, snap, w, h, dark) {
    const win = snap.window;
    const lat = win.latency;
    const proc = snap.process;
    const isBreach = lat.verdict === "breach";
    const mode = env.stageMode.Get() === "spike" ? "spike" : "avg";
    const stageData = extractStageRows(win, mode);
    const mem = latestMemory(proc);
    const inMs = latestInputMs(win.frames);
    const cacheSum = combinedCacheSummary(win.caches, false);

    const innerW = Math.max(480, Math.round(w));
    const innerH = Math.max(120, Math.round(h));
    const headerH = 28;
    const deckH = Math.max(90, innerH - headerH - 1);

    const col1W = Math.max(220, Math.round(innerW * 0.48));
    const col2W = Math.max(180, Math.round(innerW * 0.27));
    const col3W = Math.max(150, innerW - col1W - col2W - 2);

    const axisW = 28;
    const frameSvgW = Math.max(120, col1W - 24 - axisW - 6);
    const allocH = Math.max(18, Math.min(28, Math.round(deckH * 0.14)));
    const frameSvgH = Math.max(54, deckH - 54 - allocH);
    const ringSize = Math.max(58, Math.min(82, deckH - 68));
    const sparkW = Math.max(90, col3W - 24);
    const sparkH = Math.max(38, Math.min(64, deckH - 102));

    const themeKey = dark ? "d" : "l";
    const frameId = env.cache.get(
        "bf-frame",
        `${win.revision}:${themeKey}:${frameSvgW}x${frameSvgH}`,
        () => charts.buildFrameHistogramSvg(win.frames, lat.budgetMs, frameSvgW, frameSvgH, dark)
    );
    const allocId = env.cache.get(
        "bf-alloc",
        `${win.revision}:${themeKey}:${frameSvgW}x${allocH}`,
        () => charts.buildAllocLaneSvg(win.frames, frameSvgW, allocH, dark)
    );
    const ringId = env.cache.get(
        "bf-ring",
        `${win.revision}:${themeKey}:${mode}:${isBreach ? 1 : 0}:${ringSize}`,
        () => charts.buildStageRingSvg(stageData.rows, stageData.totalMs, ringSize, dark, isBreach, stageData.culpritKey)
    );
    const ramId = env.cache.get(
        "bf-ram",
        `${proc.revision}:${themeKey}:${sparkW}x${sparkH}`,
        () => charts.buildMemorySparkSvg(proc.samples, mem.restDropMb > 0, sparkW, sparkH, dark, false)
    );
    env.cache.prune(["bf-frame", "bf-alloc", "bf-ring", "bf-ram"]);

    // Quiet single-line header/control bar
    const headerLeft = [
        ledDot("perf-bf-led", dark, lat.verdict, win.activity.kind),
        ui.text("p99.5", QUIET_MONO),
        ui.text(`${fmtBinShort(lat.p995)} ms`, {
            size: 11.5,
            weight: "semibold",
            mono: true,
            tabular: true,
            color: "text-strong",
            noWrap: true,
            dir: "ltr",
        }),
        ui.text("·", QUIET_MONO),
        ui.text(fmtActivity(win.activity, false), META_MONO),
    ];
    if (inMs !== null) {
        headerLeft.push(ui.text("·", QUIET_MONO), ui.text(`in→f ${fmt1(inMs)} ms`, META_MONO));
    }
    headerLeft.push(
        ui.text("·", QUIET_MONO),
        ui.text("cache", QUIET_MONO),
        ui.text(cacheSum.text, {
            size: 10.5,
            mono: true,
            tabular: true,
            color: cacheSum.cold ? mutedAmberHex(dark) : "text-weak",
            noWrap: true,
            dir: "ltr",
        })
    );
    if (lat.verdict === "warming") {
        headerLeft.push(ui.text("·", QUIET_MONO), ui.text(`${lat.count}/${lat.minimumSamples}`, QUIET_MONO));
    }

    const header = ui.row(
        { key: "perf-bf-hdr", w: "full", h: headerH, px: 12, justify: "between", align: "center", shrink: false },
        [
            ui.row({ key: "perf-bf-hl", gap: 6, align: "center", clip: true }, headerLeft),
            ui.row(
                { key: "perf-bf-hr", gap: 2, align: "center", shrink: false },
                controlChips(env, snap, dark, "Tape", () => env.setCompact(true))
            ),
        ]
    );

    // Col 1: Frame + 1:1 Alloc
    const col1 = ui.col(
        { key: "perf-bf-c1", w: col1W, h: "full", px: 12, py: 8, gap: 4, shrink: false },
        [
            ui.row({ key: "perf-bf-c1h", w: "full", justify: "between", align: "center" }, [
                ui.text("FRAME", SECTION_LABEL),
                ui.text(`${lat.breaches} / ${lat.count} ≥${fmt1(lat.budgetMs)}ms`, QUIET_MONO),
            ]),
            ui.row({ key: "perf-bf-hist-row", w: "full", h: frameSvgH, gap: 6, align: "stretch" }, [
                frameId != null
                    ? ui.image({ key: "perf-bf-frame-img", image: frameId, w: frameSvgW, h: frameSvgH, fit: "fill" })
                    : ui.box({ key: "perf-bf-frame-ph", w: frameSvgW, h: frameSvgH }),
                ui.box({ key: "perf-bf-axis", w: axisW, h: frameSvgH, shrink: false }, [
                    ui.text("8.0", { ...AXIS_TICK, pin: { top: 0, right: 0 } }),
                    ui.text("5.0", { ...AXIS_TICK, pin: { top: Math.round(3 + (frameSvgH - 4) * 0.375 - 5), right: 0 } }),
                    ui.text("0", { ...AXIS_TICK, pin: { bottom: 0, right: 0 } }),
                ]),
            ]),
            ui.row({ key: "perf-bf-alloc-row", w: "full", h: allocH, gap: 6, align: "end" }, [
                allocId != null
                    ? ui.image({ key: "perf-bf-alloc-img", image: allocId, w: frameSvgW, h: allocH, fit: "fill" })
                    : ui.box({ key: "perf-bf-alloc-ph", w: frameSvgW, h: allocH }),
                ui.text("alloc", { size: 8, mono: true, color: "text-weaker", w: axisW, textAlign: "end", noWrap: true, dir: "ltr" }),
            ]),
            ui.row({ key: "perf-bf-c1f", w: "full", justify: "between", align: "center", pt: 1 }, [
                ui.text(
                    `p50 ${fmtBinShort(lat.p50)} · p95 ${fmtBinShort(lat.p95)} · p99 ${fmtBinShort(lat.p99)}`,
                    QUIET_MONO
                ),
                ui.text(`mean ${fmt1(lat.meanMs)} · max ${fmt1(lat.maxMs)}`, QUIET_MONO),
            ]),
        ]
    );

    // Col 2: Stages hollow F3 ring + 5 single-word rows + cache hit rates
    const showRingBeside = col2W >= 225;
    const ringOverlay = ui.box(
        { key: "perf-bf-ring-wrap", w: ringSize, h: ringSize, center: true, shrink: false },
        [
            ringId != null
                ? ui.image({ key: "perf-bf-ring-img", image: ringId, w: ringSize, h: ringSize, fit: "fill" })
                : ui.box({ key: "perf-bf-ring-ph", w: ringSize, h: ringSize }),
            ui.col(
                { key: "perf-bf-ring-lbl", center: true, w: ringSize, h: ringSize, pin: { top: 0, left: 0 } },
                [
                    ui.text(stageData.totalMs > 0 ? fmt1(stageData.totalMs) : "—", {
                        size: 11.5,
                        weight: "semibold",
                        mono: true,
                        tabular: true,
                        color: "text-strong",
                        noWrap: true,
                        dir: "ltr",
                    }),
                    ui.text("ms", { size: 8, mono: true, color: "text-weaker", noWrap: true, dir: "ltr" }),
                ]
            ),
        ]
    );

    const stageList = ui.col(
        { key: "perf-bf-stlist", grow: 1, minW: 0, gap: 1.5, justify: "center" },
        renderStageRows(stageData, dark, isBreach, true)
    );

    const col2 = ui.col(
        { key: "perf-bf-c2", w: col2W, h: "full", px: 12, py: 8, gap: 6, shrink: false, justify: "between" },
        [
            ui.row({ key: "perf-bf-c2h", w: "full", justify: "between", align: "center" }, [
                ui.text("STAGES", SECTION_LABEL),
                ui.row({ key: "perf-bf-stmode", gap: 1, align: "center" }, [
                    chipBtn("perf-st-avg", "Avg", mode === "avg", dark, () => env.stageMode.Set("avg"), "Mean stage durations across rolling window"),
                    chipBtn("perf-st-spk", "Spike", mode === "spike", dark, () => env.stageMode.Set("spike"), "Stage durations on held peak / worst frame"),
                ]),
            ]),
            showRingBeside
                ? ui.row({ key: "perf-bf-c2b", w: "full", grow: 1, gap: 10, align: "center" }, [ringOverlay, stageList])
                : ui.col({ key: "perf-bf-c2b", w: "full", grow: 1, gap: 4, justify: "center" }, [stageList]),
            ui.col({ key: "perf-bf-c2f", w: "full", gap: 2 }, [
                ui.row({ key: "perf-bf-culp", w: "full", justify: "between", align: "center" }, [
                    ui.text(stageData.isSpike ? "peak" : win.dominantBreachStage ? "culprit" : "largest", QUIET_MONO),
                    ui.text(stageData.callout, { size: 9.5, mono: true, color: "text-weak", noWrap: true, truncate: true, dir: "ltr" }),
                ]),
                renderCacheLine("perf-bf-caches", win.caches, dark, col2W >= 295),
            ]),
        ]
    );

    // Col 3: Memory sparkline + RSS / Heap / Native(Commit) / Peak / Alloc
    const latest = mem.latest;
    const rssStr = mem.supported ? (mem.waiting ? "—" : fmtMb(latest.residentBytes ?? latest.footprintBytes)) : "—";
    const heapStr = mem.supported && latest ? fmtMb(latest.heapLiveBytes) : "—";
    const commitLabel = latest && latest.footprintBytes != null ? "Footprint" : latest && latest.anonymousResidentBytes != null ? "Anon" : "Native";
    const commitVal = latest ? fmtMb(latest.privateCommitBytes ?? latest.anonymousResidentBytes ?? latest.footprintBytes) : "—";
    const peakStr = mem.supported && latest ? fmtMb(latest.residentPeakBytes ?? latest.footprintPeakBytes) : "—";

    const col3 = ui.col(
        { key: "perf-bf-c3", grow: 1, minW: 0, h: "full", px: 12, py: 8, gap: 5, justify: "between" },
        [
            ui.row({ key: "perf-bf-c3h", w: "full", justify: "between", align: "center" }, [
                ui.text("MEMORY", SECTION_LABEL),
                memSlopeBadge(mem, dark, false),
            ]),
            ramId != null
                ? ui.image({ key: "perf-bf-ram-img", image: ramId, w: sparkW, h: sparkH, fit: "fill" })
                : ui.box({ key: "perf-bf-ram-ph", w: sparkW, h: sparkH }),
            ui.col({ key: "perf-bf-mgrid", w: "full", gap: 1 }, [
                metricPair("perf-m-rss", "RSS", rssStr),
                metricPair("perf-m-heap", "Heap", heapStr),
                metricPair("perf-m-nat", commitLabel, commitVal),
                metricPair("perf-m-pk", "Peak", peakStr),
                metricPair("perf-m-alc", "Alloc", fmtAllocMean(win.frames)),
            ]),
        ]
    );

    return ui.col(
        { key: "perf-root-bf", w: "full", h: "full", fill: "bg-base", clip: true },
        [
            header,
            ui.divider({ key: "perf-bf-divh" }),
            ui.row({ key: "perf-bf-deck", w: "full", grow: 1, minH: 0, align: "stretch" }, [
                col1,
                ui.divider({ key: "perf-bf-d1", vertical: true }),
                col2,
                ui.divider({ key: "perf-bf-d2", vertical: true }),
                col3,
            ]),
        ]
    );
}

// ── 2. Bottom · Tape (Ultra-slim horizontal 0–8 ms seismograph tape) ─────────────────────────────
function renderBottomTape(env, snap, w, h, dark) {
    const win = snap.window;
    const lat = win.latency;
    const mem = latestMemory(snap.process);
    const stageData = extractStageRows(win, "avg");
    const cacheSum = combinedCacheSummary(win.caches, true);

    const innerW = Math.max(360, Math.round(w));
    const tapeH = Math.max(26, Math.min(38, Math.round(h) - 12));
    // Exact width reserved by px(24) + hero(96) + dividers(2) + gaps(70) + stage(46) + cache(44) + ram(66) + Full(36)
    const reservedW = 384;
    const tapeW = Math.max(100, innerW - reservedW);
    const themeKey = dark ? "d" : "l";

    const tapeId = env.cache.get(
        "bt-tape",
        `${win.revision}:${themeKey}:${tapeW}x${tapeH}`,
        () => charts.buildHorizontalTapeSvg(win.frames, lat.budgetMs, tapeW, tapeH, dark)
    );
    env.cache.prune(["bt-tape"]);

    const rssStr = mem.supported && mem.latest ? fmtMb(mem.latest.residentBytes ?? mem.latest.footprintBytes) : "—";
    const culpLabel = stageData.topRow ? stageData.topRow.label : "—";
    const culpPct = stageData.topRow ? `${stageData.topRow.pct}%` : "—";

    return ui.row(
        {
            key: "perf-root-bt",
            w: "full",
            h: "full",
            px: 12,
            gap: 10,
            align: "center",
            fill: "bg-base",
            clip: true,
        },
        [
            ui.row({ key: "perf-bt-hero", gap: 7, align: "center", shrink: false, w: 96 }, [
                ledDot("perf-bt-led", dark, lat.verdict, win.activity.kind),
                ui.col({ key: "perf-bt-htxt", gap: 0.5 }, [
                    ui.text(`p99.5 ${fmtBinShort(lat.p995)}ms`, {
                        size: 10.5,
                        weight: "semibold",
                        mono: true,
                        tabular: true,
                        color: "text-strong",
                        noWrap: true,
                        dir: "ltr",
                    }),
                    ui.text(fmtActivity(win.activity, false), QUIET_MONO),
                ]),
            ]),
            ui.box({ key: "perf-bt-v1", w: 1, h: 28, fill: "border-weak", shrink: false }),
            ui.box({ key: "perf-bt-graph", grow: 1, minW: 80, h: tapeH, center: true }, [
                tapeId != null
                    ? ui.image({ key: "perf-bt-img", image: tapeId, w: "full", h: tapeH, fit: "fill" })
                    : ui.box({ key: "perf-bt-ph", w: "full", h: tapeH }),
            ]),
            ui.box({ key: "perf-bt-v2", w: 1, h: 28, fill: "border-weak", shrink: false }),
            ui.col({ key: "perf-bt-st", w: 46, gap: 0.5, shrink: false }, [
                ui.text(culpLabel, { size: 10, mono: true, color: "text-base", noWrap: true, dir: "ltr" }),
                ui.text(culpPct, QUIET_MONO),
            ]),
            ui.col({ key: "perf-bt-cache", w: 44, gap: 0.5, shrink: false }, [
                ui.text("cache", QUIET_MONO),
                ui.text(cacheSum.text, {
                    size: 10,
                    mono: true,
                    tabular: true,
                    color: cacheSum.cold ? mutedAmberHex(dark) : "text-base",
                    noWrap: true,
                    dir: "ltr",
                }),
            ]),
            ui.col({ key: "perf-bt-ram", w: 66, gap: 0.5, shrink: false }, [
                ui.text(`RSS ${rssStr}`, { size: 10, mono: true, tabular: true, color: "text-base", noWrap: true, dir: "ltr" }),
                memSlopeBadge(mem, dark, true),
            ]),
            chipBtn("perf-bt-full", "Full", false, dark, () => env.setCompact(false), "Expand to Full 3-column performance deck"),
        ]
    );
}

// ── 3. Right · Full (Stacked vertical column for Side / Split pane) ──────────────────────────────
function renderRightFull(env, snap, w, h, dark) {
    const win = snap.window;
    const lat = win.latency;
    const proc = snap.process;
    const isBreach = lat.verdict === "breach";
    const mode = env.stageMode.Get() === "spike" ? "spike" : "avg";
    const stageData = extractStageRows(win, mode);
    const mem = latestMemory(proc);
    const inMs = latestInputMs(win.frames);

    const innerW = Math.max(220, Math.round(w));
    const axisW = 28;
    const svgW = Math.max(140, innerW - 24 - axisW - 6);
    const frameH = Math.max(92, Math.min(200, Math.round((h - 60) * 0.30)));
    const allocH = 28;
    const ringSize = innerW >= 460 ? 104 : innerW >= 320 ? 86 : 70;
    const sparkW = Math.max(140, innerW - 24);
    const sparkH = Math.max(64, Math.min(118, Math.round((h - 60) * 0.16)));
    const themeKey = dark ? "d" : "l";

    const frameId = env.cache.get(
        "rf-frame",
        `${win.revision}:${themeKey}:${svgW}x${frameH}`,
        () => charts.buildFrameHistogramSvg(win.frames, lat.budgetMs, svgW, frameH, dark)
    );
    const allocId = env.cache.get(
        "rf-alloc",
        `${win.revision}:${themeKey}:${svgW}x${allocH}`,
        () => charts.buildAllocLaneSvg(win.frames, svgW, allocH, dark)
    );
    const ringId = env.cache.get(
        "rf-ring",
        `${win.revision}:${themeKey}:${mode}:${isBreach ? 1 : 0}:${ringSize}`,
        () => charts.buildStageRingSvg(stageData.rows, stageData.totalMs, ringSize, dark, isBreach, stageData.culpritKey)
    );
    const ramId = env.cache.get(
        "rf-ram",
        `${proc.revision}:${themeKey}:${sparkW}x${sparkH}`,
        () => charts.buildMemorySparkSvg(proc.samples, mem.restDropMb > 0, sparkW, sparkH, dark, false)
    );
    env.cache.prune(["rf-frame", "rf-alloc", "rf-ring", "rf-ram"]);

    const latest = mem.latest;
    const rssStr = mem.supported ? (mem.waiting ? "—" : fmtMb(latest.residentBytes ?? latest.footprintBytes)) : "—";
    const heapStr = mem.supported && latest ? fmtMb(latest.heapLiveBytes) : "—";
    const commitLabel = latest && latest.footprintBytes != null ? "Footprint" : latest && latest.anonymousResidentBytes != null ? "Anon" : "Native";
    const commitVal = latest ? fmtMb(latest.privateCommitBytes ?? latest.anonymousResidentBytes ?? latest.footprintBytes) : "—";
    const peakStr = mem.supported && latest ? fmtMb(latest.residentPeakBytes ?? latest.footprintPeakBytes) : "—";

    const header = ui.row(
        { key: "perf-rf-hdr", w: "full", h: 30, px: 12, justify: "between", align: "center", shrink: false },
        [
            ui.row({ key: "perf-rf-hl", gap: 6, align: "center" }, [
                ledDot("perf-rf-led", dark, lat.verdict, win.activity.kind),
                ui.text("p99.5", QUIET_MONO),
                ui.text(`${fmtBinShort(lat.p995)} ms`, {
                    size: 12,
                    weight: "semibold",
                    mono: true,
                    tabular: true,
                    color: "text-strong",
                    noWrap: true,
                    dir: "ltr",
                }),
                ui.text("·", QUIET_MONO),
                ui.text(fmtActivity(win.activity, false), META_MONO),
            ]),
            ui.row({ key: "perf-rf-hr", gap: 6, align: "center", shrink: false }, [
                inMs !== null ? ui.text(`in→f ${fmt1(inMs)}ms`, QUIET_MONO) : ui.box({ key: "perf-rf-noin", w: 0, h: 0 }),
            ]),
        ]
    );

    const ringOverlay = ui.box(
        { key: "perf-rf-ring-wrap", w: ringSize, h: ringSize, center: true, shrink: false },
        [
            ringId != null
                ? ui.image({ key: "perf-rf-ring-img", image: ringId, w: ringSize, h: ringSize, fit: "fill" })
                : ui.box({ key: "perf-rf-ring-ph", w: ringSize, h: ringSize }),
            ui.col(
                { key: "perf-rf-ring-lbl", center: true, w: ringSize, h: ringSize, pin: { top: 0, left: 0 } },
                [
                    ui.text(stageData.totalMs > 0 ? fmt1(stageData.totalMs) : "—", {
                        size: 12,
                        weight: "semibold",
                        mono: true,
                        tabular: true,
                        color: "text-strong",
                        noWrap: true,
                        dir: "ltr",
                    }),
                    ui.text("ms", { size: 8, mono: true, color: "text-weaker", noWrap: true, dir: "ltr" }),
                ]
            ),
        ]
    );

    const body = ui.col(
        { key: "perf-rf-scroll", w: "full", grow: 1, minH: 0, scrollY: true },
        [
            // Section 1: Frame + 1:1 Alloc
            ui.col({ key: "perf-rf-s1", w: "full", px: 12, py: 10, gap: 5 }, [
                ui.row({ key: "perf-rf-s1h", w: "full", justify: "between", align: "center" }, [
                    ui.text("FRAME", SECTION_LABEL),
                    ui.text(`${lat.breaches} / ${lat.count} ≥${fmt1(lat.budgetMs)}ms`, QUIET_MONO),
                ]),
                ui.row({ key: "perf-rf-hist", w: "full", h: frameH, gap: 6, align: "stretch" }, [
                    frameId != null
                        ? ui.image({ key: "perf-rf-fimg", image: frameId, w: svgW, h: frameH, fit: "fill" })
                        : ui.box({ key: "perf-rf-fph", w: svgW, h: frameH }),
                    ui.box({ key: "perf-rf-axis", w: axisW, h: frameH, shrink: false }, [
                        ui.text("8.0", { ...AXIS_TICK, pin: { top: 0, right: 0 } }),
                        ui.text("5.0", { ...AXIS_TICK, pin: { top: Math.round(3 + (frameH - 4) * 0.375 - 5), right: 0 } }),
                        ui.text("0", { ...AXIS_TICK, pin: { bottom: 0, right: 0 } }),
                    ]),
                ]),
                ui.row({ key: "perf-rf-alloc", w: "full", h: allocH, gap: 6, align: "end" }, [
                    allocId != null
                        ? ui.image({ key: "perf-rf-aimg", image: allocId, w: svgW, h: allocH, fit: "fill" })
                        : ui.box({ key: "perf-rf-aph", w: svgW, h: allocH }),
                    ui.text("alloc", { size: 8, mono: true, color: "text-weaker", w: axisW, textAlign: "end", noWrap: true, dir: "ltr" }),
                ]),
                ui.row({ key: "perf-rf-qrow", w: "full", justify: "between", align: "center", pt: 2 }, [
                    ui.text(`p50 ${fmtBinShort(lat.p50)} · p95 ${fmtBinShort(lat.p95)} · p99 ${fmtBinShort(lat.p99)}`, QUIET_MONO),
                    ui.text(`max ${fmt1(lat.maxMs)} ms`, QUIET_MONO),
                ]),
            ]),
            ui.divider({ key: "perf-rf-d1" }),
            // Section 2: Stages + Caches
            ui.col({ key: "perf-rf-s2", w: "full", px: 12, py: 10, gap: 8 }, [
                ui.row({ key: "perf-rf-s2h", w: "full", justify: "between", align: "center" }, [
                    ui.text("STAGES", SECTION_LABEL),
                    ui.row({ key: "perf-rf-stmode", gap: 1 }, [
                        chipBtn("perf-rf-avg", "Avg", mode === "avg", dark, () => env.stageMode.Set("avg"), "Mean stage durations across rolling window"),
                        chipBtn("perf-rf-spk", "Spike", mode === "spike", dark, () => env.stageMode.Set("spike"), "Stage durations on held peak / worst frame"),
                    ]),
                ]),
                ui.row({ key: "perf-rf-stbody", w: "full", gap: 12, align: "center" }, [
                    ringOverlay,
                    ui.col({ key: "perf-rf-strows", grow: 1, minW: 0, gap: 2 }, renderStageRows(stageData, dark, isBreach, false)),
                ]),
                ui.row({ key: "perf-rf-culp", w: "full", justify: "between", align: "center" }, [
                    ui.text(stageData.isSpike ? "peak stage" : win.dominantBreachStage ? "dominant breach" : "largest stage", QUIET_MONO),
                    ui.text(stageData.callout, META_MONO),
                ]),
                ui.row({ key: "perf-rf-cwrap", w: "full", justify: "between", align: "center" }, [
                    ui.text("CACHE", SECTION_LABEL),
                    renderCacheLine("perf-rf-caches", win.caches, dark, innerW >= 340),
                ]),
            ]),
            ui.divider({ key: "perf-rf-d2" }),
            // Section 3: Memory + open 2x2 grid
            ui.col({ key: "perf-rf-s3", w: "full", px: 12, py: 10, gap: 7 }, [
                ui.row({ key: "perf-rf-s3h", w: "full", justify: "between", align: "center" }, [
                    ui.text("MEMORY", SECTION_LABEL),
                    memSlopeBadge(mem, dark, false),
                ]),
                ramId != null
                    ? ui.image({ key: "perf-rf-rimg", image: ramId, w: sparkW, h: sparkH, fit: "fill" })
                    : ui.box({ key: "perf-rf-rph", w: sparkW, h: sparkH }),
                ui.row({ key: "perf-rf-g1", w: "full", gap: 14, align: "stretch" }, [
                    ui.col({ key: "perf-rf-g1l", grow: 1, minW: 0, gap: 3 }, [
                        metricPair("perf-rf-rss", "RSS", rssStr),
                        metricPair("perf-rf-nat", commitLabel, commitVal),
                    ]),
                    ui.divider({ key: "perf-rf-gdiv", vertical: true }),
                    ui.col({ key: "perf-rf-g1r", grow: 1, minW: 0, gap: 3 }, [
                        metricPair("perf-rf-heap", "Heap", heapStr),
                        metricPair("perf-rf-pk", "Peak", peakStr),
                    ]),
                ]),
                metricPair("perf-rf-alc", "UI alloc / frame", fmtAllocMean(win.frames), "text-weak"),
            ]),
        ]
    );

    const footer = ui.row(
        { key: "perf-rf-ftr", w: "full", h: 28, px: 10, justify: "between", align: "center", shrink: false },
        [
            ui.row(
                { key: "perf-rf-fchips", gap: 2, align: "center" },
                controlChips(env, snap, dark, "Tape", () => env.setCompact(true))
            ),
            ui.text(win.capture === "frozen" ? "frozen" : win.capture === "armed" ? "armed" : "live", QUIET_MONO),
        ]
    );

    return ui.col(
        { key: "perf-root-rf", w: "full", h: "full", fill: "bg-base", clip: true },
        [header, ui.divider({ key: "perf-rf-hd" }), body, ui.divider({ key: "perf-rf-fd" }), footer]
    );
}

// ── 4. Right · Tape (Sleek ~58pt vertical 0–8 ms seismograph wall tape) ──────────────────────────
function renderRightTape(env, snap, w, h, dark) {
    const win = snap.window;
    const lat = win.latency;
    const proc = snap.process;
    const mem = latestMemory(proc);
    const stageData = extractStageRows(win, "avg");
    const cacheSum = combinedCacheSummary(win.caches, true);

    const slopeClimbing = mem.supported && mem.slopeMbS !== null && mem.slopeMbS >= 0.25;
    const tapeW = Math.max(36, Math.min(48, Math.round(w) - 10));
    const reservedH = slopeClimbing ? 186 : 172;
    const tapeH = Math.max(96, Math.round(h) - reservedH);
    const miniW = tapeW;
    const miniH = 16;
    const themeKey = dark ? "d" : "l";

    const vTapeId = env.cache.get(
        "rt-tape",
        `${win.revision}:${themeKey}:${tapeW}x${tapeH}`,
        () => charts.buildVerticalTapeSvg(win.frames, lat.budgetMs, tapeW, tapeH, dark)
    );
    const miniRamId = env.cache.get(
        "rt-ram",
        `${proc.revision}:${themeKey}:${miniW}x${miniH}`,
        () => charts.buildMemorySparkSvg(proc.samples, false, miniW, miniH, dark, true)
    );
    env.cache.prune(["rt-tape", "rt-ram"]);

    const rssStr = mem.supported && mem.latest ? fmtMb(mem.latest.residentBytes ?? mem.latest.footprintBytes) : "—";
    const culpShort = stageData.topRow ? stageData.topRow.label : "—";
    const culpPct = stageData.topRow ? `${stageData.topRow.pct}%` : "—";

    return ui.col(
        {
            key: "perf-root-rt",
            w: "full",
            h: "full",
            px: 4,
            py: 7,
            gap: 5,
            align: "center",
            fill: "bg-base",
            clip: true,
        },
        [
            // Top centered LED + p99.5 + ms + activity
            ui.col({ key: "perf-rt-top", w: "full", align: "center", gap: 1.5, shrink: false }, [
                ledDot("perf-rt-led", dark, lat.verdict, win.activity.kind),
                ui.text(fmtBinShort(lat.p995), {
                    size: 12,
                    weight: "semibold",
                    mono: true,
                    tabular: true,
                    color: "text-strong",
                    noWrap: true,
                    dir: "ltr",
                }),
                ui.text("ms", { size: 8, mono: true, color: "text-weaker", noWrap: true, dir: "ltr" }),
                ui.text(fmtActivity(win.activity, true), {
                    size: 8.5,
                    mono: true,
                    tabular: true,
                    color: "text-weak",
                    noWrap: true,
                    dir: "ltr",
                }),
            ]),
            ui.divider({ key: "perf-rt-d1" }),
            // Vertical 0–8 ms seismograph filling flex height
            ui.box({ key: "perf-rt-graph", w: tapeW, grow: 1, minH: 80, center: true }, [
                vTapeId != null
                    ? ui.image({ key: "perf-rt-img", image: vTapeId, w: tapeW, h: "full", fit: "fill" })
                    : ui.box({ key: "perf-rt-ph", w: tapeW, h: "full" }),
            ]),
            ui.divider({ key: "perf-rt-d2" }),
            // Bottom culprit + cache % + RSS + tiny RAM sparkline + Full chip
            ui.col({ key: "perf-rt-bot", w: "full", align: "center", gap: 2, shrink: false }, [
                ui.text(culpShort, { size: 8.5, mono: true, color: "text-base", noWrap: true, dir: "ltr" }),
                ui.text(culpPct, { size: 8, mono: true, tabular: true, color: "text-weaker", noWrap: true, dir: "ltr" }),
                ui.text(cacheSum.text, {
                    size: 8.5,
                    mono: true,
                    tabular: true,
                    color: cacheSum.cold ? mutedAmberHex(dark) : "text-weak",
                    noWrap: true,
                    dir: "ltr",
                }),
                ui.text(rssStr, {
                    size: 9,
                    mono: true,
                    tabular: true,
                    color: "text-base",
                    noWrap: true,
                    dir: "ltr",
                }),
                ...(slopeClimbing
                    ? [
                          ui.text(`+${mem.slopeMbS.toFixed(1)}/s`, {
                              size: 7.5,
                              mono: true,
                              tabular: true,
                              color: mutedAmberHex(dark),
                              noWrap: true,
                              dir: "ltr",
                          }),
                      ]
                    : []),
                miniRamId != null
                    ? ui.image({ key: "perf-rt-rimg", image: miniRamId, w: miniW, h: miniH, fit: "fill" })
                    : ui.box({ key: "perf-rt-rph", w: miniW, h: miniH }),
                ui.row(
                    {
                        key: "perf-rt-full",
                        role: "button",
                        label: "Full",
                        help: "Expand to Full vertical performance panel",
                        w: 44,
                        h: 18,
                        radius: 4,
                        center: true,
                        hover: "surface-hover",
                        press: "surface-press",
                        hoverTransition: "instant",
                        onPress: () => env.setCompact(false),
                    },
                    [
                        ui.text("Full", {
                            size: 8.5,
                            weight: "medium",
                            mono: true,
                            color: "text-weak",
                            noWrap: true,
                            dir: "ltr",
                        }),
                    ]
                ),
            ]),
        ]
    );
}

function renderPane(env, _v, props) {
    if (props && props.pane) {
        env.notePane(props.pane);
    }
    const dark = typeof env.Theme.IsDark === "function" ? !!env.Theme.IsDark() : true;
    const snap = typeof env.Diagnostics.Perf === "function" ? env.Diagnostics.Perf() : null;
    if (!snap || !snap.window) {
        env.cache.releaseAll();
        return ui.col(
            { key: "perf-unavail", w: "full", h: "full", center: true, fill: "bg-base", px: 16 },
            [ui.text("Performance monitor unavailable", QUIET_MONO)]
        );
    }

    const pane = props && props.pane ? props.pane : "bottom";
    const compact = !!(props && props.compact);
    const width = props && typeof props.width === "number" && props.width > 0 ? props.width : 640;
    const height = props && typeof props.height === "number" && props.height > 0 ? props.height : 230;

    if (pane === "bottom") {
        return compact
            ? renderBottomTape(env, snap, width, height, dark)
            : renderBottomFull(env, snap, width, height, dark);
    }
    return compact
        ? renderRightTape(env, snap, width, height, dark)
        : renderRightFull(env, snap, width, height, dark);
}

module.exports = { renderPane };