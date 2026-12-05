// Pure logical-unit vector SVG generators and double-buffered image handle cache for `plugins/perf/`.
//
// Invariants:
// - Logical SVG width/height match `viewBox="0 0 W H"` (Rune rasterizes SVGs at @2x automatically).
// - Zero text inside SVGs; every label and tick is rendered with crisp native Rune `ui.text`.
// - Strict vermilion restraint: ONLY (1) bar segment physically beyond `5.0 ms` (`workMs > 5.0`,
//   never `>= 5.0`, plus a 2px ceiling tick for `workMs > 8.0`), and (2) the single #1 eligible
//   culprit arc on the hollow F3 ring when the upstream verdict is `"breach"`.
// - Bounded handle lifetime: at most 1 displayed + 1 decoding handle per visible chart slot.

const PLOT_CAP = 180;
const BUDGET_MS = 5.0;
const CEIL_MS = 8.0;

// Calm architectural monochrome stage ramps (dark: low-contrast slate to bone; light: mist to ink).
const STAGE_RAMPS = Object.freeze({
    dark: Object.freeze(["#52525c", "#6c6c78", "#8a8a98", "#aeaebc", "#d8d8e2"]),
    light: Object.freeze(["#b0b0ba", "#90909a", "#6e6e7a", "#4a4a56", "#24242e"]),
});

function palette(dark) {
    return dark
        ? {
              stages: STAGE_RAMPS.dark,
              vermilion: "#f17471",
              grid: "rgba(255,255,255,0.075)",
              budget: "rgba(255,255,255,0.28)",
              barCalm: "#a8a8b6",
              barCalmSoft: "rgba(186,186,200,0.62)",
              p995Line: "#e4e4ec",
              allocBar: "rgba(255,255,255,0.28)",
              ramLine: "#d4d4df",
              ramFill: "rgba(214,214,224,0.08)",
              heapLine: "rgba(255,255,255,0.26)",
              peakLine: "rgba(255,255,255,0.20)",
              restTick: "rgba(255,255,255,0.52)",
              ringTrack: "rgba(255,255,255,0.08)",
          }
        : {
              stages: STAGE_RAMPS.light,
              vermilion: "#b82d35",
              grid: "rgba(0,0,0,0.07)",
              budget: "rgba(0,0,0,0.26)",
              barCalm: "#464652",
              barCalmSoft: "rgba(56,56,68,0.56)",
              p995Line: "#1e1e26",
              allocBar: "rgba(0,0,0,0.24)",
              ramLine: "#282832",
              ramFill: "rgba(40,40,50,0.065)",
              heapLine: "rgba(0,0,0,0.24)",
              peakLine: "rgba(0,0,0,0.18)",
              restTick: "rgba(0,0,0,0.46)",
              ringTrack: "rgba(0,0,0,0.08)",
          };
}

function f1(n) {
    return (Math.round(n * 10) / 10).toString();
}

function f2(n) {
    return (Math.round(n * 100) / 100).toString();
}

