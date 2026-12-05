// Raw context `x-large` modal: wire-order tape, filterable virtualized rail,
// pinned `All | Input | Output [| Error]` bar, on-demand image previews, and
// non-image media metadata cards.

const ui = require("@opencode/ui");
const palette = require("./palette");
const analyze = require("./analyze");

let CAT_ICON = Object.freeze({});
let SUB = Object.freeze({ size: 12, weight: "regular", lineHeight: 16, tracking: -0.02 });
let compact = (arr) => {
    const out = [];
    for (let i = 0; i < arr.length; i++) if (arr[i]) out.push(arr[i]);
    return out;
};
let rText = (text, w, props) => ui.row({ w, justify: "end", align: "center", shrink: false }, [ui.text(text, props)]);
let bump = (env) => {
    env.state.rev += 1;
    env.refresh();
};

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

function create(shared) {
    if (shared) {
        if (shared.CAT_ICON) CAT_ICON = shared.CAT_ICON;
        if (shared.SUB) SUB = shared.SUB;
        if (shared.compact) compact = shared.compact;
        if (shared.rText) rText = shared.rText;
        if (shared.bump) bump = shared.bump;
    }
    return { openRawModal, closeRawModal, rawDialog };
}

module.exports = {
    create,
    openRawModal,
    closeRawModal,
    rawDialog,
    findMatchingRawPart,
    buildRailEntries,
    rowIndexForPart,
    parseToolPayload,
};
