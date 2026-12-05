// Thin Context API client backed by:
//   - GET /api/experimental/session/:id/context/usage (anomalyco/opencode#68429)
//   - GET /api/experimental/session/:id/context/raw?includePrompt=true
//   - GET /api/session/:id/message/:mid (lazy single-part text & on-demand media)
//
// Always queries the server API FIRST on BOTH local and remote servers. When a stock
// server returns non-OK (e.g. 404), delegates to optional `./fallback.js` if present.

// TEMPORARY stock-server fallback: delete `fallback.js` once anomalyco/opencode#68429 ships everywhere.
let fallback = null;
try { fallback = require("./fallback"); } catch (_e) { fallback = null; }

const MISSING_SERVER_ERR = "Context breakdown requires a server with /api/experimental/session/:id/context/usage.";

function allocateCells(weights, total) {
    const out = Object.create(null);
    if (total <= 0) return out;
    let sum = 0;
    for (let i = 0; i < weights.length; i++) if (weights[i].value > 0) sum += weights[i].value;
    if (sum <= 0) return out;
    let used = 0;
    const rems = [];
    for (let i = 0; i < weights.length; i++) {
        const w = weights[i];
        if (w.value > 0) {
            const exact = (w.value / sum) * total;
            const fl = Math.floor(exact);
            out[w.id] = fl;
            used += fl;
            rems.push({ id: w.id, rem: exact - fl });
        }
    }
    rems.sort((a, b) => b.rem - a.rem);
    for (let i = 0; i < Math.min(total - used, rems.length); i++) out[rems[i].id] = (out[rems[i].id] || 0) + 1;
    return out;
}

function medianPositive(vals) {
    if (vals.length < 5) return null;
    const copy = vals.slice().sort((a, b) => a - b);
    return copy[Math.floor(copy.length / 2)];
}

function num(v, fb) {
    return typeof v === "number" && Number.isFinite(v) ? v : fb;
}

function truncOutJs(v) {
    const s = String(v || "");
    if (s.length <= 1250) return s;
    let end = 0, k = 0;
    for (const c of s) { if (k === 1250) break; end += c.length; k++; }
    return end === s.length ? s : s.slice(0, end) + "\n[truncated]";
}

function serToolOutJs(arr) {
    return (Array.isArray(arr) ? arr : [])
        .map((it) => (it && it.type === "text" ? it.text || "" : `[Attached ${(it && it.mime) || "media"}${it && it.name ? `: ${it.name}` : ""}]`))
        .join("\n");
}

function recentMsgTextJs(m) {
    if (!m || typeof m !== "object") return "";
    if (m.type === "user") {
        const sk = (Array.isArray(m.skills) ? m.skills : []).filter((s) => s && s.text !== undefined).map((s) => `[Skill activated: ${s.name}]\n${s.text}`);
        const fl = (Array.isArray(m.files) ? m.files : []).map((f) => `[Attached ${f.mime}: ${f.name || "inline attachment"}]`);
        return [...sk, `[User]: ${m.text || ""}`, ...fl].join("\n");
    }
    if (m.type === "location-switched") return `[User]: The working directory has been changed to ${(m.location && m.location.directory) || ""}.`;
    if (m.type === "assistant") {
        const out = [];
        for (const p of (Array.isArray(m.content) ? m.content : [])) {
            if (!p) continue;
            if (p.type === "text") out.push(`[Assistant]: ${p.text || ""}`);
            else if (p.type === "tool") {
                const st = p.state || {};
                const inp = typeof st.input === "string" ? st.input : JSON.stringify(st.input || {});
                out.push(`[Assistant tool call]: ${p.name}(${inp})`);
                if (st.status === "completed") out.push(`[Tool result]: ${truncOutJs(serToolOutJs(st.content))}`);
                else if (st.status === "error") out.push(`[Tool error]: ${(st.error && st.error.message) || ""}`);
            }
        }
        return out.join("\n");
    }
    if (m.type === "synthetic") return `[Synthetic context]: ${m.text || ""}`;
    if (m.type === "skill") return `[Skill activated: ${m.name || "skill"}]\n${m.text || ""}`;
    if (m.type === "shell" && !(m.metadata && m.metadata.background === true)) return `[Shell]: ${m.command || ""}\n${truncOutJs((m.output && m.output.output) || "")}`;
    return "";
}

function fmtTok(n) {
    const abs = Math.abs(n || 0);
    const sign = n < 0 ? "-" : "";
    if (abs >= 1000000) {
        const v = abs / 1000000;
        if (v >= 10 || Math.abs(v - Math.round(v)) < 0.004) return `${sign}${Math.round(v)}M`;
        if (v < 2 && Math.abs(v * 10 - Math.round(v * 10)) >= 0.08) return `${sign}${v.toFixed(2)}M`;
        return `${sign}${v.toFixed(1)}M`;
    }
    if (abs >= 10000) return `${sign}${Math.round(abs / 1000)}k`;
    if (abs >= 1000) return `${sign}${(abs / 1000).toFixed(1)}k`;
    return `${sign}${Math.round(abs)}`;
}

function fmtExact(n) {
    return Math.round(n || 0).toString().replace(/\B(?=(\d{3})+(?!\d))/g, ",");
}