// Double-buffered handle cache: keeps max 1 displayed + 1 decoding image per chart slot,
// swaps only once loaded, retains last good on refusal/failure, and never retries identical failed keys.
function createCache(Images) {
    const slots = Object.create(null);

    function releaseHandle(h) {
        if (h && h.id != null) {
            Images.Release(h.id);
        }
    }

    function get(slot, key, buildSvg) {
        let entry = slots[slot];
        if (!entry) {
            entry = { displayed: null, pending: null, failedKey: null };
            slots[slot] = entry;
        }

        if (entry.displayed && entry.displayed.key === key) {
            if (entry.pending) {
                releaseHandle(entry.pending);
                entry.pending = null;
            }
            return entry.displayed.id;
        }

        if (entry.pending && entry.pending.key === key) {
            const st = Images.State(entry.pending.id);
            if (st && st.status === "loaded") {
                releaseHandle(entry.displayed);
                entry.displayed = entry.pending;
                entry.pending = null;
                return entry.displayed.id;
            }
            if (st && st.status === "failed") {
                releaseHandle(entry.pending);
                entry.pending = null;
                entry.failedKey = key;
                return entry.displayed ? entry.displayed.id : null;
            }
            return entry.displayed ? entry.displayed.id : entry.pending.id;
        }

        if (entry.failedKey === key) {
            return entry.displayed ? entry.displayed.id : null;
        }

        // Coalesce any obsolete decoding image before submitting the newest revision.
        if (entry.pending) {
            releaseHandle(entry.pending);
            entry.pending = null;
        }

        const svg = buildSvg();
        const nextId = Images.FromSvg(svg);
        if (nextId == null) {
            entry.failedKey = key;
            return entry.displayed ? entry.displayed.id : null;
        }

        entry.failedKey = null;
        const st = Images.State(nextId);
        if (st && st.status === "loaded") {
            releaseHandle(entry.displayed);
            entry.displayed = { key, id: nextId };
            return nextId;
        }
        if (st && st.status === "failed") {
            Images.Release(nextId);
            entry.failedKey = key;
            return entry.displayed ? entry.displayed.id : null;
        }
        entry.pending = { key, id: nextId };
        return entry.displayed ? entry.displayed.id : nextId;
    }

    function prune(keepList) {
        const keep = Object.create(null);
        for (let i = 0; i < keepList.length; i++) {
            keep[keepList[i]] = true;
        }
        const names = Object.keys(slots);
        for (let i = 0; i < names.length; i++) {
            const name = names[i];
            if (!keep[name]) {
                const e = slots[name];
                releaseHandle(e.displayed);
                releaseHandle(e.pending);
                delete slots[name];
            }
        }
    }

    function releaseAll() {
        const names = Object.keys(slots);
        for (let i = 0; i < names.length; i++) {
            const e = slots[names[i]];
            releaseHandle(e.displayed);
            releaseHandle(e.pending);
            delete slots[names[i]];
        }
    }

    return { get, prune, releaseAll };
}

function quantValue(bin) {
    if (!bin || typeof bin.lowerMs !== "number" || !isFinite(bin.lowerMs)) return null;
    return bin.lowerMs;
}

