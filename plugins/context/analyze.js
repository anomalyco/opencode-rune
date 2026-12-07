// Thin Context API client backed by:
//   - GET /api/experimental/session/:id/context/usage (anomalyco/opencode#68429)
//   - GET /api/experimental/session/:id/context/raw?includePrompt=true
//   - GET /api/session/:id/message/:mid (lazy single-part text & on-demand media)
//
// Queries the server API FIRST on both local and remote servers. When a stock
// server returns non-OK (e.g. 404), delegates to optional `./fallback.js` if present.

// TEMPORARY stock-server fallback: delete `fallback.js` once anomalyco/opencode#68429 ships everywhere.
let fallback = null;
try { fallback = require("./fallback"); } catch (_e) { fallback = null; }

const MISSING_SERVER_ERR = "Context breakdown requires a server with /api/experimental/session/:id/context/usage.";
const CATS = ["compaction", "codemode", "files", "shell", "agents", "media", "skills", "agents_global", "agents_local", "mcp", "cm_catalog", "baseline", "reasoning", "chat", "notices"];
const CAT_SET = new Set(CATS);
const MAX_TEXT = 120000;
const MAX_IMG_BYTES = 4 * 1024 * 1024;
const ENCRYPTED_THINKING = "(Encrypted provider thinking \u2014 no readable text.)";

// 1-entry cache for `usage?includeText=true` keyed by `${sessionID}:${throughSeq}`.
let usageTextCache = null;
const knownSeq = Object.create(null);

const num = (v, fb) => (typeof v === "number" && Number.isFinite(v) ? v : fb);
const estSecTok = (s) => (s && s.length > 0 ? Math.max(1, Math.round(s.length / 3.1)) : 0);

