// Compact proportional Map section for the Context tab:
// squarified binary treemap (`Bruls-Huizing-van Wijk`) with per-tile memoization
// and pre-blended dim colors (no per-tile offscreen layer or nested `clip_rounded`).

const ui = require("@opencode/ui");
const palette = require("./palette");
const analyze = require("./analyze");

// Squarified binary treemap (`Bruls-Huizing-van Wijk`).
function layoutTreemap(items, x0, y0, w0, h0) {
    const out = [];
    const list = items.filter((it) => it.value > 0).sort((a, b) => b.value - a.value);
    const total = list.reduce((acc, it) => acc + it.value, 0);
    if (list.length === 0 || total <= 0 || w0 <= 0 || h0 <= 0) return out;

    function worstAspect(row, rowSum, side, remSum, remArea) {
        if (rowSum <= 0 || side <= 0 || remSum <= 0 || remArea <= 0) return Infinity;
        const thickness = ((rowSum / remSum) * remArea) / side;
        if (thickness <= 0) return Infinity;
        let worst = 0;
        for (const it of row) {
            const len = ((it.value / remSum) * remArea) / thickness;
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
        let rowSum = list[idx++].value;
        while (idx < list.length) {
            const cand = list[idx];
            const curW = worstAspect(row, rowSum, side, remSum, remArea);
            row.push(cand);
            if (worstAspect(row, rowSum + cand.value, side, remSum, remArea) <= curW) { rowSum += cand.value; idx++; }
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

function create(S) {
    function getMapLayout(state, snap, pal, innerW) {
        const c = state._mapCache;
        if (c && c.snap === snap && c.palKey === pal.key && c.innerW === innerW) return c;

        const mapDenom = Math.max(1, snap.measured);
        const knownItems = [];
        let unattrTok = 0;
        let smallSum = 0;
        let smallAllSetup = true;
        let knownSum = 0;
        for (let i = 0; i < snap.buckets.length; i++) {
            const b = snap.buckets[i];
            if (b.displayTok <= 0) continue;
            if (b.displayTok / mapDenom < 0.018) {
                smallSum += b.displayTok;
                if (!S.SETUP_SET.has(b.id)) smallAllSetup = false;
                continue;
            }
            knownSum += b.displayTok;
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
            knownSum += smallSum;
            knownItems.push({
                id: "c-small",
                cat: S.SMALL_KEY,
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
        const grandSum = Math.max(1, knownSum + unattrTok);
        const unattrW = unattrTok > 0 ? mapW * (unattrTok / grandSum) : 0;
        const knownW = Math.max(0, mapW - unattrW);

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

        const specs = new Array(rects.length);
        for (let i = 0; i < rects.length; i++) {
            const r = rects[i];
            // Outer hitbox spans the exact edge-to-edge cell (zero gap between hover zones).
            const hx = Math.round(r.x);
            const hy = Math.round(r.y);
            const isRightEdge = r.x + r.w >= mapW - 0.5;
            const isBottomEdge = r.y + r.h >= mapH - 0.5;
            const hw = Math.max(2, (isRightEdge ? mapW : Math.round(r.x + r.w)) - hx);
            const hh = Math.max(2, (isBottomEdge ? mapH : Math.round(r.y + r.h)) - hy);
            const pad = 1; // crisp 2px visual tray moat between adjacent cards
            const rw = Math.max(2, hw - pad * 2);
            const rh = Math.max(2, hh - pad * 2);
            const isSmall = r.item.kind === "small";
            const isOther = r.item.kind === "other";
            const styleCat = isSmall ? "baseline" : r.item.cat;
            const st = palette.cat(pal, styleCat);
            const dispLabel = r.item.label;
            const needW = Math.ceil((dispLabel || "").length * 7.2) + 34;
            const pctText = analyze.fmtPct(r.item.share);
            const tokText = analyze.fmtTok(r.item.value);
            specs[i] = {
                id: r.item.id,
                cat: r.item.cat,
                label: dispLabel,
                hx, hy, hw, hh, pad, rw, rh,
                isSmall,
                isOther,
                needsSheen: !isOther && rw >= 12 && rh >= 12,
                fill: st.fill,
                fillHex: st.fillHex,
                icon: st.icon,
                iconName: S.CAT_ICON[styleCat] || "file-document",
                iconColor: isOther ? "text-muted" : st.iconHex,
                tileRad: Math.max(2, Math.min(4, Math.floor(Math.min(rw, rh) * 0.45))),
                showName: rw >= needW && rh >= 24,
                showVal: rw >= 48 && rh >= 42,
                tall: rw >= 90 && rh >= 56,
                pctText,
                tokText,
                helpBase: `${dispLabel} \u00b7 ${tokText} (${pctText})`,
            };
        }

        const layout = { snap, palKey: pal.key, innerW, trayPad, mapW, mapH, specs };
        state._mapCache = layout;
        return layout;
    }

    function buildMap(env, view, pal, snap, innerW, smallSet, sel, hov, sheenImg, hatchImg) {
        const focus = hov || sel;
        const layout = getMapLayout(env.state, snap, pal, innerW);
        const { trayPad, mapW, mapH, specs } = layout;

        const tiles = new Array(specs.length);
        for (let i = 0; i < specs.length; i++) {
            const t = specs[i];
            const isPinned = sel != null && (t.isSmall ? (sel === S.SMALL_KEY || smallSet.has(sel)) : sel === t.cat);
            const isFocused = focus != null && (t.isSmall ? (focus === S.SMALL_KEY || smallSet.has(focus)) : focus === t.cat);
            const isDim = focus != null && !isFocused;
            const dimKind = !isDim ? 0 : (hov ? 2 : 1);
            const tileState = (isPinned ? 8 : 0) | (isFocused ? 4 : 0) | dimKind;
            // Skip subtle top sheen on dimmed tiles so dimmed cards draw cleanly without offscreen layers.
            const bgImg = t.isOther ? hatchImg : (dimKind === 0 && t.needsSheen ? sheenImg : null);
            const bgFit = t.isOther ? "cover" : "fill";

            // Per-tile memo: sweeping hover from tile A to tile B keeps all other tiles cached.
            tiles[i] = view.Memo(`ctx-tile-${t.id}`, `${snap.rev}:${pal.key}:${innerW}:${bgImg || 0}:${tileState}`, () => {
                const actionHint = isPinned ? " \u00b7 click again for all" : " \u00b7 click to filter";
                const bw = isPinned ? 1 : isFocused ? 0.75 : 0.5;
                const dimAlpha = dimKind === 2 ? 0.62 : dimKind === 1 ? 0.42 : 1;
                const cardFill = dimAlpha < 1 ? palette.withAlpha(t.fill, dimAlpha) : t.fillHex;
                const cardBorder = dimAlpha < 1
                    ? palette.withAlpha(isFocused ? pal.borderStrong : pal.borderBase, dimAlpha)
                    : (isFocused ? "border-strong" : "border-base");
                const iconCol = dimAlpha < 1
                    ? palette.withAlpha(t.isOther ? pal.textMuted : t.icon, dimAlpha)
                    : t.iconColor;
                const chromeCol = dimAlpha < 1 ? palette.withAlpha(pal.textStrong, dimAlpha) : "text-chrome";
                const mutedCol = dimAlpha < 1 ? palette.withAlpha(pal.textMuted, dimAlpha) : "text-muted";
                const faintCol = dimAlpha < 1 ? palette.withAlpha(pal.textFaint, dimAlpha) : "text-faint";

                const innerCard = ui.frame(
                    {
                        w: "full",
                        h: "full",
                        radius: t.tileRad,
                        fill: cardFill,
                        border: cardBorder,
                        borderWidth: bw,
                        hover: "surface-hover",
                        press: "surface-press",
                        hoverTransition: 0.18,
                    },
                    S.compact([
                        bgImg && ui.image({
                            image: bgImg,
                            fit: bgFit,
                            radius: Math.max(1, t.tileRad - bw),
                            pin: { left: bw, top: bw, right: bw, bottom: bw },
                        }),
                        !t.showName && t.rw >= 22 && t.rh >= 22 && (
                            t.rw >= 46 && t.rh >= 58
                                ? ui.col({ pin: { left: 7, top: 7, right: 6, bottom: 7 }, justify: "between" }, [
                                    ui.icon(t.iconName, { size: 13, color: iconCol }),
                                    ui.text(t.pctText, {
                                        size: 12,
                                        weight: "medium",
                                        lineHeight: 14,
                                        tracking: -0.03,
                                        tabular: true,
                                        color: t.isOther ? mutedCol : chromeCol,
                                        noWrap: true,
                                    }),
                                ])
                                : ui.box({ pin: { left: 0, top: 0, right: 0, bottom: 0 }, center: true }, [
                                    ui.icon(t.iconName, { size: 14, color: iconCol }),
                                ])
                        ),
                        t.showName && ui.col(
                            {
                                pin: { left: t.tall ? 9 : 6, top: t.tall ? 7 : 5, right: t.tall ? 8 : 5, bottom: t.tall ? 7 : 4 },
                                justify: t.tall ? "between" : "start",
                                gap: 1,
                            },
                            S.compact([
                                ui.row({ gap: 5, align: "center", w: "full" }, [
                                    ui.icon(t.iconName, { size: 12, color: iconCol }),
                                    ui.text(t.label, {
                                        size: 11,
                                        weight: "medium",
                                        lineHeight: 14,
                                        tracking: -0.02,
                                        color: chromeCol,
                                        truncate: true,
                                        shrink: true,
                                        minW: 0,
                                    }),
                                ]),
                                t.showVal && ui.row({ gap: 5, align: "end" }, S.compact([
                                    ui.text(t.pctText, {
                                        size: t.tall ? 14 : 11,
                                        weight: t.tall ? "medium" : "regular",
                                        lineHeight: t.tall ? 16 : 13,
                                        tracking: -0.03,
                                        tabular: true,
                                        color: t.tall ? chromeCol : mutedCol,
                                        noWrap: true,
                                    }),
                                    t.tall && ui.text(t.tokText, {
                                        size: 10,
                                        lineHeight: 14,
                                        tabular: true,
                                        color: faintCol,
                                        noWrap: true,
                                    }),
                                ])),
                            ])
                        ),
                    ])
                );

                return ui.box(
                    {
                        key: `um-${t.id}`,
                        role: "button",
                        label: t.label,
                        pin: { left: t.hx, top: t.hy },
                        w: t.hw,
                        h: t.hh,
                        pad: t.pad,
                        help: `${t.helpBase}${actionHint}`,
                        onHover: view.Handler((ev) => S.setHover(env, t.cat, ev)),
                        onPress: view.Handler(() => S.toggleSelect(env, t.cat)),
                    },
                    [innerCard]
                );
            });
        }

        const mapHdr = view.Memo("ctx-map-hdr", pal.key, () =>
            ui.row({ w: "full", h: 20, align: "center" }, [
                ui.text("Used context", { ...S.SUB, color: "text-muted", noWrap: true }),
            ])
        );

        return ui.col({ key: "sec-map", w: "full", gap: 4 }, [
            mapHdr,
            ui.box(
                { w: "full", pad: trayPad, radius: 7, fill: "surface-1", border: "border-weak", borderWidth: 0.5, clip: true },
                [ui.frame({ key: "um-frame", w: mapW, h: mapH }, tiles)]
            ),
        ]);
    }

    return { buildMap };
}

module.exports = { create };