// Full 0–8 ms frame histogram SVG:
// - Right-aligned 180-slot ring
// - Monochrome bars growing bottom-to-top
// - Strict geometric split at y(budgetMs): ONLY pixels strictly beyond 5.0 ms turn vermilion
// - 2px ceiling tick at top for overflow frames (> 8.0 ms)
// - Calm monochrome rolling P99.5 polyline
function buildFrameHistogramSvg(frames, budgetMs, width, height, dark) {
    const w = Math.max(80, Math.round(width));
    const h = Math.max(36, Math.round(height));
    const pal = palette(dark);
    const budget = budgetMs > 0 ? budgetMs : BUDGET_MS;
    const ceil = Math.max(CEIL_MS, budget * 1.6);

    const padTop = 3;
    const padBot = 1;
    const plotH = Math.max(10, h - padTop - padBot);
    const yOf = (ms) => padTop + plotH * (1 - Math.max(0, Math.min(ms, ceil)) / ceil);
    const yZero = padTop + plotH;
    const yBudget = yOf(budget);
    const yMid = yOf(budget * 0.5);

    const out = [
        `<svg xmlns="http://www.w3.org/2000/svg" width="${w}" height="${h}" viewBox="0 0 ${w} ${h}">`,
        `<line x1="0" y1="${f1(padTop)}" x2="${w}" y2="${f1(padTop)}" stroke="${pal.grid}" stroke-width="0.75"/>`,
        `<line x1="0" y1="${f1(yMid)}" x2="${w}" y2="${f1(yMid)}" stroke="${pal.grid}" stroke-width="0.75"/>`,
        `<line x1="0" y1="${f1(yZero)}" x2="${w}" y2="${f1(yZero)}" stroke="${pal.grid}" stroke-width="0.75"/>`,
    ];

    const list = Array.isArray(frames) ? frames : [];
    const n = Math.min(list.length, PLOT_CAP);
    const slotW = w / PLOT_CAP;
    const barW = Math.max(1.0, slotW - (slotW >= 2.2 ? 0.55 : 0.25));
    const startSlot = PLOT_CAP - n;

    const calmParts = [];
    const tipParts = [];
    const overParts = [];
    const p995Pts = [];

    for (let i = 0; i < n; i++) {
        const pt = list[list.length - n + i];
        const x = (startSlot + i) * slotW;
        const ms = pt && typeof pt.workMs === "number" && isFinite(pt.workMs) ? pt.workMs : null;

        if (ms !== null && ms > 0) {
            const baseMs = Math.min(ms, budget);
            const yBase = yOf(baseMs);
            const baseH = yZero - yBase;
            if (baseH > 0.1) {
                calmParts.push(`M${f2(x)},${f2(yBase)}h${f2(barW)}v${f2(baseH)}h${f2(-barW)}Z`);
            }
            // Strict geometric boundary: ONLY render vermilion for pixels physically ABOVE budgetMs.
            if (ms > budget) {
                const topMs = Math.min(ms, ceil);
                const yTop = yOf(topMs);
                const tipH = yBudget - yTop;
                if (tipH > 0.15) {
                    tipParts.push(`M${f2(x)},${f2(yTop)}h${f2(barW)}v${f2(tipH)}h${f2(-barW)}Z`);
                }
                if (ms > ceil) {
                    const cx = f2(x);
                    overParts.push(`M${cx},0h${f2(barW)}v2h${f2(-barW)}Z`);
                }
            }
        }

        const q = quantValue(pt && pt.rollingP995);
        if (q !== null) {
            const px = x + barW * 0.5;
            const py = yOf(q);
            p995Pts.push(`${f1(px)},${f1(py)}`);
        }
    }

    if (calmParts.length > 0) {
        out.push(`<path d="${calmParts.join("")}" fill="${pal.barCalmSoft}"/>`);
    }
    if (tipParts.length > 0) {
        out.push(`<path d="${tipParts.join("")}" fill="${pal.vermilion}"/>`);
    }
    if (overParts.length > 0) {
        out.push(`<path d="${overParts.join("")}" fill="${pal.vermilion}"/>`);
    }

    // Calm monochrome dashed 5.0 ms hairline
    out.push(
        `<line x1="0" y1="${f1(yBudget)}" x2="${w}" y2="${f1(yBudget)}" stroke="${pal.budget}" stroke-width="1" stroke-dasharray="3,2.5"/>`
    );

    // Calm monochrome rolling P99.5 polyline
    if (p995Pts.length >= 2) {
        out.push(
            `<polyline points="${p995Pts.join(" ")}" fill="none" stroke="${pal.p995Line}" stroke-width="1.25" stroke-linejoin="round" stroke-linecap="round"/>`
        );
    }

    out.push("</svg>");
    return out.join("");
}