function truncateText(str) {
    const s = String(str || "");
    const truncated = s.length > MAX_TEXT;
    return { chars: s.length, truncated, text: truncated ? s.slice(0, MAX_TEXT) + "\n\n\u2026 (truncated)" : s };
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
    const abs = Math.abs(n || 0), sign = n < 0 ? "-" : "";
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

function fmtBytes(b) {
    if (b >= 1024 * 1024) return `${(b / (1024 * 1024)).toFixed(1)} MB`;
    if (b >= 1024) return `${Math.round(b / 1024)} KB`;
    return `${Math.round(b || 0)} B`;
}

function fmtPct(ratio) {
    const p = (ratio || 0) * 100;
    if (p <= 0) return "0%";
    if (p < 0.1) return "<0.1%";
    return p < 1 ? `${p.toFixed(1)}%` : `${Math.round(p)}%`;
}

function bucketLabel(b, fb, mediaInfo) {
    if (!b) return fb || "";
    if (b.id === "agents_global") return b.count > 1 ? `AGENTS.md (${b.count} global)` : "AGENTS.md (global)";
    if (b.id === "agents_local") return b.count > 1 ? `AGENTS.md (${b.count} dirs)` : "AGENTS.md (project)";
    if (b.id === "media") {
        const mimes = mediaInfo && Array.isArray(mediaInfo.mimes) ? mediaInfo.mimes : [];
        const hasNonImg = mimes.some((m) => /^(application\/pdf|pdf|audio|video)/i.test(String(m || "")))
            || (Array.isArray(b.items) && b.items.some((it) => /\.(pdf|mp3|wav|m4a|ogg|flac|mp4|webm|mov)$/i.test(String((it && it.label) || ""))));
        return hasNonImg ? "Media" : "Images";
    }
    return fb || b.id;
}

// Single authoritative reconciliation from measured provider prompt vs unscaled estimate.
function computeReconcile(measured, estTotal) {
    if (measured <= 0) return { reconcile: { kind: "no_request" }, scale: 1, unattributedTok: 0 };
    if (estTotal <= measured) {
        const residualTok = measured - estTotal;
        return { reconcile: { kind: "under", residualTok, residualPct: Math.round((residualTok / measured) * 100) }, scale: 1, unattributedTok: residualTok };
    }
    const over = (estTotal - measured) / measured;
    const overPct = Math.max(1, Math.round(over * 100));
    if (over <= 0.05) return { reconcile: { kind: "tolerance", overPct, scale: measured / estTotal }, scale: measured / estTotal, unattributedTok: 0 };
    if (over <= 0.15) return { reconcile: { kind: "drift", overPct, scale: measured / estTotal }, scale: measured / estTotal, unattributedTok: 0 };
    return { reconcile: { kind: "mismatch", overPct }, scale: 0, unattributedTok: 0 };
}

function finalizeSnapshot(o, win, session, models) {
    const provider = (win && win.model && win.model.providerID) || (session && (session.usageProviderId || session.providerId)) || null;
    const modelId = (win && win.model && win.model.id) || (session && (session.usageModelId || session.modelId)) || null;
    const catalog = provider && modelId ? models.Get(provider, modelId) : null;
    const srvLimit = win ? num(win.limit, 0) : 0;
    const limit = srvLimit > 0 ? srvLimit : (catalog && catalog.contextLimit > 0 ? catalog.contextLimit : null);
    const srvTrig = win ? num(win.compactionTrigger, 0) : 0;
    const srvRes = win ? num(win.reserve, 0) : 0;
    const compactionTrigger = srvTrig > 0 ? srvTrig : limit ? Math.max(1, limit - (srvRes > 0 ? srvRes : Math.max(16000, Math.round(limit * 0.15)))) : null;

    const { measured, estTotal } = o;
    const { reconcile, scale, unattributedTok } = computeReconcile(measured, estTotal);
    const usedDenom = measured > 0 ? measured : Math.max(1, estTotal);
    const buckets = [];
    for (const b of o.rawBuckets) {
        if (!b || b.estTok <= 0) continue;
        const disp = reconcile.kind === "mismatch" ? 0 : measured > 0 ? Math.round(b.estTok * scale) : b.estTok;
        const shareUsed = (measured > 0 && reconcile.kind !== "mismatch" ? disp : b.estTok) / usedDenom;
        buckets.push({ id: b.id, estTok: b.estTok, displayTok: disp, shareUsed, count: b.count, inTok: b.inTok, outTok: b.outTok, items: b.items });
    }
    buckets.sort((a, b) => b.estTok - a.estTok);

    const lastDenom = o.lastIn + o.lastRead + o.lastWrite;
    const cachePct = lastDenom > 0 ? Math.round((o.lastRead / lastDenom) * 100) : (measured > 0 ? Math.round((o.lastRead / measured) * 100) : 0);
    const sessDenom = o.sessIn + o.sessRead + o.sessWrite;
    const sessRatio = sessDenom > 0 ? (o.sessRead / sessDenom) * 100 : cachePct;

    return {
        sid: o.sid, source: o.source, note: o.note, measured,
        cacheRead: o.lastRead, cachePct,
        sessCachePct: Math.round(sessRatio), sessCachePctText: `${sessRatio.toFixed(2)}%`,
        sessCacheRead: o.sessRead, sessCacheIn: o.sessIn, sessCacheWrite: o.sessWrite,
        cacheMissCount: o.cacheMissCount, cacheStepCount: o.cacheStepCount,
        limit, compactionTrigger,
        usagePct: limit && measured > 0 ? Math.round((measured / limit) * 100) : null,
        overflow: limit != null && measured > limit,
        compacted: !!o.compacted, baseEstTok: o.baseEstTok || 0, baseRendered: !!o.baseRendered,
        skillLoadedCount: o.skillLoadedCount || 0, mcpUpdateCount: o.mcpUpdateCount || 0, cmUpdateCount: o.cmUpdateCount || 0,
        estTotal, reconcile, buckets, unattributedTok, media: o.media, steps: o.steps,
        sig: `${o.sid}:${o.source}:${measured}:${estTotal}:${o.steps.length}:${o.media.count}:${o.media.measuredTok || 0}:${limit || 0}`,
    };
}

// Direct single-pass mapping from slim `anomalyco/opencode#68429` `/context/usage` JSON.
function snapshotFromServer(sid, srv, session, models) {
    const byId = Object.create(null);
    const getOrCreate = (id) => (byId[id] || (byId[id] = { id, estTok: 0, count: 0, inTok: null, outTok: null, items: [] }));

    for (const b of srv.buckets) {
        if (!b || !CAT_SET.has(b.id)) continue;
        const e = getOrCreate(b.id);
        e.estTok = Math.max(0, num(b.tokens, 0));
        e.count = Math.max(0, num(b.count, 0));
        if (b.inTok != null || b.outTok != null) { e.inTok = num(b.inTok, 0); e.outTok = num(b.outTok, 0); }
        e.items = (Array.isArray(b.items) ? b.items : []).map((it) => ({
            id: it.id, cat: b.id,
            label: b.id === "baseline" ? String(it.label || "").replace(/^ref:\s*/i, "") : it.label,
            tokens: num(it.tokens, 0), chars: num(it.chars, 0),
            inTok: it.inTok != null ? num(it.inTok, 0) : undefined,
            outTok: it.outTok != null ? num(it.outTok, 0) : undefined,
            ref: it.ref && typeof it.ref === "object" ? it.ref : null,
        }));
    }

    // Derive prompt totals from arrays and fold request-time `system[0]` / `tools[]` if missing from `buckets`.
    const pr = srv.prompt;
    const sysArr = pr && Array.isArray(pr.system) ? pr.system : [];
    const toolArr = pr && Array.isArray(pr.tools) ? pr.tools : [];
    const available = sysArr.length > 0 || toolArr.length > 0;
    const s0 = sysArr[0];
    if (s0 && num(s0.tokens, 0) > 0 && !(byId.baseline && byId.baseline.items.some((x) => x.id === "srv-sys-base" || (x.ref && (x.ref.kind === "system" || x.ref.source === "core/system"))))) {
        const t = getOrCreate("baseline");
        t.estTok += num(s0.tokens, 0);
        t.count += 1;
        t.items.unshift({ id: "srv-sys-base", cat: "baseline", label: s0.label || "Base & model system prompt", tokens: num(s0.tokens, 0), chars: num(s0.chars, 0), ref: { kind: "system", source: s0.source || "core/system", index: 0, name: s0.label || "" } });
    }
    let toolTokens = 0, toolChars = 0;
    for (const tl of toolArr) { toolTokens += num(tl && tl.tokens, 0); toolChars += num(tl && tl.chars, 0); }
    if (toolTokens > 0 && !(byId.cm_catalog && byId.cm_catalog.items.some((x) => x.id === "srv-tool-schemas" || (x.ref && x.ref.kind === "tools")))) {
        const t = getOrCreate("cm_catalog");
        t.estTok += toolTokens;
        t.count += 1;
        t.items.push({ id: "srv-tool-schemas", cat: "cm_catalog", label: `Native tool schemas (${toolArr.length || "core"})`, tokens: toolTokens, chars: toolChars, ref: { kind: "tools" } });
    }

    const rawBuckets = Object.values(byId);
    const bucketSum = rawBuckets.reduce((a, b) => a + b.estTok, 0);
    const estTotal = Math.max(bucketSum, num(srv.estimatedTotal, 0));

    const steps = (Array.isArray(srv.steps) ? srv.steps : []).map((s, i) => {
        const inp = num(s.input, 0), cr = num(s.cacheRead, 0), cw = num(s.cacheWrite, 0);
        const prompt = num(s.prompt, inp + cr + cw);
        const denom = inp + cr + cw || prompt;
        return { index: i + 1, prompt, delta: num(s.delta, 0), cacheRead: cr, cachePct: denom > 0 ? Math.round((cr / denom) * 100) : 0, primaryCat: s.primary || "codemode", label: s.label || "" };
    });

    const w = srv.window || {}, c = srv.cache || {}, cl = c.last || {}, cs = c.session || {};
    const lastStep = steps.length ? steps[steps.length - 1] : null;
    const lastRead = num(cl.cacheRead, lastStep ? lastStep.cacheRead : 0);
    const lastWrite = num(cl.cacheWrite, 0);
    const rawMeasured = num(w.measured, 0);
    const lastIn = num(cl.input, rawMeasured > 0 ? Math.max(0, rawMeasured - lastRead - lastWrite) : 0);
    const measured = rawMeasured > 0 ? rawMeasured : (lastIn + lastRead + lastWrite || (lastStep ? lastStep.prompt : 0));

    const md = srv.media || {}, dims = Array.isArray(md.dims) ? md.dims : [];
    const media = {
        count: num(md.count, 0), bytes: num(md.bytes, 0),
        sampleDims: dims.slice(0, 4).map((d) => `${d.width}x${d.height}`),
        mimes: [...new Set(dims.map((d) => String(d.mime || "").replace(/^image\//, "")).filter(Boolean))].slice(0, 4),
    };

    return finalizeSnapshot({
        sid, source: "server", note: "server /context/usage", measured, estTotal, rawBuckets, steps, media,
        lastIn, lastRead, lastWrite,
        sessIn: num(cs.input, lastIn), sessRead: num(cs.cacheRead, lastRead), sessWrite: num(cs.cacheWrite, lastWrite),
        cacheMissCount: num(c.misses, 0), cacheStepCount: steps.length,
        compacted: !!srv.compacted, baseRendered: available || !!(byId.baseline && byId.baseline.estTok > 0),
    }, w, session, models);
}

// Tiny adapter for disposable `./fallback.js` output (and empty loading/error snapshots).
function snapshotFromFallback(sid, source, note, raw, session, models) {
    const r = raw || {}, lastU = r.lastUsage && typeof r.lastUsage === "object" ? r.lastUsage : null, su = session && session.usage;
    const lastIn = lastU ? num(lastU.input, 0) : (su ? su.input : 0);
    const lastRead = lastU ? num(lastU.cacheRead, 0) : (su ? su.cacheRead : 0);
    const lastWrite = lastU ? num(lastU.cacheWrite, 0) : (su ? su.cacheWrite : 0);
    const bEst = r.bucketEst || {}, bCnt = r.bucketCnt || {}, bItems = r.bucketItems || {};
    const rawBuckets = [];
    let estTotal = 0;
    for (const cid of CATS) {
        const est = Math.max(0, num(bEst[cid], 0));
        estTotal += est;
        if (est > 0) rawBuckets.push({ id: cid, estTok: est, count: Math.max(0, num(bCnt[cid], 0)), inTok: cid === "codemode" ? num(r.codeInTok, 0) : null, outTok: cid === "codemode" ? num(r.codeOutTok, 0) : null, items: Array.isArray(bItems[cid]) ? bItems[cid] : [] });
    }
    const steps = Array.isArray(r.steps) ? r.steps : [], ct = r.cacheTotals || null, rm = r.media || {};
    const media = { count: num(rm.count, 0), bytes: num(rm.bytes, 0), sampleDims: Array.isArray(rm.sampleDims) ? rm.sampleDims : [], mimes: Array.isArray(rm.mimes) ? rm.mimes : [], measuredTok: num(rm.measuredTok, 0) };
    return finalizeSnapshot({
        sid, source, note, measured: lastIn + lastRead + lastWrite, estTotal, rawBuckets, steps, media,
        lastIn, lastRead, lastWrite,
        sessIn: ct ? num(ct.input, lastIn) : lastIn, sessRead: ct ? num(ct.read, lastRead) : lastRead, sessWrite: ct ? num(ct.write, lastWrite) : lastWrite,
        cacheMissCount: ct ? num(ct.misses, 0) : 0, cacheStepCount: ct ? num(ct.steps, steps.length) : steps.length,
        compacted: !!r.compacted, baseEstTok: num(r.baseEstTok, 0), baseRendered: !!r.baseRendered,
        skillLoadedCount: num(r.skillLoadedCount, 0), mcpUpdateCount: num(r.mcpUpdateCount, 0), cmUpdateCount: num(r.cmUpdateCount, 0),
    }, null, session, models);
}

async function tryServerGet(env, path, timeout) {
    try {
        const res = await env.Server.RequestAsync("GET", path, null, { timeout });
        if (res && res.ok && res.json) return res.json.data || res.json;
    } catch (_e) {}
    return null;
}

async function getUsageWithText(env, sid, seqHint) {
    const seq = seqHint != null ? seqHint : knownSeq[sid];
    if (seq != null && usageTextCache && usageTextCache.key === `${sid}:${seq}`) return usageTextCache.data;
    const srv = await tryServerGet(env, `/api/experimental/session/${sid}/context/usage?includeText=true`, 4);
    if (srv) {
        const respSeq = srv.throughSeq != null ? srv.throughSeq : seq;
        if (respSeq != null) { knownSeq[sid] = respSeq; usageTextCache = { key: `${sid}:${respSeq}`, data: srv }; }
    }
    return srv;
}

function startUsageFetch(env, dbStates, sid, key, prev) {
    dbStates[sid] = { kind: "loading", key, prev, pages: 0 };
    task.spawn(async () => {
        const commit = (next) => { const cur = dbStates[sid]; if (cur && cur.key === key) { dbStates[sid] = next; env.refresh(); } };
        try {
            const srv = await tryServerGet(env, `/api/experimental/session/${sid}/context/usage`, 4);
            if (srv && Array.isArray(srv.buckets)) {
                if (srv.throughSeq != null) knownSeq[sid] = srv.throughSeq;
                return commit({ kind: "ready", source: "server", note: "server /context/usage", key, srv });
            }
            if (!fallback) return commit({ kind: "error", key, reason: MISSING_SERVER_ERR, prev });
            const fb = await fallback.loadUsage(env, sid, (pg) => { const cur = dbStates[sid]; if (cur && cur.key === key) cur.pages = pg; });
            commit(fb && fb.ok
                ? { kind: "ready", source: fb.source, note: fb.note, key, raw: fb.raw }
                : { kind: "error", key, reason: (fb && fb.error) || "request failed", prev });
        } catch (e) {
            commit({ kind: "error", key, reason: String(e), prev });
        }
    });
}

function load(env, dbStates, sid, session) {
    const key = `${sid}:${session ? session.messagesVersion : 0}`;
    const cur = dbStates[sid];
    if (sid && (!cur || cur.key !== key)) {
        const prev = cur ? (cur.kind === "ready" ? { source: cur.source, note: cur.note, srv: cur.srv, raw: cur.raw } : cur.prev) : null;
        startUsageFetch(env, dbStates, sid, key, prev);
    }
    const st = dbStates[sid];
    const entry = st && st.kind === "ready" ? st : st && st.prev;
    if (entry) return entry.srv ? snapshotFromServer(sid, entry.srv, session, env.Models) : snapshotFromFallback(sid, entry.source || "api", entry.note, entry.raw, session, env.Models);
    const empty = snapshotFromFallback(sid, "api", null, null, session, env.Models);
    if (sid && st && st.kind === "loading") { empty.source = "loading"; empty.note = st.pages > 0 ? `page ${st.pages}` : null; }
    else if (sid && st && st.kind === "error") { empty.source = "error"; empty.note = st.reason || "failed to load messages"; }
    return empty;
}

async function fetchRawIndex(env, sid) {
    const srvRaw = await tryServerGet(env, `/api/experimental/session/${sid}/context/raw?includePrompt=true`, 8);
    if (srvRaw && Array.isArray(srvRaw.parts)) {
        if (srvRaw.throughSeq != null) knownSeq[sid] = srvRaw.throughSeq;
        let totalChars = 0, totalEstTok = 0, msgParts = 0;
        const msgIds = new Set();
        const items = srvRaw.parts.map((p, i) => {
            const chars = num(p.chars, 0), estTok = num(p.tokens, 0), slot = p.slot || "messages";
            totalChars += chars;
            totalEstTok += estTok;
            if (slot === "messages") { msgParts += 1; if (p.ref && p.ref.messageID) msgIds.add(p.ref.messageID); }
            return {
                idx: typeof p.index === "number" ? p.index : i, slot, wire: p.wire || "", role: p.role || "user",
                cat: p.category || "baseline", title: String(p.title || "").slice(0, 56),
                chars, estTok, offsetTok: num(p.offsetTokens, 0),
                ref: p.ref && typeof p.ref === "object" ? p.ref : null,
                meta: p.meta || "", inlineText: typeof p.text === "string" ? p.text : undefined,
            };
        });
        const m = srvRaw.model;
        return {
            ok: true, source: srvRaw.source === "live" ? "live-server+api" : "server-raw",
            throughSeq: srvRaw.throughSeq,
            model: m ? (typeof m === "string" ? m : `${m.providerID || ""}/${m.id || ""}`) : "",
            measuredPrompt: num(srvRaw.measuredPrompt, 0),
            messageCount: msgIds.size || msgParts, totalChars, totalEstTok, items,
        };
    }
    if (!fallback) return { ok: false, error: MISSING_SERVER_ERR };
    return fallback.fetchRawIndex(env, sid, await getUsageWithText(env, sid));
}

function createMediaCollector() {
    const images = [];
    let unresolved = false;
    const modOf = (m) => (m === "application/pdf" ? "pdf" : m.startsWith("audio/") ? "audio" : m.startsWith("video/") ? "video" : "binary");
    const add = (entry, fallbackName, allowNonImage) => {
        if (!entry || typeof entry !== "object") return;
        const mime = String(entry.mime || (entry.media && entry.media.mime) || "");
        if (!mime) return;
        const uri = typeof entry.uri === "string" ? entry.uri : "";
        const raw = entry.data || (entry.media && entry.media.data) || (uri.startsWith("data:") ? uri : "");
        const s = typeof raw === "string" ? raw : "";
        if (!s && uri.startsWith("media:")) { unresolved = true; if (mime.startsWith("image/")) return; }
        const b64Len = s.startsWith("data:") ? Math.max(0, s.length - s.indexOf(",") - 1) : s.length;
        const bytes = b64Len > 0 ? Math.round(b64Len * 0.75) : 0;
        const name = String(entry.name || fallbackName || (mime.startsWith("image/") ? "image" : modOf(mime)));
        if (mime.startsWith("image/")) {
            if (images.length >= 4 || bytes <= 0) return;
            const base = { name, mime, bytes, width: entry.width || 0, height: entry.height || 0 };
            images.push(bytes <= MAX_IMG_BYTES ? { ...base, dataUrl: s.startsWith("data:") ? s : `data:${mime};base64,${s}` } : { ...base, omitted: true });
        } else if (allowNonImage) {
            images.push({ name, mime, bytes, modality: modOf(mime), nonImage: true });
        }
    };
    return { images, isUnresolved: () => unresolved, add };
}

function formatToolPart(p, media) {
    const st = p.state || {};
    const inpRaw = st.input && typeof st.input.code === "string" ? st.input.code : typeof st.input === "string" ? st.input : JSON.stringify(st.input || {}, null, 2);
    const list = Array.isArray(st.content) ? st.content : [];
    for (const c of list) if (c && c.type !== "text") media.add(c, p.name, false);
    const outRaw = list.map((c) => (c && c.type === "text" ? c.text || "" : `[${(c && (c.mime || c.type)) || "media"}${c && c.name ? ": " + c.name : ""}]`)).join("\n");
    const errRaw = st.error ? JSON.stringify(st.error, null, 2) : "";
    const inpT = truncateText(inpRaw), outT = truncateText(outRaw);
    const sections = [
        { kind: "input", label: "Input", text: inpT.text, tokens: estSecTok(inpRaw) },
        { kind: "output", label: "Output", text: outT.text || "(empty)", tokens: estSecTok(outRaw) },
    ];
    let chars = inpT.chars + outT.chars, truncated = inpT.truncated || outT.truncated;
    if (errRaw) {
        const errT = truncateText(errRaw);
        sections.push({ kind: "error", label: "Error", text: errT.text, tokens: estSecTok(errRaw) });
        chars += errT.chars;
        truncated = truncated || errT.truncated;
    }
    return { meta: p.name, chars, truncated, sections, text: sections.map((s) => `\u2500\u2500 ${s.label.toUpperCase()} \u2500\u2500\n${s.text}`).join("\n\n") };
}

function findPromptEntry(sys, ref, item) {
    const src = String(ref.source || "").toLowerCase(), name = String(ref.name || "").toLowerCase();
    const lbl = String((item && (item.label || item.title)) || ref.name || "").toLowerCase(), cat = (item && item.cat) || "";
    if (typeof ref.index === "number" && sys[ref.index] && sys[ref.index].text && (!src || String(sys[ref.index].source || "").toLowerCase().startsWith(src))) return sys[ref.index];
    return (src && typeof ref.index === "number" && sys.find((p) => p && p.text && String(p.source || "").toLowerCase() === `${src}[${ref.index}]`))
        || (src && name && sys.find((p) => p && p.text && String(p.source || "").toLowerCase() === src && String(p.label || "").toLowerCase().includes(name)))
        || (lbl && sys.find((p) => p && p.text && String(p.label || "").toLowerCase() === lbl))
        || (name && sys.find((p) => p && p.text && String(p.label || "").toLowerCase() === name))
        || (lbl && sys.find((p) => p && p.text && String(p.label || "").toLowerCase().includes(lbl)))
        || (src && sys.find((p) => p && p.text && String(p.source || "").toLowerCase() === src))
        || sys.find((p) => p && p.text && (
            (cat === "cm_catalog" && String(p.source || "").startsWith("core/codemode"))
            || (cat === "mcp" && p.source === "core/mcp-guidance")
            || (cat === "skills" && p.source === "core/skill-guidance")
            || ((cat === "agents_local" || cat === "agents_global") && String(p.source || "").startsWith("core/instructions") && (!lbl || String(p.label || "").toLowerCase().includes(lbl) || String(p.text || "").toLowerCase().includes(lbl)))
            || (cat === "baseline" && lbl && String(p.source || "").toLowerCase().includes(lbl))
        )) || null;
}

function extractMessageMedia(m, content, ref, media) {
    const fl = Array.isArray(m.files) ? m.files.filter((f) => f && f.mime && f.mime !== "text/plain" && f.mime !== "application/x-directory") : [];
    const idx = typeof ref.index === "number" ? ref.index : ref.idx;
    const pick = (typeof idx === "number" && fl[idx]) || (ref.name && fl.find((f) => f.name === ref.name)) || fl[0];
    if (pick) { media.add(pick, pick.name, true); return media.images[0] && media.images[0].nonImage ? `${media.images[0].modality} attachment` : "image attachment"; }
    for (const p of content) if (p && p.type === "tool" && p.state && Array.isArray(p.state.content)) for (const c of p.state.content) if (c && c.type !== "text") media.add(c, p.name, true);
    return "media attachment";
}

function formatCompaction(m, tag) {
    if (tag === "kept" || m.type !== "compaction") return { meta: `serialized into <recent-context> (${m.type})`, text: recentMsgTextJs(m) || String(m.text || JSON.stringify(m, null, 2)) };
    if (tag === "native" || (m.native && m.native.messages && !m.summary)) return { meta: "native provider checkpoint", text: JSON.stringify((m.native && m.native.messages) || [], null, 2) };
    if (tag === "recent") return { meta: "stored recent context", text: String((m.metadata && m.metadata.recent) || "") };
    let text = String(m.summary || "");
    if (m.metadata && Array.isArray(m.metadata.subagents) && m.metadata.subagents.length) {
        text += "\n\n\u2500\u2500 SUBAGENTS \u2500\u2500\n" + m.metadata.subagents.map((s) => `- ${s.id} (${s.agent}, ${s.status}): ${s.title || ""}`).join("\n");
    }
    return { meta: "compaction checkpoint summary", text };
}

async function fetchItemText(env, sid, item, throughSeq) {
    if (item && typeof item.inlineText === "string") return { ok: true, meta: item.meta || "live server", ...truncateText(item.inlineText) };
    if (!item || !item.ref) return { ok: false, error: "Preview unavailable for this item." };
    const ref = item.ref;

    // 1. Prompt-backed refs (`system`, `instruction`, `tools` + legacy fallback equivalents).
    if (ref.kind === "system" || ref.k === "sys_base" || ref.k === "sys_unpersisted") {
        const srv = await getUsageWithText(env, sid, throughSeq);
        const sys = srv && srv.prompt && Array.isArray(srv.prompt.system) ? srv.prompt.system : [];
        const hit = (ref.kind === "system" && findPromptEntry(sys, ref, item)) || sys[0];
        if (hit && hit.text) return { ok: true, meta: `live server \u00b7 ${hit.source || "system[0]"}`, ...truncateText(hit.text) };
        if (fallback) { const fb = await fallback.fetchItemText(env, sid, ref.k ? item : { ...item, ref: { k: "sys_base" } }); if (fb) return fb; }
        return { ok: false, error: MISSING_SERVER_ERR };
    }
    if (ref.kind === "instruction" && !ref.messageID) {
        const srv = await getUsageWithText(env, sid, throughSeq);
        const hit = findPromptEntry(srv && srv.prompt && Array.isArray(srv.prompt.system) ? srv.prompt.system : [], ref, item);
        return hit && hit.text ? { ok: true, meta: `live server \u00b7 ${hit.source || "system"}`, ...truncateText(hit.text) } : { ok: false, error: "Verbatim text not returned by server for this item." };
    }
    if (ref.kind === "tools" || ref.k === "raw_tools_note") {
        const srv = await getUsageWithText(env, sid, throughSeq);
        const tools = srv && srv.prompt && Array.isArray(srv.prompt.tools) ? srv.prompt.tools : [];
        if (tools.length > 0) {
            const pick = ref.name ? tools.filter((t) => t && (t.label === ref.name || t.source === ref.name)) : tools;
            const joined = (pick.length ? pick : tools).map((t) => `=== ${t.label || "tool"}${t.tokens ? ` (~${t.tokens} tok)` : ""} ===\n${t.text || JSON.stringify(t, null, 2)}`).join("\n\n");
            return { ok: true, meta: "live server \u00b7 tools.definitions[]", ...truncateText(joined) };
        }
        const tlist = ref.cm ? ["execute", "subagent", "skill", "question", "cancel"] : ["read", "edit", "write", "shell", "grep", "glob", "subagent", "skill"];
        return { ok: true, meta: "built in memory at request time (~1.2\u20131.5k tok)", chars: 0, truncated: false, text: "Native tool JSON schemas sent in `tools.definitions[]`:\n\n" + tlist.map((t) => `- ${t} (JSON schema)`).join("\n") + "\n\nOpenCode builds `tools.definitions[]` at request time. Connect to a server with `/api/experimental/session/:id/context/usage?includeText=true` to inspect full JSON schemas." };
    }

    // 2. Message-backed refs (`part`, `message`, `compaction`, `instruction` w/ messageID, and legacy `ref.mid`).
    const mid = ref.messageID || ref.mid;
    if (mid) {
        const m = await tryServerGet(env, `/api/session/${sid}/message/${mid}`, 15);
        if (m) {
            const content = Array.isArray(m.content) ? m.content : [];
            const media = createMediaCollector();
            let text = "", meta = m.type || "", toolRes = null;
            const partId = ref.partID || ref.cid, toolName = ref.toolName || (ref.k === "tool" ? ref.name : "");
            const p = (ref.kind === "part" || ref.k === "tool")
                ? ((partId && content.find((x) => x && x.id === partId))
                    || (typeof ref.index === "number" && content[ref.index])
                    || (toolName && content.find((x) => x && x.type === "tool" && x.name === toolName))
                    || null)
                : null;

            if (p && p.type === "tool") {
                toolRes = formatToolPart(p, media);
            } else if (p && p.type === "reasoning") {
                meta = "thinking"; text = p.text || ENCRYPTED_THINKING;
            } else if (p && p.type === "text") {
                meta = "assistant message"; text = p.text || "";
            } else if (ref.kind === "compaction" || (ref.k && ref.k.startsWith("comp_"))) {
                ({ meta, text } = formatCompaction(m, ref.source || ref.name || (ref.k ? ref.k.slice(5) : "")));
            } else if (ref.k === "img" || item.cat === "media") {
                meta = extractMessageMedia(m, content, ref, media);
            } else if (ref.k === "uskill" || (item.cat === "skills" && m.type === "user" && Array.isArray(m.skills))) {
                const sk = (Array.isArray(m.skills) ? m.skills : []).find((s) => !ref.name || s.name === ref.name) || (typeof ref.index === "number" && m.skills && m.skills[ref.index]);
                meta = "inline skill"; text = sk ? String(sk.text || "") : String(m.text || "");
            } else if (ref.k === "rsn" || (ref.kind === "part" && item.cat === "reasoning")) {
                meta = "thinking"; text = content.filter((x) => x && x.type === "reasoning").map((x) => x.text || "").filter(Boolean).join("\n\n") || ENCRYPTED_THINKING;
            } else if (ref.k === "txt" || (ref.kind === "part" && item.cat === "chat" && content.length)) {
                meta = "assistant message"; text = content.filter((x) => x && x.type === "text").map((x) => x.text || "").join("\n\n");
            } else {
                text = p ? JSON.stringify(p, null, 2) : (m.text || m.summary || (m.command ? `$ ${m.command}\n\n${typeof m.output === "string" ? m.output : JSON.stringify(m.output || "", null, 2)}` : JSON.stringify(m, null, 2)));
            }

            if (media.isUnresolved() && fallback && env.Server.IsLocal()) {
                const loc = await fallback.fetchItemText(env, sid, item);
                if (loc && loc.ok) return loc;
            }
            const images = media.images.length ? media.images : undefined;
            return toolRes ? { ok: true, ...toolRes, images } : { ok: true, meta, ...truncateText(text), images };
        }
    }

    // 3. Disposable local SQLite / remote note fallback when `fallback.js` is present.
    if (fallback) { const fb = await fallback.fetchItemText(env, sid, item); if (fb) return fb; }
    return { ok: false, error: fallback ? "Full content is only available locally until the server exposes /context/usage." : MISSING_SERVER_ERR };
}

module.exports = { load, fetchItemText, fetchRawIndex, fmtTok, fmtBytes, fmtPct, bucketLabel, num, serToolOutJs, recentMsgTextJs };