function fmtBytes(b) {
    if (b >= 1024 * 1024) return `${(b / (1024 * 1024)).toFixed(1)} MB`;
    if (b >= 1024) return `${Math.round(b / 1024)} KB`;
    return `${Math.round(b || 0)} B`;
}

function fmtPct(ratio) {
    const p = (ratio || 0) * 100;
    if (p <= 0) return "0%";
    if (p < 0.1) return "<0.1%";
    if (p < 1) return `${p.toFixed(1)}%`;
    return `${Math.round(p)}%`;
}

function bucketLabel(b, fallback, mediaInfo) {
    if (!b) return fallback || "";
    if (b.id === "agents_global") return b.count > 1 ? `AGENTS.md (${b.count} global)` : "AGENTS.md (global)";
    if (b.id === "agents_local") return b.count > 1 ? `AGENTS.md (${b.count} dirs)` : "AGENTS.md (project)";
    if (b.id === "media") {
        const mimes = mediaInfo && Array.isArray(mediaInfo.mimes) ? mediaInfo.mimes : [];
        const hasNonImgMime = mimes.some((m) => /^(application\/pdf|pdf|audio|video)/i.test(String(m || "")));
        const hasNonImgItem = Array.isArray(b.items) && b.items.some((it) => /\.(pdf|mp3|wav|m4a|ogg|flac|mp4|webm|mov)$/i.test(String((it && it.label) || "")));
        return hasNonImgMime || hasNonImgItem ? "Media" : "Images";
    }
    return fallback || b.id;
}