// 1:1 aligned monochrome UI-thread allocation lane directly under the frame histogram.
function buildAllocLaneSvg(frames, width, height, dark) {
    const w = Math.max(80, Math.round(width));
    const h = Math.max(12, Math.round(height));
    const pal = palette(dark);
    const list = Array.isArray(frames) ? frames : [];
    const n = Math.min(list.length, PLOT_CAP);

    let maxBytes = 64 * 1024;
    for (let i = 0; i < n; i++) {
        const b = list[list.length - n + i]?.uiAllocBytes;
        if (typeof b === "number" && isFinite(b) && b > maxBytes) {
            maxBytes = b;
        }
    }

    const slotW = w / PLOT_CAP;
    const barW = Math.max(1.0, slotW - (slotW >= 2.2 ? 0.55 : 0.25));
    const startSlot = PLOT_CAP - n;
    const parts = [];

    for (let i = 0; i < n; i++) {
        const b = list[list.length - n + i]?.uiAllocBytes;
        if (typeof b === "number" && isFinite(b) && b > 0) {
            const ratio = Math.min(1, b / maxBytes);
            const bh = Math.max(0.8, ratio * (h - 2));
            const x = (startSlot + i) * slotW;
            const y = h - bh;
            parts.push(`M${f2(x)},${f2(y)}h${f2(barW)}v${f2(bh)}h${f2(-barW)}Z`);
        }
    }

    const body = parts.length > 0 ? `<path d="${parts.join("")}" fill="${pal.allocBar}"/>` : "";
    return `<svg xmlns="http://www.w3.org/2000/svg" width="${w}" height="${h}" viewBox="0 0 ${w} ${h}"><line x1="0" y1="${h - 0.5}" x2="${w}" y2="${h - 0.5}" stroke="${pal.grid}" stroke-width="0.75"/>${body}</svg>`;
}

// Bottom · Tape horizontal 0–8 ms seismograph:
// Monochrome bars growing bottom-to-top across a dashed horizontal 5.0 ms hairline,
// vermilion STRICTLY on the segment above 5.0 ms (+ 2px >8.0 ceiling tick).
function buildHorizontalTapeSvg(frames, budgetMs, width, height, dark) {
    const w = Math.max(60, Math.round(width));
    const h = Math.max(20, Math.round(height));
    const pal = palette(dark);
    const budget = budgetMs > 0 ? budgetMs : BUDGET_MS;
    const ceil = Math.max(CEIL_MS, budget * 1.6);

    const padTop = 3;
    const padBot = 1;
    const plotH = Math.max(8, h - padTop - padBot);
    const yOf = (ms) => padTop + plotH * (1 - Math.max(0, Math.min(ms, ceil)) / ceil);
    const yZero = padTop + plotH;
    const yBudget = yOf(budget);

    const list = Array.isArray(frames) ? frames : [];
    const n = Math.min(list.length, PLOT_CAP);
    const slotW = w / PLOT_CAP;
    const barW = Math.max(1.0, slotW - (slotW >= 2.2 ? 0.55 : 0.25));
    const startSlot = PLOT_CAP - n;

    const calmParts = [];
    const tipParts = [];
    const overParts = [];

    for (let i = 0; i < n; i++) {
        const pt = list[list.length - n + i];
        const ms = pt && typeof pt.workMs === "number" && isFinite(pt.workMs) ? pt.workMs : null;
        if (ms === null || ms <= 0) continue;
        const x = (startSlot + i) * slotW;
        const yBase = yOf(Math.min(ms, budget));
        const baseH = yZero - yBase;
        if (baseH > 0.1) {
            calmParts.push(`M${f2(x)},${f2(yBase)}h${f2(barW)}v${f2(baseH)}h${f2(-barW)}Z`);
        }
        if (ms > budget) {
            const yTop = yOf(Math.min(ms, ceil));
            const tipH = yBudget - yTop;
            if (tipH > 0.15) {
                tipParts.push(`M${f2(x)},${f2(yTop)}h${f2(barW)}v${f2(tipH)}h${f2(-barW)}Z`);
            }
            if (ms > ceil) {
                overParts.push(`M${f2(x)},0h${f2(barW)}v2h${f2(-barW)}Z`);
            }
        }
    }

    const out = [
        `<svg xmlns="http://www.w3.org/2000/svg" width="${w}" height="${h}" viewBox="0 0 ${w} ${h}">`,
        `<line x1="0" y1="${f1(yZero)}" x2="${w}" y2="${f1(yZero)}" stroke="${pal.grid}" stroke-width="0.75"/>`,
    ];
    if (calmParts.length > 0) out.push(`<path d="${calmParts.join("")}" fill="${pal.barCalmSoft}"/>`);
    if (tipParts.length > 0) out.push(`<path d="${tipParts.join("")}" fill="${pal.vermilion}"/>`);
    if (overParts.length > 0) out.push(`<path d="${overParts.join("")}" fill="${pal.vermilion}"/>`);
    out.push(
        `<line x1="0" y1="${f1(yBudget)}" x2="${w}" y2="${f1(yBudget)}" stroke="${pal.budget}" stroke-width="1" stroke-dasharray="2.5,2.5"/>`,
        "</svg>"
    );
    return out.join("");
}

