// Compact temporal strip (`Added` | `Total` | `Cache`) for the Context tab:
// single-box bottom-aligned bars with pre-blended opaque fills over `surface-1`
// (no per-bar nested `clip_rounded` or offscreen opacity layers).

const ui = require("@opencode/ui");
const palette = require("./palette");
const analyze = require("./analyze");

function forEachBin(cols, n, fn) {
    for (let b = 0; b < cols; b++) {
        const s0 = Math.floor((b / cols) * n);
        const s1 = Math.min(n, Math.max(s0 + 1, Math.floor(((b + 1) / cols) * n)));
        fn(b, s0, s1);
    }
}

function buildBarPlot(compact, key, sharedDot, chartH, padT, padB, n, barNodes) {
    return ui.frame({ key, w: "full", h: chartH, shrink: false, clip: true }, compact([
        sharedDot && ui.image({ image: sharedDot, fit: "cover", opacity: 0.72, pin: { left: 0, top: 0, right: 0, bottom: 0 } }),
        n > 0 && ui.row({ pin: { left: 0, right: 0, top: padT, bottom: padB }, gap: 2, align: "end" }, barNodes),
    ]));
}

function barCell(key, h, fill) {
    return ui.box({ key, grow: 1, minW: 1, maxW: 28, h, radius: 1, fill });
}

function modeBtn(view, pal, key, label, active, onPress) {
    return ui.row(
        { key, role: "button", h: 18, px: 4, align: "center", radius: 3, hover: "surface-hover", hoverTransition: 0.18, label, onPress: view.Handler(onPress) },
        [ui.text(label, { size: 11, weight: active ? "medium" : "regular", lineHeight: 14, color: active ? palette.withAlpha(pal.textMuted, 0.92) : palette.withAlpha(pal.textFaint, 0.48), noWrap: true })]
    );
}

function blendBarFill(pal, baseColor, alpha) {
    return palette.hex(palette.mix(pal.layer1, baseColor, alpha));
}

function getAddedBins(state, snap, cols, innerH, smallSet) {
    const c = state._binsCache;
    if (c && c.snap === snap && c.cols === cols && c.innerH === innerH) return c;
    const steps = snap.steps || [];
    const n = steps.length;
    const bins = new Array(cols);
    let peak = 1, peakIdx = 0;

    if (n > 0) {
        forEachBin(cols, n, (b, s0, s1) => {
            const catSum = Object.create(null);
            const catSet = new Set();
            let hasSmall = false;
            let sumPos = 0;
            for (let i = s0; i < s1; i++) {
                const st = steps[i];
                const isTrueStart = i === 0 && (st.index === 1 || st.index === undefined);
                const add = Math.max(0, (isTrueStart ? st.prompt : st.delta) || 0);
                sumPos += add;
                const cat = isTrueStart ? "baseline" : st.primaryCat || "codemode";
                catSum[cat] = (catSum[cat] || 0) + (add || 1);
                catSet.add(cat);
                if (smallSet.has(cat)) hasSmall = true;
                if (Array.isArray(st.items)) {
                    for (let j = 0; j < st.items.length; j++) {
                        const it = st.items[j];
                        if (it && it.cat) {
                            catSet.add(it.cat);
                            if (smallSet.has(it.cat)) hasSmall = true;
                        }
                    }
                }
            }
            let bestC = "codemode", bestV = -1;
            for (const k in catSum) if (catSum[k] > bestV) { bestV = catSum[k]; bestC = k; }
            bins[b] = { tot: sumPos, bh: 0, catId: bestC, catSet, hasSmall };
        });
        let restPeak = 0, restIdx = 0;
        for (let b = cols >= 4 ? 1 : 0; b < cols; b++) {
            if (bins[b].tot > restPeak) { restPeak = bins[b].tot; restIdx = b; }
        }
        if (restPeak > 0) { peak = restPeak; peakIdx = restIdx; }
        else { peak = Math.max(1, bins[0].tot); peakIdx = 0; }
        for (let b = 0; b < cols; b++) {
            if (bins[b].tot > 0) {
                bins[b].bh = Math.max(3, Math.min(innerH, Math.round((bins[b].tot / peak) * innerH)));
            }
        }
    } else {
        for (let b = 0; b < cols; b++) {
            bins[b] = { tot: 0, bh: 0, catId: "codemode", catSet: new Set(), hasSmall: false };
        }
    }

    const firstIdx = n > 0 ? (steps[0].index || 1) : 1;
    const lastIdx = n > 0 ? (steps[n - 1].index || n) : 0;
    const out = {
        snap,
        cols,
        innerH,
        bins,
        peakIdx,
        leftText: n > 0 ? `#${firstIdx} \u00b7 ${analyze.fmtTok(steps[0].prompt)}` : "",
        midText: n > 1 ? `peak +${analyze.fmtTok(peak)}` : "",
        rightText: n > 0 ? `#${lastIdx} \u00b7 ${analyze.fmtTok(steps[n - 1].prompt)}` : "",
    };
    state._binsCache = out;
    return out;
}