function normalizeServerRef(r, cat, label) {
    if (!r || typeof r !== "object") {
        if (cat === "agents_global" || cat === "agents_local" || cat === "mcp" || cat === "cm_catalog" || cat === "skills" || cat === "baseline") {
            return { k: "srv_sys", cat, label: String(label || "") };
        }
        return null;
    }
    if (r.k) return r; // already normalized local ref
    const mid = r.messageID || r.mid || "";
    switch (r.kind) {
        case "reasoning": return mid ? { k: "rsn", mid, idx: typeof r.index === "number" ? r.index : undefined } : null;
        case "assistant_text": return mid ? { k: "txt", mid, idx: typeof r.index === "number" ? r.index : undefined } : null;
        case "tool": return mid ? { k: "tool", mid, cid: r.partID || "", name: r.toolName || "" } : null;
        case "message": return mid ? (cat === "media" ? { k: "img", mid, idx: typeof r.index === "number" ? r.index : undefined, name: r.name || "" } : { k: "msg", mid }) : null;
        case "user_skill": return mid ? { k: "uskill", mid, name: r.name || "" } : null;
        case "compaction_summary": return mid ? { k: "comp_sum", mid } : null;
        case "compaction_kept": return mid ? { k: "comp_kept", mid } : null;
        case "compaction_recent": return mid ? { k: "comp_recent", mid } : null;
        case "compaction_native": return mid ? { k: "comp_native", mid } : null;
        case "system_base": return { k: "sys_base" };
        case "tools": return { k: "raw_tools_note", cm: true };
        case "instruction":
        case "instruction_agent":
        case "instruction_mcp":
        case "instruction_skill":
        case "instruction_codemode":
        case "instruction_reference":
            return { k: "srv_sys", cat, label: String(label || r.name || ""), source: r.source || "", idx: typeof r.index === "number" ? r.index : undefined, name: r.name || "" };
        default:
            return mid ? { k: "msg", mid } : null;
    }
}
function serverUsageToRaw(srv) {
    if (!srv || !Array.isArray(srv.buckets)) return null;
    const CATS = ["compaction", "codemode", "files", "shell", "agents", "media", "skills", "agents_global", "agents_local", "mcp", "cm_catalog", "baseline", "reasoning", "chat", "notices"];
    const bucketEst = Object.create(null), bucketCnt = Object.create(null), bucketItems = Object.create(null);
    for (const k of CATS) { bucketEst[k] = 0; bucketCnt[k] = 0; bucketItems[k] = []; }
    let skillIndexCount = 0, skillLoadedCount = 0, mcpUpdateCount = 0, cmUpdateCount = 0;
    let codeInTok = 0, codeOutTok = 0, execPureCount = 0, execMixedCount = 0, baseRendered = false;

    for (const b of srv.buckets) {
        if (!b || bucketEst[b.id] === undefined) continue;
        bucketEst[b.id] = num(b.tokens, 0);
        bucketCnt[b.id] = num(b.count, 0);
        bucketItems[b.id] = (Array.isArray(b.items) ? b.items : []).map((it) => ({
            id: it.id,
            cat: b.id,
            label: b.id === "baseline" ? String(it.label || "").replace(/^ref:\s*/i, "") : it.label,
            tokens: num(it.tokens, 0),
            inTok: num(it.inTok, 0),
            outTok: num(it.outTok, 0),
            stepIdx: it.step,
            ref: normalizeServerRef(it.ref, b.id, it.label),
        }));
        const meta = b.meta || {};
        if (b.id === "skills") { skillIndexCount = num(meta.indexCount, 0); skillLoadedCount = num(meta.loadedCount, 0); }
        if (b.id === "mcp") mcpUpdateCount = num(meta.updateCount, 0);
        if (b.id === "cm_catalog") cmUpdateCount = num(meta.updateCount, 0);
        if (b.id === "codemode") {
            codeInTok = num(meta.inTok, 0); codeOutTok = num(meta.outTok, 0);
            execPureCount = num(meta.pureCount, num(meta.pureExecCount, 0)); execMixedCount = num(meta.mixedCount, num(meta.mixedExecCount, 0));
        }
        if (b.id === "baseline" && meta.rendered) baseRendered = true;
    }

    // Add request-time `system[0]` (base harness/agent prompt) & `tools.definitions[]` schemas from PR #68429 `prompt`
    const pr = srv.prompt;
    if (pr && pr.available) {
        const s0 = Array.isArray(pr.system) ? pr.system[0] : null;
        const hasSysBase = bucketItems.baseline.some((x) => x.id === "srv-sys-base" || (x.ref && (x.ref.k === "sys_base" || x.ref.source === "core/system")));
        if (s0 && num(s0.tokens, 0) > 0 && !hasSysBase) {
            bucketEst.baseline += num(s0.tokens, 0);
            bucketCnt.baseline += 1;
            bucketItems.baseline.unshift({
                id: "srv-sys-base",
                cat: "baseline",
                label: s0.label || "Base & model system prompt",
                tokens: num(s0.tokens, 0),
                ref: { k: "sys_base" },
            });
            baseRendered = true;
        }
        const hasTools = bucketItems.cm_catalog.some((x) => x.id === "srv-tool-schemas" || (x.ref && x.ref.k === "raw_tools_note"));
        if (num(pr.toolTokens, 0) > 0 && !hasTools) {
            bucketEst.cm_catalog += num(pr.toolTokens, 0);
            bucketCnt.cm_catalog += num(pr.toolCount, 1);
            bucketItems.cm_catalog.push({
                id: "srv-tool-schemas",
                cat: "cm_catalog",
                label: `Native tool schemas (${num(pr.toolCount, 0) || "core"})`,
                tokens: num(pr.toolTokens, 0),
                ref: { k: "raw_tools_note", cm: true },
            });
        }
    }

    const w = srv.window || {};
    const c = srv.cache || {};
    const md = srv.media || {};
    const steps = (Array.isArray(srv.steps) ? srv.steps : []).map((s) => ({
        index: num(s.index, 0),
        prompt: num(s.prompt, 0),
        delta: num(s.delta, 0),
        cacheRead: num(s.cacheRead, 0),
        cachePct: num(s.cachePct, 0),
        modelSwitched: !!s.modelSwitched,
        afterCompaction: !!s.afterCompaction,
        primaryCat: s.primaryCat || "codemode",
        label: s.label || "",
        items: [],
    }));
    const lastStep = steps.length ? steps[steps.length - 1] : null;
    const measured = num(w.measured, lastStep ? lastStep.prompt : 0);
    return {
        ok: true,
        compacted: !!srv.compacted,
        compactionCount: num(srv.compactionCount, 0),
        baseRendered,
        baseEstTok: 0,
        baseItems: [],
        skillIndexCount,
        skillLoadedCount,
        mcpUpdateCount,
        cmUpdateCount,
        lastUsage: measured > 0 ? {
            input: c.last ? num(c.last.input, 0) : Math.max(0, measured - (lastStep ? lastStep.cacheRead : 0)),
            cacheRead: c.last ? num(c.last.read, 0) : (lastStep ? lastStep.cacheRead : 0),
            cacheWrite: c.last ? num(c.last.write, 0) : 0,
            output: num(w.lastOutput, 0),
            reasoning: num(w.lastReasoning, 0),
            prompt: measured,
        } : null,
        cacheTotals: {
            input: c.session ? num(c.session.input, 0) : num(c.input, 0),
            read: c.session ? num(c.session.read, 0) : num(c.read, 0),
            write: c.session ? num(c.session.write, 0) : num(c.write, 0),
            misses: num(c.misses, 0),
            steps: num(c.steps, steps.length),
        },
        bucketEst,
        bucketCnt,
        bucketItems,
        codeInTok,
        codeOutTok,
        execPureCount,
        execMixedCount,
        reasoningDroppedOnTurn: !!srv.reasoningDroppedOnTurn,
        reasoningNativeBytes: num(srv.reasoningNativeBytes, 0),
        media: {
            count: num(md.count, 0),
            bytes: num(md.bytes, 0),
            dimsKnown: Array.isArray(md.dims) ? md.dims.length : 0,
            sampleDims: Array.isArray(md.dims) ? md.dims.slice(0, 4).map((d) => `${d.width}x${d.height}`) : [],
            mimes: Array.isArray(md.dims) ? [...new Set(md.dims.map((d) => String(d.mime || "").replace(/^image\//, "")).filter(Boolean))].slice(0, 4) : [],
            measuredTok: num(md.measuredTokens, 0),
            measuredCount: num(md.measuredCount, 0),
        },
        totalCalls: 0,
        steps,
        calls: [],
    };
}

function buildSnapshot(sid, source, note, raw, session, models) {
    const lastU = raw && typeof raw.lastUsage === "object" ? raw.lastUsage : null;
    const nonCached = lastU ? num(lastU.input, 0) : session && session.usage ? session.usage.input : 0;
    const cacheRead = lastU ? num(lastU.cacheRead, 0) : session && session.usage ? session.usage.cacheRead : 0;
    const cacheWrite = lastU ? num(lastU.cacheWrite, 0) : session && session.usage ? session.usage.cacheWrite : 0;
    const lastOutput = lastU ? num(lastU.output, 0) : session && session.usage ? session.usage.output : 0;
    const lastReasoning = lastU ? num(lastU.reasoning, 0) : session && session.usage ? session.usage.reasoning : 0;
    const measured = nonCached + cacheRead + cacheWrite;

    const provider = session ? session.usageProviderId || session.providerId : null;
    const modelId = session ? session.usageModelId || session.modelId : null;
    const catalog = provider && modelId ? models.Get(provider, modelId) : null;
    const limit = catalog && catalog.contextLimit > 0 ? catalog.contextLimit : null;

    const reserveTok = limit ? Math.max(16000, Math.round(limit * 0.15)) : null;
    const compactionTrigger = limit && reserveTok ? Math.max(1, limit - reserveTok) : null;
    const usagePct = limit && measured > 0 ? Math.round((measured / limit) * 100) : null;
    const toCompact = compactionTrigger != null ? compactionTrigger - measured : null;
    const overflow = limit != null && measured > limit;

    const bEst = (raw && raw.bucketEst) || {};
    const bCnt = (raw && raw.bucketCnt) || {};
    const bItems = (raw && raw.bucketItems) || {};
    const catOrder = ["compaction", "codemode", "files", "shell", "agents", "media", "skills", "agents_global", "agents_local", "mcp", "cm_catalog", "baseline", "reasoning", "chat", "notices"];

    let estTotal = 0;
    for (const cid of catOrder) estTotal += Math.max(0, num(bEst[cid], 0));

    let reconcile;
    let scale = 1.0;
    let unattributedTok = 0;
    if (measured <= 0) {
        reconcile = { kind: "no_request" };
    } else if (estTotal <= measured) {
        unattributedTok = measured - estTotal;
        reconcile = { kind: "under", residualTok: unattributedTok, residualPct: Math.round((unattributedTok / measured) * 100) };
    } else {
        const over = (estTotal - measured) / measured;
        const overPct = Math.max(1, Math.round(over * 100));
        if (over <= 0.05) { scale = measured / estTotal; reconcile = { kind: "tolerance", overPct, scale }; }
        else if (over <= 0.15) { scale = measured / estTotal; reconcile = { kind: "drift", overPct, scale }; }
        else { scale = 0; reconcile = { kind: "mismatch", overPct }; }
    }

    const codeInTok = num(raw && raw.codeInTok, 0);
    const codeOutTok = num(raw && raw.codeOutTok, 0);
    const winDenom = limit && limit > 0 ? limit : Math.max(1, measured, estTotal);
    const usedDenom = measured > 0 ? measured : Math.max(1, estTotal);

    const buckets = [];
    for (const cid of catOrder) {
        const est = Math.max(0, num(bEst[cid], 0));
        const cnt = Math.max(0, num(bCnt[cid], 0));
        const disp = reconcile.kind === "mismatch" ? 0 : measured > 0 ? Math.round(est * scale) : est;
        const shareUsed = usedDenom > 0 ? (measured > 0 && reconcile.kind !== "mismatch" ? disp : est) / usedDenom : 0;
        const shareWindow = winDenom > 0 ? disp / winDenom : 0;
        if (est > 0) {
            buckets.push({
                id: cid, estTok: est, displayTok: disp, shareUsed, shareWindow, count: cnt,
                inTok: cid === "codemode" ? codeInTok : null,
                outTok: cid === "codemode" ? codeOutTok : null,
                items: Array.isArray(bItems[cid]) ? bItems[cid] : [],
            });
        }
    }
    buckets.sort((a, b) => b.estTok - a.estTok);

    const steps = Array.isArray(raw && raw.steps) ? raw.steps : [];
    const posDeltas = [];
    for (let i = 1; i < steps.length; i++) if (steps[i].delta > 0) posDeltas.push(steps[i].delta);
    const calls = Array.isArray(raw && raw.calls) ? raw.calls : [];
    let maxCallTok = 0;
    for (let i = 0; i < calls.length; i++) if (calls[i].tokens > maxCallTok) maxCallTok = calls[i].tokens;

    const rm = (raw && raw.media) || {};
    const media = {
        count: num(rm.count, 0),
        bytes: num(rm.bytes, 0),
        dimsKnown: num(rm.dimsKnown, 0),
        sampleDims: Array.isArray(rm.sampleDims) ? rm.sampleDims : [],
        mimes: Array.isArray(rm.mimes) ? rm.mimes : [],
        measuredTok: num(rm.measuredTok, 0),
        measuredCount: num(rm.measuredCount, 0),
    };

    const medDelta = medianPositive(posDeltas);
    const estStepsToCompact = medDelta && medDelta > 0 && toCompact != null && toCompact > 0 ? Math.max(1, Math.round(toCompact / medDelta)) : null;

    const cachePct = measured > 0 ? Math.round((cacheRead / measured) * 100) : 0;
    const ct = (raw && raw.cacheTotals) || null;
    const sessCacheIn = ct ? num(ct.input, nonCached) : nonCached;
    const sessCacheRead = ct ? num(ct.read, cacheRead) : cacheRead;
    const sessCacheWrite = ct ? num(ct.write, cacheWrite) : cacheWrite;
    const sessCacheSum = sessCacheIn + sessCacheRead + sessCacheWrite;
    const sessCacheRatio = sessCacheSum > 0 ? (sessCacheRead / sessCacheSum) * 100 : cachePct;
    const sessCachePct = Math.round(sessCacheRatio);
    const sessCachePctText = `${sessCacheRatio.toFixed(2)}%`;

    return {
        sid, source, note, measured, nonCachedInput: nonCached, cacheRead, cacheWrite,
        cachePct, sessCachePct, sessCachePctText, sessCacheRead, sessCacheIn, sessCacheWrite,
        cacheMissCount: ct ? num(ct.misses, 0) : 0,
        cacheStepCount: ct ? num(ct.steps, steps.length) : steps.length,
        lastOutput, lastReasoning, limit, compactionTrigger, reserveTok, usagePct, toCompact, overflow,
        compacted: !!(raw && raw.compacted),
        compactionCount: num(raw && raw.compactionCount, 0),
        reasoningDroppedOnTurn: !!(raw && raw.reasoningDroppedOnTurn),
        reasoningNativeBytes: num(raw && raw.reasoningNativeBytes, 0),
        baseEstTok: num(raw && raw.baseEstTok, 0),
        baseRendered: !!(raw && raw.baseRendered),
        baseItems: Array.isArray(raw && raw.baseItems) ? raw.baseItems : [],
        skillIndexCount: num(raw && raw.skillIndexCount, 0),
        skillLoadedCount: num(raw && raw.skillLoadedCount, 0),
        mcpUpdateCount: num(raw && raw.mcpUpdateCount, 0),
        cmUpdateCount: num(raw && raw.cmUpdateCount, 0),
        estTotal, reconcile, buckets, unattributedTok,
        codeInTok, codeOutTok,
        execPureCount: num(raw && raw.execPureCount, 0),
        execMixedCount: num(raw && raw.execMixedCount, 0),
        media, steps, calls,
        totalCalls: num(raw && raw.totalCalls, calls.length),
        maxCallTok, medianStepDelta: medDelta, estStepsToCompact,
        sig: `${sid}:${source}:${measured}:${estTotal}:${steps.length}:${calls.length}:${media.count}:${media.measuredTok}:${limit || 0}`,
    };
}

async function tryServerContextUsage(env, sid, includeText) {
    try {
        const q = includeText ? "?includeText=true" : "";
        const res = await env.Server.RequestAsync("GET", `/api/experimental/session/${sid}/context/usage${q}`, null, { timeout: 4 });
        if (res && res.ok && res.json) return res.json.data || res.json;
    } catch (_e) {}
    return null;
}

async function tryServerContextRaw(env, sid, includePrompt) {
    try {
        const q = includePrompt ? "?includePrompt=true" : "";
        const res = await env.Server.RequestAsync("GET", `/api/experimental/session/${sid}/context/raw${q}`, null, { timeout: 8 });
        if (res && res.ok && res.json) return res.json.data || res.json;
    } catch (_e) {}
    return null;
}

function startUsageFetch(env, dbStates, sid, key, prevRaw, prevSource, prevNote) {
    dbStates[sid] = { kind: "loading", key, prevRaw, prevSource, prevNote, pages: 0 };
    task.spawn(async () => {
        try {
            // Prefer server-side GET /api/experimental/session/:id/context/usage FIRST on both local and remote!
            const srv = await tryServerContextUsage(env, sid, false);
            const srvRaw = srv ? serverUsageToRaw(srv) : null;
            if (srvRaw) {
                const latest = dbStates[sid];
                if (!latest || latest.key !== key) return;
                dbStates[sid] = { kind: "ready", source: "server", note: "server /context/usage", key, raw: srvRaw };
                env.refresh();
                return;
            }
            if (!fallback) {
                const latest = dbStates[sid];
                if (latest && latest.key === key) {
                    dbStates[sid] = { kind: "error", key, reason: MISSING_SERVER_ERR, prevRaw, prevSource, prevNote };
                    env.refresh();
                }
                return;
            }
            const fb = await fallback.loadUsage(env, sid, (pg) => {
                const cur = dbStates[sid];
                if (cur && cur.key === key) cur.pages = pg;
            });
            const latest = dbStates[sid];
            if (!latest || latest.key !== key) return;
            if (fb && fb.ok) {
                dbStates[sid] = { kind: "ready", source: fb.source, note: fb.note, key, raw: fb.raw };
            } else {
                dbStates[sid] = { kind: "error", key, reason: (fb && fb.error) || "request failed", prevRaw, prevSource, prevNote };
            }
            env.refresh();
        } catch (e) {
            const latest = dbStates[sid];
            if (latest && latest.key === key) {
                dbStates[sid] = { kind: "error", key, reason: String(e), prevRaw, prevSource, prevNote };
                env.refresh();
            }
        }
    });
}

function load(env, dbStates, sid, session) {
    const ver = session ? session.messagesVersion : 0;
    const key = `${sid}:${ver}`;
    const cur = dbStates[sid];

    if (sid && (!cur || cur.key !== key)) {
        const prevRaw = cur ? (cur.kind === "ready" ? cur.raw : cur.prevRaw) : null;
        const prevSource = cur ? (cur.kind === "ready" ? cur.source : cur.prevSource) : null;
        const prevNote = cur ? (cur.kind === "ready" ? cur.note : cur.prevNote) : null;
        startUsageFetch(env, dbStates, sid, key, prevRaw, prevSource, prevNote);
    }

    const st = dbStates[sid];
    if (st && st.kind === "ready") return buildSnapshot(sid, st.source || "server", st.note, st.raw, session, env.Models);
    if (st && st.prevRaw) return buildSnapshot(sid, st.prevSource || "api", st.prevNote, st.prevRaw, session, env.Models);

    const empty = buildSnapshot(sid, "api", null, {}, session, env.Models);
    if (sid && st && st.kind === "loading") { empty.source = "loading"; empty.note = st.pages > 0 ? `page ${st.pages}` : null; }
    else if (sid && st && st.kind === "error") { empty.source = "error"; empty.note = st.reason || "failed to load messages"; }
    return empty;
}

async function fetchRawIndex(env, sid) {
    // 1. Prefer single-call GET /api/experimental/session/:id/context/raw?includePrompt=true (~5.6ms p50).
    const srvRaw = await tryServerContextRaw(env, sid, true);
    if (srvRaw && Array.isArray(srvRaw.parts)) {
        const items = srvRaw.parts.map((p, i) => ({
            idx: typeof p.index === "number" ? p.index : i,
            slot: p.slot || "messages",
            wire: p.wire || "",
            role: p.role || "user",
            cat: p.category || "baseline",
            title: String(p.title || "").slice(0, 56),
            chars: num(p.chars, 0),
            estTok: num(p.tokens, 0),
            offsetTok: num(p.offsetTokens, 0),
            ref: normalizeServerRef(p.ref, p.category || "baseline", p.title || ""),
            meta: p.meta || "",
            inlineText: typeof p.text === "string" ? p.text : undefined,
        }));
        const mk = srvRaw.model ? `${srvRaw.model.providerID || ""}/${srvRaw.model.id || ""}` : "";
        return {
            ok: true,
            source: srvRaw.source === "captured" || srvRaw.source === "live" ? "live-server+api" : "server-raw",
            model: mk,
            measuredPrompt: num(srvRaw.measuredPrompt, 0),
            messageCount: num(srvRaw.messageCount, 0),
            totalChars: num(srvRaw.totalChars, 0),
            totalEstTok: num(srvRaw.totalEstimatedTokens, items.reduce((a, x) => a + x.estTok, 0)),
            items,
        };
    }

    if (!fallback) {
        return { ok: false, error: MISSING_SERVER_ERR };
    }
    const srv = await tryServerContextUsage(env, sid, true);
    return fallback.fetchRawIndex(env, sid, srv);
}

async function fetchItemText(env, sid, item) {
    if (item && typeof item.inlineText === "string") {
        return { ok: true, meta: item.meta || "live server", chars: item.inlineText.length, truncated: false, text: item.inlineText };
    }
    if (!item || !item.ref) {
        return { ok: false, error: "Preview unavailable for this item." };
    }
    const ref = item.ref;
    if (ref.k === "sys_base" || ref.k === "sys_unpersisted") {
        const srv = await tryServerContextUsage(env, sid, true);
        const srvSys = srv && Array.isArray(srv.system) ? srv.system[0] : srv && srv.prompt && Array.isArray(srv.prompt.system) ? srv.prompt.system[0] : null;
        if (srvSys && srvSys.text) {
            return { ok: true, meta: "live server · system[0]", chars: srvSys.text.length, truncated: false, text: srvSys.text };
        }
        if (fallback) {
            const fb = await fallback.fetchItemText(env, sid, item);
            if (fb) return fb;
        }
        return { ok: false, error: MISSING_SERVER_ERR };
    }
    if (ref.k === "srv_sys") {
        const srv = await tryServerContextUsage(env, sid, true);
        const sys = srv && srv.prompt && Array.isArray(srv.prompt.system) ? srv.prompt.system : [];
        const lbl = String(ref.label || "").toLowerCase();
        const src = String(ref.source || "").toLowerCase();
        const match =
            (lbl && sys.find((p) => p && p.text && String(p.label || "").toLowerCase() === lbl)) ||
            (lbl && sys.find((p) => p && p.text && String(p.label || "").toLowerCase().includes(lbl))) ||
            (src && typeof ref.idx === "number" && sys.find((p) => p && p.text && String(p.source || "").toLowerCase() === `${src}[${ref.idx}]`)) ||
            (src && sys.find((p) => p && p.text && String(p.source || "").toLowerCase() === src)) ||
            sys.find((p) => p && p.text && (
                (ref.cat === "cm_catalog" && String(p.source || "").startsWith("core/codemode")) ||
                (ref.cat === "mcp" && p.source === "core/mcp-guidance") ||
                (ref.cat === "skills" && p.source === "core/skill-guidance") ||
                ((ref.cat === "agents_local" || ref.cat === "agents_global") && String(p.source || "").startsWith("core/instructions") && (!lbl || String(p.label || "").toLowerCase().includes(lbl) || String(p.text || "").toLowerCase().includes(lbl))) ||
                (ref.cat === "baseline" && lbl && String(p.source || "").toLowerCase().includes(lbl))
            ));
        if (match && match.text) {
            const txt = String(match.text);
            const MAX = 120000;
            return {
                ok: true,
                meta: `live server · ${match.source || "system"}`,
                chars: txt.length,
                truncated: txt.length > MAX,
                text: txt.length > MAX ? txt.slice(0, MAX) + "\n\n… (truncated)" : txt,
            };
        }
        return { ok: false, error: "Verbatim text not returned by server for this item." };
    }
    if (ref.k === "raw_tools_note") {
        const srv = await tryServerContextUsage(env, sid, true);
        const srvTools = srv && Array.isArray(srv.tools) ? srv.tools : srv && srv.prompt && Array.isArray(srv.prompt.tools) ? srv.prompt.tools : null;
        if (srvTools && srvTools.length > 0) {
            const txt = srvTools.map((t) => `=== ${t.label || t.name || "tool"}${t.tokens ? ` (~${t.tokens} tok)` : ""} ===\n${t.text || JSON.stringify(t.schema || t, null, 2)}`).join("\n\n");
            const MAX = 120000;
            return {
                ok: true,
                meta: "live server · tools.definitions[]",
                chars: txt.length,
                truncated: txt.length > MAX,
                text: txt.length > MAX ? txt.slice(0, MAX) + "\n\n… (truncated)" : txt,
            };
        }
        const tlist = ref.cm ? ["execute", "subagent", "skill", "question", "cancel"] : ["read", "edit", "write", "shell", "grep", "glob", "subagent", "skill"];
        return {
            ok: true,
            meta: "built in memory at request time (~1.2–1.5k tok)",
            chars: 0,
            truncated: false,
            text: "Native tool JSON schemas sent in `tools.definitions[]`:\n\n" + tlist.map((t) => "- " + t + " (JSON schema)").join("\n") + "\n\nOpenCode constructs `tools.definitions[]` from the live tool snapshot at request time and does not store the JSON schemas in `opencode.db`.\n\nOnce draft PR #68429 (`GET /api/experimental/session/:id/context/usage?includeText=true`) is served, every full JSON schema populates automatically right here.",
        };
    }
    if (ref.k === "remote_inst_note") {
        if (fallback) {
            const fb = await fallback.fetchItemText(env, sid, item);
            if (fb) return fb;
        }
        return { ok: false, error: MISSING_SERVER_ERR };
    }
    // Message-backed items: lazy single-message HTTP fetch (works on both local and remote servers).
    if (ref.mid) {
        const res = await env.Server.RequestAsync("GET", `/api/session/${sid}/message/${ref.mid}`, null, { timeout: 15 });
        if (res && res.ok && res.json) {
            const m = res.json.data || res.json;
            const content = Array.isArray(m.content) ? m.content : [];
            let text = "", meta = m.type || "", unresolvedMedia = false;
            const images = [];
            const MAX_IMG_BYTES = 4 * 1024 * 1024;
            const addImg = (name, mime, raw, w, h, uri) => {
                if (!mime || !String(mime).startsWith("image/") || images.length >= 4) return;
                const s = typeof raw === "string" ? raw : "";
                if (!s && typeof uri === "string" && uri.startsWith("media:")) { unresolvedMedia = true; return; }
                const bytes = s.startsWith("data:") ? Math.round((s.length - s.indexOf(",") - 1) * 0.75) : Math.round(s.length * 0.75);
                if (s.length > 0 && bytes <= MAX_IMG_BYTES) {
                    images.push({ name: String(name || "image"), mime: String(mime), bytes, width: w || 0, height: h || 0, dataUrl: s.startsWith("data:") ? s : `data:${mime};base64,${s}` });
                } else if (bytes > 0) {
                    images.push({ name: String(name || "image"), mime: String(mime), bytes, width: w || 0, height: h || 0, omitted: true });
                }
            };
            if (ref.k === "rsn") {
                const ps = content.filter((p) => p.type === "reasoning");
                text = ps.map((p) => p.text || "").filter(Boolean).join("\n\n") || "(Encrypted provider thinking — no readable text.)";
                meta = "thinking";
            } else if (ref.k === "txt") {
                text = content.filter((p) => p.type === "text").map((p) => p.text || "").join("\n\n");
                meta = "assistant message";
            } else if (ref.k === "tool") {
                const p = content.find((x) => x.type === "tool" && ((ref.cid && x.id === ref.cid) || x.name === ref.name));
                if (p) {
                    const st = p.state || {};
                    const inp = st.input && typeof st.input.code === "string" ? st.input.code : typeof st.input === "string" ? st.input : JSON.stringify(st.input || {}, null, 2);
                    for (const c of (Array.isArray(st.content) ? st.content : [])) {
                        if (c && c.type !== "text") {
                            addImg(c.name || p.name, c.mime || (c.media && c.media.mime), c.data || (c.media && c.media.data) || (typeof c.uri === "string" && c.uri.startsWith("data:") ? c.uri : ""), 0, 0, c.uri);
                        }
                    }
                    const out = (Array.isArray(st.content) ? st.content : []).map((c) => (c.type === "text" ? c.text || "" : `[${c.mime || c.type || "media"}${c.name ? ": " + c.name : ""}]`)).join("\n");
                    meta = p.name;
                    const err = st.error ? `\n\n── ERROR ──\n${JSON.stringify(st.error, null, 2)}` : "";
                    text = `── INPUT ──\n${inp}\n\n── OUTPUT ──\n${out || "(empty)"}${err}`;
                }
            } else if (ref.k === "uskill") {
                const sk = (Array.isArray(m.skills) ? m.skills : []).find((s) => !ref.name || s.name === ref.name);
                meta = "inline skill";
                text = sk ? String(sk.text || "") : String(m.text || "");
            } else if (ref.k === "comp_sum") {
                meta = "compaction checkpoint summary";
                text = String(m.summary || "");
                if (m.metadata && Array.isArray(m.metadata.subagents) && m.metadata.subagents.length) {
                    text += "\n\n── SUBAGENTS ──\n" + m.metadata.subagents.map((s) => `- ${s.id} (${s.agent}, ${s.status}): ${s.title || ""}`).join("\n");
                }
            } else if (ref.k === "comp_kept") {
                meta = `serialized into <recent-context> (${m.type})`;
                text = recentMsgTextJs(m) || String(m.text || JSON.stringify(m, null, 2));
            } else if (ref.k === "comp_recent") {
                meta = "stored recent context";
                text = String((m.metadata && m.metadata.recent) || "");
            } else if (ref.k === "comp_native") {
                meta = "native provider checkpoint";
                text = JSON.stringify((m.native && m.native.messages) || [], null, 2);
            } else if (ref.k === "img") {
                const fl = Array.isArray(m.files) ? m.files.filter((f) => f && f.mime && f.mime !== "text/plain" && f.mime !== "application/x-directory") : [];
                const pick = (typeof ref.idx === "number" && fl[ref.idx]) || (ref.name && fl.find((f) => f.name === ref.name)) || fl[0];
                if (pick) {
                    const pm = String(pick.mime || "");
                    if (pm.startsWith("image/")) {
                        meta = "image attachment";
                        addImg(pick.name, pm, pick.data || (typeof pick.uri === "string" && pick.uri.startsWith("data:") ? pick.uri : ""), pick.width, pick.height, pick.uri);
                    } else {
                        const mod = pm === "application/pdf" ? "pdf" : pm.startsWith("audio/") ? "audio" : pm.startsWith("video/") ? "video" : "binary";
                        meta = `${mod} attachment`;
                        const raw = pick.data || (typeof pick.uri === "string" && pick.uri.startsWith("data:") ? pick.uri.slice(pick.uri.indexOf(",") + 1) : "");
                        if (!raw && typeof pick.uri === "string" && pick.uri.startsWith("media:")) unresolvedMedia = true;
                        images.push({ name: String(pick.name || mod), mime: pm, bytes: raw ? Math.round(String(raw).length * 0.75) : 0, modality: mod, nonImage: true });
                    }
                } else {
                    meta = "media attachment";
                    for (const p of content) {
                        if (p && p.type === "tool" && p.state && Array.isArray(p.state.content)) {
                            for (const c of p.state.content) {
                                if (c && c.type !== "text") {
                                    const cm = String(c.mime || (c.media && c.media.mime) || "");
                                    if (cm.startsWith("image/")) addImg(c.name || p.name, cm, c.data || (c.media && c.media.data) || (typeof c.uri === "string" && c.uri.startsWith("data:") ? c.uri : ""), 0, 0, c.uri);
                                    else if (cm) {
                                        const mod = cm === "application/pdf" ? "pdf" : cm.startsWith("audio/") ? "audio" : cm.startsWith("video/") ? "video" : "binary";
                                        const cd = c.data || (c.media && c.media.data) || "";
                                        images.push({ name: String(c.name || p.name || mod), mime: cm, bytes: cd ? Math.round(String(cd).length * 0.75) : 0, modality: mod, nonImage: true });
                                    }
                                }
                            }
                        }
                    }
                }
                text = "";
            } else {
                text = m.text || m.summary || (m.command ? `$ ${m.command}\n\n${typeof m.output === "string" ? m.output : JSON.stringify(m.output || "", null, 2)}` : JSON.stringify(m, null, 2));
            }
            if (unresolvedMedia && fallback && env.Server.IsLocal()) {
                const loc = await fallback.fetchItemText(env, sid, item);
                if (loc && loc.ok) return loc;
            }
            const MAX = 120000;
            const truncated = text.length > MAX;
            return { ok: true, meta, chars: text.length, truncated, text: truncated ? text.slice(0, MAX) + "\n\n… (truncated)" : text, images: images.length ? images : undefined };
        }
    }
    // Local SQLite fallback (instruction_blob refs & offline message blob lookup) when fallback.js is present.
    if (fallback) {
        const fb = await fallback.fetchItemText(env, sid, item);
        if (fb) return fb;
    }
    return { ok: false, error: fallback ? "Full content is only available locally until the server exposes /context/usage." : MISSING_SERVER_ERR };
}

module.exports = {
    allocateCells,
    load,
    fetchItemText,
    fetchRawIndex,
    fmtTok,
    fmtExact,
    fmtBytes,
    fmtPct,
    bucketLabel,
    num,
    normalizeServerRef,
    serverUsageToRaw,
    buildSnapshot,
    truncOutJs,
    serToolOutJs,
    recentMsgTextJs,
};