// Right · Tape vertical 0–8 ms seismograph:
// Monochrome bars growing LEFT-TO-RIGHT across a vertical dashed 5.0 ms hairline,
// newest frame at bottom, vermilion STRICTLY on the segment past 5.0 ms (+ 2px >8.0 ceiling tick).
function buildVerticalTapeSvg(frames, budgetMs, width, height, dark) {
    const w = Math.max(24, Math.round(width));
    const h = Math.max(80, Math.round(height));
    const pal = palette(dark);
    const budget = budgetMs > 0 ? budgetMs : BUDGET_MS;
    const ceil = Math.max(CEIL_MS, budget * 1.6);

    const padLeft = 1;
    const padRight = 3;
    const plotW = Math.max(12, w - padLeft - padRight);
    const xOf = (ms) => padLeft + plotW * (Math.max(0, Math.min(ms, ceil)) / ceil);
    const xBudget = xOf(budget);

    const list = Array.isArray(frames) ? frames : [];
    const cap = Math.min(PLOT_CAP, Math.max(48, Math.floor(h / 2.2)));
    const n = Math.min(list.length, cap);
    const slotH = h / cap;
    const barH = Math.max(1.0, slotH - (slotH >= 2.2 ? 0.55 : 0.25));
    const startSlot = cap - n;

    const calmParts = [];
    const tipParts = [];
    const overParts = [];

    for (let i = 0; i < n; i++) {
        const pt = list[list.length - n + i];
        const ms = pt && typeof pt.workMs === "number" && isFinite(pt.workMs) ? pt.workMs : null;
        if (ms === null || ms <= 0) continue;
        const y = (startSlot + i) * slotH;
        const baseW = xOf(Math.min(ms, budget)) - padLeft;
        if (baseW > 0.1) {
            calmParts.push(`M${f2(padLeft)},${f2(y)}h${f2(baseW)}v${f2(barH)}h${f2(-baseW)}Z`);
        }
        if (ms > budget) {
            const xEnd = xOf(Math.min(ms, ceil));
            const tipW = xEnd - xBudget;
            if (tipW > 0.15) {
                tipParts.push(`M${f2(xBudget)},${f2(y)}h${f2(tipW)}v${f2(barH)}h${f2(-tipW)}Z`);
            }
            if (ms > ceil) {
                overParts.push(`M${f2(w - 2)},${f2(y)}h2v${f2(barH)}h-2Z`);
            }
        }
    }

    const out = [
        `<svg xmlns="http://www.w3.org/2000/svg" width="${w}" height="${h}" viewBox="0 0 ${w} ${h}">`,
        `<line x1="${f1(padLeft)}" y1="0" x2="${f1(padLeft)}" y2="${h}" stroke="${pal.grid}" stroke-width="0.75"/>`,
    ];
    if (calmParts.length > 0) out.push(`<path d="${calmParts.join("")}" fill="${pal.barCalmSoft}"/>`);
    if (tipParts.length > 0) out.push(`<path d="${tipParts.join("")}" fill="${pal.vermilion}"/>`);
    if (overParts.length > 0) out.push(`<path d="${overParts.join("")}" fill="${pal.vermilion}"/>`);
    out.push(
        `<line x1="${f1(xBudget)}" y1="0" x2="${f1(xBudget)}" y2="${h}" stroke="${pal.budget}" stroke-width="1" stroke-dasharray="2.5,2.5"/>`,
        "</svg>"
    );
    return out.join("");
}