function create(S) {
    function buildTemporal(env, view, pal, snap, innerW, smallSet, focusKey, sharedDot, totalImg) {
        const steps = snap.steps || [];
        const mode = env.state.timeMode;
        const chartH = 44;
        const n = steps.length;
        const maxCols = innerW >= 520 ? 48 : innerW >= 380 ? 36 : 26;
        const cols = Math.max(1, Math.min(maxCols, n));
        const padT = 3, padB = 1;
        const innerH = chartH - padT - padB;

        const hdrNode = view.Memo("ctx-time-hdr", `${mode}:${pal.key}`, () => {
            const title = mode === "added" ? "Added over time" : mode === "total" ? "Cumulative growth" : "Cache hit rate";
            return ui.row({ w: "full", h: 20, align: "center", justify: "between" }, [
                ui.text(title, { ...S.SUB, color: "text-muted" }),
                ui.row({ gap: 2 }, [
                    modeBtn(view, pal, "ut-a", "Added", mode === "added", () => { env.state.timeMode = "added"; S.bump(env); }),
                    modeBtn(view, pal, "ut-t", "Total", mode === "total", () => { env.state.timeMode = "total"; S.bump(env); }),
                    modeBtn(view, pal, "ut-c", "Cache", mode === "cache", () => { env.state.timeMode = "cache"; S.bump(env); }),
                ]),
            ]);
        });

        let cardNode;
        if (mode === "cache") {
            // Cache mode has zero hover dependency: memoize the entire card.
            cardNode = view.Memo("ctx-time-body-c", `${snap.rev}:${pal.key}:${cols}:${sharedDot || 0}`, () => {
                const leftText = "0\u2013100%";
                const midText = snap.cacheMissCount > 0 ? `${snap.sessCachePctText} \u00b7 ${snap.cacheMissCount} misses` : snap.sessCachePctText;
                const rightText = `last ${snap.cachePct}%`;
                const barNodes = [];
                forEachBin(cols, n, (b, s0, s1) => {
                    let sumRead = 0, sumPrompt = 0, hadMiss = false;
                    for (let i = s0; i < s1; i++) {
                        const st = steps[i];
                        sumRead += st.cacheRead || 0;
                        sumPrompt += st.prompt || 0;
                        if (i > 0 && st.prompt > 0 && (st.cacheRead || 0) / st.prompt < 0.5) hadMiss = true;
                    }
                    const pct = sumPrompt > 0 ? Math.max(0, Math.min(1, sumRead / sumPrompt)) : 0;
                    if (pct <= 0.01) {
                        const fill = blendBarFill(pal, b === 0 ? pal.layer3 : pal.warning, b === 0 ? 0.7 : 0.85);
                        barNodes.push(ui.box({ key: `cb-${b}`, grow: 1, minW: 1, maxW: 28, h: 2, radius: 0.75, fill }));
                    } else {
                        const isMiss = hadMiss && pct < 0.65;
                        const fill = blendBarFill(pal, isMiss ? pal.warning : pal.textMuted, isMiss ? 0.82 : pct >= 0.9 ? 0.85 : 0.62);
                        barNodes.push(barCell(`cb-${b}`, Math.max(3, Math.round(pct * innerH)), fill));
                    }
                });
                return ui.col(
                    { w: "full", px: 10, pt: 8, pb: 5, gap: 4, radius: 6, fill: "surface-1", border: "border-weak", borderWidth: 0.5 },
                    [
                        buildBarPlot(S.compact, "ut-cache", sharedDot, chartH, padT, padB, n, barNodes),
                        ui.row({ w: "full", align: "center", justify: "between" }, [
                            ui.text(leftText, { size: 10, tabular: true, color: "text-faint" }),
                            ui.text(midText, { size: 10, tabular: true, color: "text-faint" }),
                            ui.text(rightText, { size: 10, tabular: true, color: "text-muted" }),
                        ]),
                    ]
                );
            });
        } else if (mode === "total") {
            // Total cumulative mode has zero hover dependency: memoize the entire card.
            cardNode = view.Memo("ctx-time-body-t", `${snap.rev}:${pal.key}:${sharedDot || 0}:${totalImg || 0}`, () => {
                const firstIdx = n > 0 ? (steps[0].index || 1) : 1;
                const lastIdx = n > 0 ? (steps[n - 1].index || n) : 0;
                const leftText = n > 0 ? `#${firstIdx} \u00b7 ${analyze.fmtTok(steps[0].prompt)}` : "";
                const midText = snap.compactionTrigger ? `compact ${analyze.fmtTok(snap.compactionTrigger)}` : "";
                const rightText = n > 0 ? `#${lastIdx} \u00b7 ${analyze.fmtTok(steps[n - 1].prompt)}` : "";
                const plotNode = ui.frame({ key: "ut-total", w: "full", h: chartH, shrink: false, clip: true }, S.compact([
                    sharedDot && ui.image({ image: sharedDot, fit: "cover", opacity: 0.5, pin: { left: 0, top: 0, right: 0, bottom: 0 } }),
                    totalImg && ui.image({ image: totalImg, fit: "fill", pin: { left: 0, top: 0, right: 0, bottom: 0 } }),
                ]));
                return ui.col(
                    { w: "full", px: 10, pt: 8, pb: 5, gap: 4, radius: 6, fill: "surface-1", border: "border-weak", borderWidth: 0.5 },
                    [
                        plotNode,
                        ui.row({ w: "full", align: "center", justify: "between" }, [
                            ui.text(leftText, { size: 10, tabular: true, color: "text-faint" }),
                            ui.text(midText, { size: 10, tabular: true, color: "text-faint" }),
                            ui.text(rightText, { size: 10, tabular: true, color: "text-muted" }),
                        ]),
                    ]
                );
            });
        } else {
            const cached = getAddedBins(env.state, snap, cols, innerH, smallSet);
            const { bins, peakIdx } = cached;
            // Pack highlighted bin bitmask into two 24-bit ints (cols <= 48) so hovering across
            // categories with identical bin hits (e.g. setup categories with 0 hits) skips all bars.
            let hiLo = 0;
            let hiHi = 0;
            if (focusKey != null) {
                const isSmallFocus = focusKey === S.SMALL_KEY;
                for (let b = 0; b < cols; b++) {
                    const bin = bins[b];
                    if (bin.tot <= 0) continue;
                    const hi = isSmallFocus
                        ? (bin.hasSmall || smallSet.has(bin.catId))
                        : (bin.catSet.has(focusKey) || bin.catId === focusKey);
                    if (hi) {
                        if (b < 24) hiLo |= (1 << b);
                        else hiHi |= (1 << (b - 24));
                    }
                }
            }
            const hiSig = focusKey == null ? "0" : `1:${hiLo}:${hiHi}`;
            const plotNode = view.Memo("ctx-time-plot-a", `${snap.rev}:${pal.key}:${cols}:${sharedDot || 0}:${hiSig}`, () => {
                const barNodes = new Array(cols);
                for (let b = 0; b < cols; b++) {
                    const bin = bins[b];
                    let barState;
                    if (bin.tot <= 0) {
                        barState = 0;
                    } else if (focusKey == null) {
                        barState = b === peakIdx ? 2 : 4;
                    } else {
                        const isHi = b < 24 ? ((hiLo & (1 << b)) !== 0) : ((hiHi & (1 << (b - 24))) !== 0);
                        barState = isHi ? 3 : 1;
                    }
                    barNodes[b] = view.Memo(`ctx-tb-${b}`, `${snap.rev}:${pal.key}:${cols}:${barState}`, () => {
                        if (barState === 0) {
                            return ui.box({ key: `tb-${b}`, grow: 1, minW: 1, h: 1, fill: "surface-3" });
                        }
                        const hi = barState === 3;
                        const dim = barState === 1;
                        const isPeak = barState === 2;
                        const baseColor = hi ? pal.surfaceInverse : palette.cat(pal, bin.catId).dot;
                        const fill = blendBarFill(pal, baseColor, dim ? 0.30 : hi || isPeak ? 0.96 : 0.80);
                        return barCell(`tb-${b}`, bin.bh, fill);
                    });
                }
                return buildBarPlot(S.compact, "ut-bars", sharedDot, chartH, padT, padB, n, barNodes);
            });
            const axisNode = view.Memo("ctx-time-axis-a", `${snap.rev}:${pal.key}:${cols}`, () =>
                ui.row({ w: "full", align: "center", justify: "between" }, [
                    ui.text(cached.leftText, { size: 10, tabular: true, color: "text-faint" }),
                    ui.text(cached.midText, { size: 10, tabular: true, color: "text-faint" }),
                    ui.text(cached.rightText, { size: 10, tabular: true, color: "text-muted" }),
                ])
            );
            cardNode = ui.col(
                { w: "full", px: 10, pt: 8, pb: 5, gap: 4, radius: 6, fill: "surface-1", border: "border-weak", borderWidth: 0.5 },
                [plotNode, axisNode]
            );
        }

        return ui.col({ key: "sec-time", w: "full", gap: 4 }, [hdrNode, cardNode]);
    }

    return { buildTemporal };
}

module.exports = { create };
