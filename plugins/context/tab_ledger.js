// Granular Ledger (`Session` + `Setup & rules` with inline drilldown) for the Context tab:
// pre-blended dim colors on leaf icon/text/bar props and unclipped 3px bars so ledger rows
// never promote offscreen layers or nested `clip_rounded`.

const ui = require("@opencode/ui");
const palette = require("./palette");
const analyze = require("./analyze");

const DIVIDER = Object.freeze({ w: "full", h: 0.5, fill: "border-weak" });
const DIVIDER_STRONG = Object.freeze({ w: "full", h: 0.5, fill: "border-base" });

// Stealthy bare whisper hint beside row labels (no pill box, no loud badge color).
function subtleHint(text, pal, dimAlpha) {
    return ui.text(text, {
        size: 11,
        weight: "regular",
        lineHeight: 16,
        tracking: -0.02,
        tabular: true,
        color: palette.withAlpha(pal.textFaint, 0.72 * dimAlpha),
        noWrap: true,
    });
}

function create(S) {
    function buildLedgerCard(env, view, pal, snap, derived, buckets, innerW, includeFooterRows, sel, hov, hatchImg) {
        const { denom, suppressed, smallSet } = derived;
        const wide = innerW >= 420;
        const barW = Math.max(44, Math.min(116, Math.round(innerW * (wide ? 0.22 : 0.16))));
        const focus = hov || sel;
        const rows = [];

        const hasOtherRow = includeFooterRows && derived.hasOtherRow;
        const hasMediaRow = includeFooterRows && derived.hasMediaRow;

        for (let bi = 0; bi < buckets.length; bi++) {
            const b = buckets[bi];
            const isFirstRow = bi === 0;
            const hasTopLine = rows.length > 0;
            const isSel = sel === b.id;
            const isSelGroup = sel === S.SMALL_KEY && smallSet.has(b.id);
            const isFocus = S.focusMatches(focus, b.id, smallSet);
            const isDim = focus != null && !isFocus;
            const dimKind = !isDim ? 0 : (hov ? 2 : 1);
            const canOpen = !!(b.items && b.items.length > 0);
            const isLastRow = bi === buckets.length - 1 && !hasOtherRow && !hasMediaRow && !(isSel && canOpen);
            const rowState = (isSel ? 16 : 0) | (isSelGroup ? 8 : 0) | (isFocus ? 4 : 0) | dimKind;
            const shapeBits = (isFirstRow ? 4 : 0) | (hasTopLine ? 2 : 0) | (isLastRow ? 1 : 0);

            // Per-row memo: sweeping hover between row A and row B rebuilds only those two rows.
            rows.push(
                view.Memo(`ctx-ul-${b.id}`, `${snap.rev}:${pal.key}:${barW}:${wide ? 1 : 0}:${shapeBits}:${rowState}`, () => {
                    const st = palette.cat(pal, b.id);
                    const ratio = suppressed ? 0 : Math.max(0, Math.min(1, b.displayTok / Math.max(1, denom)));
                    const fw = Math.round(ratio * barW);
                    const rowCorners = isFirstRow && isLastRow ? [5.5, 5.5, 5.5, 5.5] : isFirstRow ? [5.5, 5.5, 0, 0] : isLastRow ? [0, 0, 5.5, 5.5] : undefined;
                    const dimAlpha = dimKind === 2 ? 0.70 : dimKind === 1 ? 0.54 : 1;

                    let hint = null;
                    if (wide) {
                        if (b.id === "codemode" && (b.inTok || 0) + (b.outTok || 0) > 0) {
                            const inP = Math.round(((b.inTok || 0) / ((b.inTok || 0) + (b.outTok || 0))) * 100);
                            hint = subtleHint(`${inP}% in`, pal, dimAlpha);
                        } else if (b.id === "media" && snap.media.count > 0) {
                            hint = subtleHint(`${snap.media.count}${snap.media.bytes > 0 ? ` \u00b7 ${analyze.fmtBytes(snap.media.bytes)}` : ""}`, pal, dimAlpha);
                        }
                    }

                    const iconCol = dimAlpha < 1
                        ? palette.withAlpha(isFocus ? pal.textStrong : st.icon, dimAlpha)
                        : (isFocus ? "text-chrome" : st.iconHex);
                    const chromeCol = dimAlpha < 1 ? palette.withAlpha(pal.textStrong, dimAlpha) : "text-chrome";
                    const faintCol = dimAlpha < 1 ? palette.withAlpha(pal.textFaint, dimAlpha) : "text-faint";
                    const trackFill = dimAlpha < 1 ? palette.withAlpha(pal.layer3, dimAlpha) : "surface-3";
                    const barFill = dimAlpha < 1
                        ? palette.withAlpha(isFocus ? pal.surfaceInverse : st.dot, dimAlpha)
                        : (isFocus ? "surface-inverse" : st.dotHex);

                    const label = analyze.bucketLabel(b, st.label, snap.media);
                    return ui.frame(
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
                            label,
                            onHover: view.Handler((ev) => S.setHover(env, b.id, ev)),
                            onPress: canOpen ? view.Handler(() => S.toggleSelect(env, b.id)) : undefined,
                        },
                        S.compact([
                            hasTopLine && ui.box({ pin: { left: 0, right: 0, top: 0 }, h: 0.5, fill: "border-weak" }),
                            ui.row(
                                {
                                    pin: { left: 0, right: 0, top: 0, bottom: 0 },
                                    px: 12,
                                    gap: 8,
                                    align: "center",
                                },
                                S.compact([
                                    ui.icon(S.CAT_ICON[b.id] || "file-document", { size: 13, color: iconCol }),
                                    ui.text(label, {
                                        ...(isSel || isSelGroup ? S.LINE_MED : S.LINE),
                                        color: chromeCol,
                                        truncate: true,
                                        shrink: true,
                                        minW: 0,
                                        grow: 1,
                                    }),
                                    hint,
                                    !suppressed && ui.box(
                                        { w: barW, h: 3, radius: 1.5, fill: trackFill, shrink: false },
                                        fw > 0 ? [ui.box({ w: Math.min(barW, Math.max(2, fw)), h: 3, radius: 1.5, fill: barFill })] : []
                                    ),
                                    S.rText(analyze.fmtTok(snap.measured > 0 && !suppressed ? b.displayTok : b.estTok), 42, { ...S.LINE_MED, tabular: true, color: chromeCol, noWrap: true }),
                                    S.rText(suppressed ? "\u2014" : analyze.fmtPct(b.shareUsed), 36, { ...S.MICRO, tabular: true, color: faintCol, noWrap: true }),
                                ])
                            ),
                        ])
                    );
                })
            );

            if (isSel && canOpen) {
                const expLast = bi === buckets.length - 1 && !hasOtherRow && !hasMediaRow;
                const showAll = env.state.showAllCats[b.id] === true;
                // Expanded drilldown rows are completely hover-independent (native hoverGroup/revealOnHover).
                rows.push(
                    view.Memo(`ctx-ulx-${b.id}`, `${snap.rev}:${pal.key}:${showAll ? 1 : 0}:${expLast ? 1 : 0}`, () => {
                        const list = b.items;
                        const visible = showAll ? list : list.slice(0, 8);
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
                                    onPress: clickable ? view.Handler(() => S.getRawModal().openRawModal(env, snap.sid, it)) : undefined,
                                },
                                S.compact([
                                    ui.text(it.label, {
                                        ...S.SUB,
                                        color: "text-chrome",
                                        truncate: true,
                                        shrink: true,
                                        minW: 0,
                                        grow: 1,
                                    }),
                                    clickable && ui.icon("chevron-right", { size: 12, color: "icon-weak", revealOnHover: true }),
                                    S.rText(analyze.fmtTok(it.tokens), 42, {
                                        ...S.MICRO,
                                        tabular: true,
                                        color: "text-muted",
                                        noWrap: true,
                                    }),
                                ])
                            );
                        });
                        const subFooter = (key, text, color, onPress, label) => ui.row(
                            { key, role: "button", label, w: "full", h: 24, pl: 33, pr: 12, align: "center", hover: "surface-hover", press: "surface-press", hoverTransition: 0.14, onPress: view.Handler(onPress) },
                            [ui.text(text, { ...S.MICRO, tabular: true, color })]
                        );
                        if (extraCount > 0) {
                            subNodes.push(subFooter(`ulxm-${b.id}`, `Show ${extraCount} more`, "text-faint", () => {
                                env.state.showAllCats[b.id] = true;
                                env.state.showAllRev += 1;
                                S.bump(env);
                            }));
                        }
                        if (b.count > b.items.length && b.items.length > 0) {
                            subNodes.push(subFooter(`ulxr-${b.id}`, `Largest ${b.items.length} of ${b.count} \u00b7 View all in Raw`, "text-weak", () => S.getRawModal().openRawModal(env, snap.sid), `View all ${b.count} in Raw`));
                        }
                        return ui.col(
                            { key: `ulx-${b.id}`, w: "full", py: 3, fill: "surface-1", corners: expLast ? [0, 0, 5.5, 5.5] : undefined },
                            subNodes
                        );
                    })
                );
            }
        }

        if (hasOtherRow) {
            const isSel = sel === "unattributed";
            const isHov = hov === "unattributed";
            const isDim = !!(focus && focus !== "unattributed");
            const otherState = (isSel ? 4 : 0) | (isHov ? 2 : 0) | (isDim ? 1 : 0);
            if (rows.length > 0) rows.push(ui.box(DIVIDER_STRONG));
            rows.push(
                view.Memo("ctx-ul-other", `${snap.rev}:${pal.key}:${barW}:${hatchImg || 0}:${otherState}`, () => {
                    const uRatio = snap.unattributedTok / denom;
                    const uW = Math.round(uRatio * barW);
                    const dimAlpha = isDim ? 0.52 : 1;
                    const iconCol = dimAlpha < 1
                        ? palette.withAlpha(isSel ? pal.textStrong : pal.textMuted, dimAlpha)
                        : (isSel ? "text-chrome" : "text-muted");
                    const mutedCol = dimAlpha < 1 ? palette.withAlpha(pal.textMuted, dimAlpha) : "text-muted";
                    const faintCol = dimAlpha < 1 ? palette.withAlpha(pal.textFaint, dimAlpha) : "text-faint";
                    const trackFill = dimAlpha < 1 ? palette.withAlpha(pal.layer3, dimAlpha) : "surface-3";
                    return ui.row(
                        {
                            key: "ul-other",
                            role: "button",
                            w: "full",
                            h: 30,
                            px: 12,
                            gap: 8,
                            align: "center",
                            fill: isSel ? "surface-1" : isHov ? "surface-hover" : undefined,
                            hover: "surface-hover",
                            press: "surface-press",
                            hoverTransition: 0.18,
                            label: "Unattributed",
                            onHover: view.Handler((ev) => S.setHover(env, "unattributed", ev)),
                            onPress: view.Handler(() => S.toggleSelect(env, "unattributed")),
                        },
                        S.compact([
                            ui.icon(S.CAT_ICON.unattributed, { size: 13, color: iconCol }),
                            ui.text("Unattributed", { ...S.LINE, color: mutedCol, shrink: true, minW: 0, grow: 1 }),
                            ui.box(
                                { w: barW, h: 3, radius: 1.5, fill: trackFill, shrink: false },
                                uW > 0 && hatchImg ? [ui.image({ image: hatchImg, w: Math.min(barW, Math.max(2, uW)), h: 3, radius: 1.5, fit: "cover" })] : []
                            ),
                            S.rText(analyze.fmtTok(snap.unattributedTok), 42, { ...S.LINE, tabular: true, color: mutedCol, noWrap: true }),
                            S.rText(analyze.fmtPct(uRatio), 36, { ...S.MICRO, tabular: true, color: faintCol, noWrap: true }),
                        ])
                    );
                })
            );
            if (isSel) {
                rows.push(
                    view.Memo("ctx-ul-other-x", `${pal.key}:${hasMediaRow ? 1 : 0}`, () => {
                        const note = "Includes tokenizer variance, unpersisted request-time additions (tool schemas or ephemeral plugin context hooks), and any unmeasured media.";
                        return ui.col({ key: "ul-other-x", w: "full", minW: 0, pl: 33, pr: 12, py: 7, fill: "surface-1", corners: !hasMediaRow ? [0, 0, 5.5, 5.5] : undefined }, [
                            ui.text(note, { ...S.MICRO, color: "text-faint", wrap: true, w: "full", minW: 0, shrink: true }),
                        ]);
                    })
                );
            }
        }

        if (hasMediaRow) {
            rows.push(ui.box(DIVIDER));
            rows.push(
                view.Memo("ctx-ul-img", `${snap.rev}:${pal.key}:${wide ? 1 : 0}`, () => {
                    const dimTip = snap.media.sampleDims.length > 0 ? ` (${snap.media.sampleDims[0]})` : "";
                    return ui.row(
                        { key: "ul-img", w: "full", h: 25, px: 12, gap: 8, align: "center", help: `Image tile tokens are opaque to the client${dimTip}.` },
                        [
                            ui.icon(S.CAT_ICON.media, { size: 13, color: pal.cats.media.iconHex }),
                            ui.text(`${snap.media.count} images`, { ...S.SUB, color: "text-muted", shrink: true, minW: 0, grow: 1 }),
                            ui.text(`${analyze.fmtBytes(snap.media.bytes)}${wide ? dimTip : ""}`, { ...S.MICRO, tabular: true, color: "text-faint", noWrap: true }),
                        ]
                    );
                })
            );
        }

        return ui.col(
            { w: "full", radius: 6, fill: "bg-base", border: "border-base", borderWidth: 0.5, clip: true, pad: 0.5 },
            rows
        );
    }

    function buildLedgerSection(env, view, pal, snap, derived, key, title, list, sum, innerW, includeFooter, sel, hov, hatchImg) {
        const secHdr = view.Memo(`ctx-lhdr-${key}`, `${snap.rev}:${pal.key}`, () =>
            ui.row({ w: "full", h: 20, align: "center", justify: "between" }, [
                ui.text(title, { ...S.SUB, color: "text-muted" }),
                ui.text(analyze.fmtTok(sum), { ...S.MICRO, tabular: true, color: "text-faint" }),
            ])
        );
        return ui.col({ key, w: "full", gap: 4 }, [
            secHdr,
            buildLedgerCard(env, view, pal, snap, derived, list, innerW, includeFooter, sel, hov, hatchImg),
        ]);
    }

    return { buildLedgerCard, buildLedgerSection };
}

module.exports = { create };