// Hollow F3 donut ring for the 5 stage groups.
// Only the single #1 culprit arc receives vermilion, and ONLY when `highlightCulprit` is true
// (upstream verdict === "breach" and non-zero stage total).
function buildStageRingSvg(rows, totalMs, size, dark, highlightCulprit, culpritKey) {
    const s = Math.max(48, Math.round(size));
    const pal = palette(dark);
    const stroke = Math.max(6, Math.round(s * 0.125));
    const cx = s / 2;
    const cy = s / 2;
    const r = (s - stroke) / 2 - 1;
    const circ = 2 * Math.PI * r;

    const out = [
        `<svg xmlns="http://www.w3.org/2000/svg" width="${s}" height="${s}" viewBox="0 0 ${s} ${s}">`,
        `<circle cx="${f1(cx)}" cy="${f1(cy)}" r="${f2(r)}" fill="none" stroke="${pal.ringTrack}" stroke-width="${stroke}"/>`,
    ];

    if (totalMs > 0.0001 && rows.length > 0) {
        const nonZero = rows.filter((row) => row.ms > 0.0001);
        const gapLen = nonZero.length > 1 ? 1.8 : 0;
        let offset = 0;
        for (let i = 0; i < nonZero.length; i++) {
            const row = nonZero[i];
            const frac = row.ms / totalMs;
            const segLen = Math.max(0.8, frac * circ - gapLen);
            const isCulprit = highlightCulprit && row.key === culpritKey;
            const color = isCulprit ? pal.vermilion : pal.stages[row.rampIndex % pal.stages.length];
            const dashOffset = circ * 0.25 - offset;
            out.push(
                `<circle cx="${f1(cx)}" cy="${f1(cy)}" r="${f2(r)}" fill="none" stroke="${color}" stroke-width="${stroke}" stroke-dasharray="${f2(segLen)} ${f2(Math.max(0.1, circ - segLen))}" stroke-dashoffset="${f2(dashOffset)}"/>`
            );
            offset += frac * circ;
        }
    }

    out.push("</svg>");
    return out.join("");
}

// Strictly monochrome memory sparkline (RSS line + soft area fill + dashed Heap + Peak hairline
// + vertical tick when a paired rest RSS drop occurred).
function buildMemorySparkSvg(samples, hasRestDrop, width, height, dark, mini) {
    const w = Math.max(32, Math.round(width));
    const h = Math.max(12, Math.round(height));
    const pal = palette(dark);
    const list = Array.isArray(samples) ? samples : [];

    const rssVals = [];
    const heapVals = [];
    let maxPeak = null;
    for (let i = 0; i < list.length; i++) {
        const s = list[i];
        const rss = s.residentBytes ?? s.footprintBytes ?? null;
        if (typeof rss === "number" && isFinite(rss)) rssVals.push({ i, v: rss });
        if (typeof s.heapLiveBytes === "number" && isFinite(s.heapLiveBytes) && s.heapLiveBytes >= 0) {
            heapVals.push({ i, v: s.heapLiveBytes });
        }
        const pk = s.residentPeakBytes ?? s.footprintPeakBytes ?? null;
        if (typeof pk === "number" && isFinite(pk)) {
            maxPeak = maxPeak === null ? pk : Math.max(maxPeak, pk);
        }
    }

    const out = [
        `<svg xmlns="http://www.w3.org/2000/svg" width="${w}" height="${h}" viewBox="0 0 ${w} ${h}">`,
    ];

    if (!mini) {
        out.push(
            `<line x1="0" y1="${f1(h - 0.5)}" x2="${w}" y2="${f1(h - 0.5)}" stroke="${pal.grid}" stroke-width="0.75"/>`
        );
    }

    if (rssVals.length >= 2) {
        let lo = Infinity;
        let hi = -Infinity;
        for (let i = 0; i < rssVals.length; i++) {
            if (rssVals[i].v < lo) lo = rssVals[i].v;
            if (rssVals[i].v > hi) hi = rssVals[i].v;
        }
        if (!mini) {
            for (let i = 0; i < heapVals.length; i++) {
                if (heapVals[i].v < lo) lo = heapVals[i].v;
            }
            if (maxPeak !== null && maxPeak > hi && maxPeak < hi * 1.45) {
                hi = maxPeak;
            }
        }
        const span = Math.max(hi - lo, hi * 0.08, 1024 * 1024);
        lo = Math.max(0, lo - span * 0.12);
        hi = hi + span * 0.12;
        const padY = mini ? 1.5 : 3;
        const plotH = Math.max(4, h - padY * 2);
        const denom = Math.max(1, list.length - 1);
        const xOf = (idx) => (idx / denom) * w;
        const yOf = (v) => padY + plotH * (1 - (v - lo) / (hi - lo));

        // Optional peak hairline
        if (!mini && maxPeak !== null && maxPeak <= hi && maxPeak >= lo) {
            const yp = yOf(maxPeak);
            out.push(
                `<line x1="0" y1="${f1(yp)}" x2="${w}" y2="${f1(yp)}" stroke="${pal.peakLine}" stroke-width="0.75" stroke-dasharray="2,2.5"/>`
            );
        }

        // Rest drop vertical marker at the steepest downward RSS step when paired rest drop exists
        if (!mini && hasRestDrop && rssVals.length >= 3) {
            let bestIdx = -1;
            let bestDrop = 0;
            for (let i = 1; i < rssVals.length; i++) {
                const drop = rssVals[i - 1].v - rssVals[i].v;
                if (drop > bestDrop) {
                    bestDrop = drop;
                    bestIdx = rssVals[i].i;
                }
            }
            if (bestIdx > 0) {
                const xr = xOf(bestIdx);
                out.push(
                    `<line x1="${f1(xr)}" y1="1" x2="${f1(xr)}" y2="${f1(h - 1)}" stroke="${pal.restTick}" stroke-width="0.9" stroke-dasharray="2,2"/>`
                );
            }
        }

        const linePts = rssVals.map((p) => `${f1(xOf(p.i))},${f1(yOf(p.v))}`);
        const firstX = f1(xOf(rssVals[0].i));
        const lastX = f1(xOf(rssVals[rssVals.length - 1].i));
        const areaPts = `${firstX},${f1(h - 0.5)} ${linePts.join(" ")} ${lastX},${f1(h - 0.5)}`;
        out.push(`<polygon points="${areaPts}" fill="${pal.ramFill}"/>`);

        if (!mini && heapVals.length >= 2) {
            const hPts = heapVals.map((p) => `${f1(xOf(p.i))},${f1(yOf(p.v))}`);
            out.push(
                `<polyline points="${hPts.join(" ")}" fill="none" stroke="${pal.heapLine}" stroke-width="1" stroke-dasharray="2.5,2"/>`
            );
        }

        out.push(
            `<polyline points="${linePts.join(" ")}" fill="none" stroke="${pal.ramLine}" stroke-width="${mini ? "1.15" : "1.35"}" stroke-linejoin="round" stroke-linecap="round"/>`
        );
    }

    out.push("</svg>");
    return out.join("");
}

module.exports = {
    BUDGET_MS,
    CEIL_MS,
    STAGE_RAMPS,
    createCache,
    buildFrameHistogramSvg,
    buildAllocLaneSvg,
    buildHorizontalTapeSvg,
    buildVerticalTapeSvg,
    buildStageRingSvg,
    buildMemorySparkSvg,
};