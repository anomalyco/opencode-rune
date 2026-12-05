// Exact per-step provider-delta context accounting engine.
//
// How it eliminates fake "Unattributed" gaps without ever fabricating precision:
// 1. Model-generated tokens (assistant prose + tool call inputs like write/edit/execute code)
//    use exact `prev.tokens.output` distributed by char weight (fixes WGSL/Rust 2.1 chars/tok!).
// 2. Thinking tokens use exact `prev.tokens.reasoning` when retained by the provider
//    (fixes summarized Gemini reasoning text!), and deduct automatically when `delta < 0`
//    across a user-turn boundary.
// 3. Pure-text tool/user returns (no images in the step) calibrate to exact
//    `delta - replayedOut - replayedRsn` whenever implied chars/token is physically plausible
//    (`0.8 <= chars/tok <= 8.0`).
// 4. Steps carrying images solve exact image tokens `delta - replayedOut - replayedRsn - textIn`
//    when per-image tokens are plausible (`120..6000 tok/img`), promoting `Images` into a real
//    measured bucket; otherwise leaves opaque image cost honestly in `Unattributed`.
// 5. Initial step-1 baseline reads `instruction_state` + `instruction_blob` verbatim when local
//    `opencode.db` is available (counting ONLY rendered `core/codemode` `entries[].line` and
//    exact `packages/core/src/mcp/instructions.ts` formatting). Also falls back to inline
//    `session_message.data.content` when `session_part` has 0 rows (older v2 sessions).
// 6. Remote servers page `/api/session/:id/message?limit=20&order=desc` (stopping at latest
//    completed compaction) to stay well under `MAX_HTTP_TEXT_BYTES` (16 MB), stripping inline
//    base64 after recording decoded byte lengths.

// Shared step-reconciler source string so `DB_SCRIPT` (bun:sqlite) and `aggregateFromApi` (remote HTTP)
// execute the EXACT same accounting algorithm!
const DB_SCRIPT = [
    'const { Database } = require("bun:sqlite");',
    'const { existsSync } = require("node:fs");',
    'const { join, basename } = require("node:path");',
    'const sid = process.env.OPENCODE_CTX_SID || "";',
    'if (!sid) { console.log(JSON.stringify({ ok: false, reason: "missing sid" })); process.exit(0); }',
    'const home = process.env.USERPROFILE || process.env.HOME || "";',
    'const xdg = process.env.XDG_DATA_HOME || (home ? join(home, ".local", "share") : "");',
    'const candidates = [process.env.OPENCODE_DB, xdg ? join(xdg, "opencode", "opencode.db") : "", xdg ? join(xdg, "opencode", "opencode-dev.db") : "", xdg ? join(xdg, "opencode", "opencode-local.db") : ""].filter(Boolean);',
    'let db = null, chosen = "";',
    'for (const p of candidates) {',
    '  if (!existsSync(p)) continue;',
    '  try {',
    '    const d = new Database(p, { readonly: true });',
    '    d.exec("PRAGMA busy_timeout = 500;");',
    '    if (d.query("SELECT id FROM session_v2 WHERE id = ? LIMIT 1").get(sid)) { db = d; chosen = basename(p); break; }',
    '    d.close();',
    '  } catch {}',
    '}',
    'if (!db) { console.log(JSON.stringify({ ok: false, reason: "session not in local db" })); process.exit(0); }',
    'function imgDims(buf) {',
    '  if (!buf || buf.length < 24) return null;',
    '  const u = new Uint8Array(buf.buffer || buf, buf.byteOffset || 0, Math.min(buf.byteLength || buf.length, 4096));',
    '  if (u[0]===0x89&&u[1]===0x50&&u[2]===0x4e&&u[3]===0x47) { const w=(u[16]<<24)|(u[17]<<16)|(u[18]<<8)|u[19], h=(u[20]<<24)|(u[21]<<16)|(u[22]<<8)|u[23]; if (w>0&&h>0) return [w,h]; }',
    '  if (u[0]===0x47&&u[1]===0x49&&u[2]===0x46) return [u[6]|(u[7]<<8), u[8]|(u[9]<<8)];',
    '  if (u[0]===0x52&&u[1]===0x49&&u[8]===0x57&&u[9]===0x45) {',
    '    const tag = String.fromCharCode(u[12],u[13],u[14],u[15]);',
    '    if (tag==="VP8X"&&u.length>=30) return [1+(u[24]|(u[25]<<8)|(u[26]<<16)), 1+(u[27]|(u[28]<<8)|(u[29]<<16))];',
    '    if (tag==="VP8 "&&u.length>=30) return [(u[26]|(u[27]<<8))&0x3fff, (u[28]|(u[29]<<8))&0x3fff];',
    '  }',
    '  if (u[0]===0xff&&u[1]===0xd8) {',
    '    let i = 2;',
    '    while (i + 9 < u.length) {',
    '      if (u[i] !== 0xff) { i++; continue; }',
    '      const m = u[i+1];',
    '      if (m===0xc0||m===0xc1||m===0xc2) return [(u[i+7]<<8)|u[i+8], (u[i+5]<<8)|u[i+6]];',
    '      const len = (u[i+2]<<8)|u[i+3]; if (len < 2) break; i += 2 + len;',
    '    }',
    '  }',
    '  return null;',
    '}',
    'const lastAsstRow = db.query("SELECT data FROM session_message WHERE session_id = ? AND type = \'assistant\' AND json_extract(data, \'$.tokens\') IS NOT NULL ORDER BY seq DESC LIMIT 1").get(sid);',
    'const lastModel = lastAsstRow ? (() => { try { const mm = JSON.parse(lastAsstRow.data).model; return mm ? (mm.providerID||"") + "/" + (mm.id||"") : ""; } catch { return ""; } })() : "";',
    'const compRows = db.query("SELECT seq, data FROM session_message WHERE session_id = ? AND type = \'compaction\' AND json_extract(data, \'$.status\') = \'completed\' ORDER BY seq ASC").all(sid);',
    'let startSeq = 0, skippedNativeSeq = 0;',
    'for (let ci = compRows.length - 1; ci >= 0; ci--) { const cd = JSON.parse(compRows[ci].data); if (cd.native && cd.native.messages !== undefined) { const cm = cd.model ? (cd.model.providerID||"") + "/" + (cd.model.id||"") : ""; if (lastModel && cm && cm !== lastModel) { if (!skippedNativeSeq) skippedNativeSeq = compRows[ci].seq; continue; } } startSeq = compRows[ci].seq; break; }',
    'const CATS = ["compaction","codemode","files","shell","agents","media","skills","agents_global","agents_local","mcp","cm_catalog","baseline","reasoning","chat","notices"];',
    'const bucketEst = {}, bucketCnt = {}, bucketItems = {};',
    'for (const k of CATS) { bucketEst[k] = 0; bucketCnt[k] = 0; bucketItems[k] = []; }',
    'const baseItems = []; let baseChars = 0, baseRendered = false, skillIndexCount = 0, skillLoadedCount = 0, mcpUpdateCount = 0, cmUpdateCount = 0;',
    'function isGlobalAgentsPath(p) { const n = String(p||"").replace(/\\\\/g, "/").toLowerCase(); if (n.includes("/temp/") || n.includes("/worktrees/")) return false; return n.includes("/.config/opencode/") || n.includes("/.claude/") || n.includes("/.opencode/agents") || n.includes("/appdata/roaming/opencode/") || n.includes("/appdata/roaming/rune-opencode/") || (home && n.startsWith(home.replace(/\\\\/g,"/").toLowerCase() + "/.")); }',
    'try {',
    '  const ist = db.query("SELECT initial_values FROM instruction_state WHERE session_id = ?").get(sid);',
    '  if (ist && ist.initial_values) {',
    '    baseRendered = true;',
    '    const iv = JSON.parse(ist.initial_values);',
    '    const getBlob = db.query("SELECT value FROM instruction_blob WHERE hash = ?");',
    '    for (const [k, hash] of Object.entries(iv)) {',
    '      if (typeof hash !== "string") continue;',
    '      const b = getBlob.get(hash); if (!b) continue;',
    '      const v = JSON.parse(b.value);',
    '      if (k === "core/codemode" && v && Array.isArray(v.namespaces)) {',
    '        let ch = 0, shown = 0, totalTools = 0;',
    '        for (const ns of v.namespaces) {',
    '          let nch = (ns.name||"").length + 34 + (ns.description||"").length;',
    '          const tcnt = Array.isArray(ns.tools) ? ns.tools.length : (ns.count || 0); totalTools += tcnt;',
    '          const entries = Array.isArray(ns.entries) ? ns.entries : []; shown += entries.length;',
    '          for (const e of entries) nch += (e.line||"").length + 1;',
    '          ch += nch; const nt = Math.round(nch/3.5);',
    '          if (nt >= 20) bucketItems.cm_catalog.push({ id: "cmcat-" + ns.name, label: ns.name, detail: entries.length + " shown", tokens: nt, cat: "cm_catalog", ref: { k: "cm", n: ns.name } });',
    '        }',
    '        ch += shown < totalTools ? 998 : 311; baseChars += ch; const ct = Math.round(ch/3.5);',
    '        bucketEst.cm_catalog += ct; bucketCnt.cm_catalog += v.namespaces.length;',
    '        baseItems.push({ id: "base-cm", label: "CM catalog", detail: shown + "/" + totalTools + " tools", tokens: ct, cat: "cm_catalog" });',
    '      } else if (k === "core/codemode-agents" && typeof v === "string") {',
    '        baseChars += v.length; const ct = Math.round(v.length/3.5);',
    '        bucketEst.cm_catalog += ct; bucketCnt.cm_catalog += 1;',
    '        bucketItems.cm_catalog.push({ id: "cmcat-agents", label: "agent()/llm() guide", tokens: ct, cat: "cm_catalog", ref: { k: "inst", key: "core/codemode-agents" } });',
    '      } else if (k === "core/skill-guidance" && Array.isArray(v)) {',
    '        let ch = 433; skillIndexCount = v.length;',
    '        for (const sk of v) {',
    '          const sch = (sk.id||"").length + (sk.name||"").length + (sk.description||"").length + 85; ch += sch;',
    '          bucketItems.skills.push({ id: "skidx-" + (sk.id||sk.name), label: sk.id || sk.name || "skill", tokens: Math.max(1, Math.round(sch/3.5)), cat: "skills", ref: { k: "sk", id: sk.id || sk.name } });',
    '        }',
    '        baseChars += ch; const st = Math.round(ch/3.5);',
    '        bucketEst.skills += st; bucketCnt.skills += v.length;',
    '        baseItems.push({ id: "base-skills", label: "Skills index (" + v.length + ")", detail: "descriptions", tokens: st, cat: "skills" });',
    '      } else if (k === "core/instructions" && Array.isArray(v)) {',
    '        v.forEach((x, idx) => {',
    '          const rawP = String(x.path||"AGENTS.md");',
    '          const ch = rawP.length + (x.content||"").length + 32; baseChars += ch; const itok = Math.round(ch/3.5);',
    '          const parts = rawP.replace(/\\\\/g, "/").split("/").filter(Boolean);',
    '          const sp = parts.length >= 2 ? parts.slice(-2).join("/") : (parts[0] || "AGENTS.md");',
    '          const isGlob = isGlobalAgentsPath(rawP);',
    '          const bKey = isGlob ? "agents_global" : "agents_local";',
    '          bucketEst[bKey] += itok; bucketCnt[bKey] += 1;',
    '          bucketItems[bKey].push({ id: bKey + "-" + idx, label: sp, tokens: itok, cat: bKey, ref: { k: "ag", idx } });',
    '          baseItems.push({ id: "base-inst-" + idx, label: sp, detail: isGlob ? "global" : "dir-scoped", tokens: itok, cat: bKey });',
    '        });',
    '      } else if (k === "core/mcp-guidance" && Array.isArray(v)) {',
    '        let ch = 38; const names = [];',
    '        for (const x of v) {',
    '          const lines = String(x.instructions||"").split("\\n");',
    '          const mch = 21 + (x.server||"").length + (x.codemode !== false ? 66 + JSON.stringify(x.server||"").length : 0) + lines.reduce((a,l)=>a+l.length+5,0) + 12;',
    '          ch += mch; const mt = Math.max(1, Math.round(mch/3.5));',
    '          if (x.server) names.push(x.server);',
    '          bucketItems.mcp.push({ id: "mcp-" + (x.server||"srv"), label: x.server || "mcp server", tokens: mt, cat: "mcp", ref: { k: "mcp", s: x.server } });',
    '        }',
    '        baseChars += ch; const mtt = Math.round(ch/3.5);',
    '        bucketEst.mcp += mtt; bucketCnt.mcp += v.length;',
    '        baseItems.push({ id: "base-mcp", label: "MCP (" + v.length + ")", detail: names.slice(0,4).join(", "), tokens: mtt, cat: "mcp" });',
    '      } else if (k === "core/reference-guidance" && Array.isArray(v)) {',
    '        let ch = 132;',
    '        for (const x of v) { const rch = (x.name||"").length + (x.path||"").length + (x.description||"").length + 97; ch += rch; bucketItems.baseline.push({ id: "ref-" + (x.name||"r"), label: x.name || "reference", tokens: Math.round(rch/3.5), cat: "baseline", ref: { k: "ref", n: x.name } }); }',
    '        baseChars += ch; const rt = Math.round(ch/3.5); bucketEst.baseline += rt; bucketCnt.baseline += v.length;',
    '        baseItems.push({ id: "base-ref", label: "References (" + v.length + ")", detail: "workspace refs", tokens: rt, cat: "baseline" });',
    '      } else if (typeof v === "string" || (k.startsWith("api/") && v != null)) {',
    '        const vs = typeof v === "string" ? v : (typeof v.value === "string" ? v.value : JSON.stringify(v));',
    '        const wrap = k === "core/environment" ? 74 : k === "core/date" ? 14 : 6;',
    '        const vlen = vs.length + wrap; baseChars += vlen; const st = Math.round(vlen/3.5);',
    '        if (st > 0) { bucketEst.baseline += st; bucketCnt.baseline += 1; }',
    '        if (vs.length >= 40) bucketItems.baseline.push({ id: "base-" + k, label: k.replace(/^(core|api)\\//, ""), tokens: st, cat: "baseline", ref: { k: "inst", key: k } });',
    '      }',
    '    }',
    '  }',
    '  // Note: instruction_entry rows are already registered as api/<key> inside initial_values or mid-session system messages (no double-count!).',
    '} catch {}',
    'const msgs = db.query("SELECT id, seq, type, data FROM session_message WHERE session_id = ? AND seq >= ? ORDER BY seq ASC").all(sid, startSeq);',
    'const activeIds = new Set(msgs.map(m => m.id));',
    'const partsByMsg = new Map();',
    'try {',
    '  for (const p of db.query("SELECT message_id, ordinal, type, data FROM session_part WHERE session_id = ? ORDER BY message_id, ordinal").all(sid)) {',
    '    if (!activeIds.has(p.message_id)) continue;',
    '    let arr = partsByMsg.get(p.message_id); if (!arr) { arr = []; partsByMsg.set(p.message_id, arr); }',
    '    arr.push(JSON.parse(p.data));',
    '  }',
    '} catch {}',
    'let blobCount = 0, blobBytes = 0, dimsKnown = 0; const sampleDims = [], mimes = new Set();',
    'try {',
    '  for (const r of db.query("SELECT r.message_id, b.mime, b.bytes, b.width, b.height, substr(b.data, 1, 2048) as head FROM blob_ref r JOIN blob b ON b.hash = r.hash WHERE r.session_id = ?").all(sid)) {',
    '    if (r.message_id && !activeIds.has(r.message_id)) continue;',
    '    blobCount++; blobBytes += r.bytes || 0;',
    '    if (r.mime) mimes.add(String(r.mime).replace(/^image\\//, ""));',
    '    let w = r.width, h = r.height;',
    '    if ((!w || !h) && r.head) { const dm = imgDims(r.head); if (dm) { w = dm[0]; h = dm[1]; } }',
    '    if (w && h) { dimsKnown++; if (sampleDims.length < 4) sampleDims.push(w + "x" + h); }',
    '  }',
    '} catch {}',
    'const baseEstTok = Math.round(baseChars / 3.5);',
    'let codeInTok = 0, codeOutTok = 0, execPureCount = 0, execMixedCount = 0;',
    'let reasoningNativeBytes = 0, reasoningDroppedOnTurn = false;',
    'let msgMediaCount = 0, msgMediaBytes = 0, mediaMeasuredTok = 0, mediaMeasuredCount = 0;',
    'const steps = [], calls = [];',
    'let pendOut = [], pendIn = [], pendRsnItems = [], pendImgs = 0, pendHasPdf = false, pendImgLabel = "", pendImgMid = "";',
    'let prevPrompt = null, prevOutTok = 0, prevRsnTok = 0, prevModel = "", prevWasUser = false, afterCompactFlag = compRows.length > 0;',
    'let lastUsage = null, execSeq = 0, totIn = 0, totCr = 0, totCw = 0, cacheMisses = 0;',
    'let calChars = 0, calToks = 0, turnRsnLive = 0, rsnSeq = 0;',
    'function shortPath(p) { if (!p) return ""; const s = String(p).replace(/\\\\/g, "/").split("/").filter(Boolean); return s.length >= 2 ? s.slice(-2).join("/") : String(p); }',
    'function dist(list, total) {',
    '  if (list.length === 0 || total <= 0) return list.map(() => 0);',
    '  const wSum = list.reduce((a,x) => a + Math.max(1, x.chars), 0);',
    '  let used = 0; const res = list.map(x => { const v = Math.floor((Math.max(1, x.chars)/wSum)*total); used += v; return v; });',
    '  let rem = total - used;',
    '  for (let i = 0; i < res.length && rem > 0; i++) { res[i]++; rem--; }',
    '  return res;',
    '}',
    'function pruneReasoning(rm) { if (rm <= 0) return; let left = Math.min(rm, bucketEst.reasoning); bucketEst.reasoning = Math.max(0, bucketEst.reasoning - left); while (left > 0 && bucketItems.reasoning.length > 0) { const last = bucketItems.reasoning[bucketItems.reasoning.length - 1]; if (last.tokens <= left) { left -= last.tokens; bucketItems.reasoning.pop(); bucketCnt.reasoning = Math.max(0, bucketCnt.reasoning - 1); } else { last.tokens -= left; left = 0; } } }',
    'function scaleAllBuckets(ratio) { if (!Number.isFinite(ratio) || ratio <= 0) return; for (const c of CATS) { if (bucketEst[c] > 0) bucketEst[c] = Math.max(0, Math.round(bucketEst[c] * ratio)); for (const it of bucketItems[c]) it.tokens = Math.max(0, Math.round(it.tokens * ratio)); } codeInTok = Math.round(codeInTok * ratio); codeOutTok = Math.round(codeOutTok * ratio); mediaMeasuredTok = Math.round(mediaMeasuredTok * ratio); }',
    'function commitPending(delta, isFirst, afterUser, modelSwitched, stepIndex, newPrompt) {',
    '  const outEst = pendOut.reduce((a,x) => a + x.est, 0);',
    '  const inEst = pendIn.reduce((a,x) => a + x.est, 0);',
    '  const inChars = pendIn.reduce((a,x) => a + x.chars, 0);',
    '  let outAlloc = pendOut.map(x => x.est);',
    '  let inAlloc = pendIn.map(x => x.est);',
    '  let rsnAdd = 0, imgAdd = 0;',
    '  if (isFirst || delta === null) {',
    '    rsnAdd = pendRsnItems.reduce((a,x) => a + x.est, 0);',
    '  } else if (modelSwitched) {',
    '    // Cross-model switch strips encrypted providerMetadata reasoning (to-llm-message.ts:156-185) and changes tokenizer!',
    '    if (bucketEst.reasoning > 0) { bucketEst.reasoning = 0; bucketCnt.reasoning = 0; bucketItems.reasoning.length = 0; }',
    '    turnRsnLive = 0; rsnAdd = 0;',
    '    const curSum = CATS.reduce((a, c) => a + bucketEst[c], 0);',
    '    const targetPrior = Math.max(0, (newPrompt || 0) - outEst - inEst);',
    '    if (curSum >= 1000 && targetPrior >= 1000) {',
    '      const r = targetPrior / curSum;',
    '      if (r >= 0.45 && r <= 2.2) scaleAllBuckets(r);',
    '    }',
    '  } else if (delta < 0) {',
    '    // Provider shrank context (typically dropped prior turn thinking signatures across a user turn!).',
    '    const drop = -delta;',
    '    if (afterUser && turnRsnLive > 0) {',
    '      reasoningDroppedOnTurn = true;',
    '      const rem = Math.min(bucketEst.reasoning, turnRsnLive, drop + prevOutTok + inEst);',
    '      pruneReasoning(rem);',
    '      turnRsnLive = 0;',
    '    }',
    '    else if (bucketEst.media > 0 && drop >= 800) { let ml = Math.min(bucketEst.media, drop + prevOutTok + inEst); bucketEst.media = Math.max(0, bucketEst.media - ml); while (ml > 0 && bucketItems.media.length > 0) { const old = bucketItems.media[0]; if (old.tokens <= ml) { ml -= old.tokens; bucketItems.media.shift(); } else { old.tokens -= ml; ml = 0; } } }',
    '    if (prevOutTok > 0 && pendOut.length > 0) outAlloc = dist(pendOut, prevOutTok);',
    '  } else {',
    '    // Exact provider delta >= 0! Use exact prevOutTok & prevRsnTok before fitting inputs.',
    '    const outTarget = prevOutTok > 0 && pendOut.length > 0 ? prevOutTok : outEst;',
    '    const usedOut = Math.min(outTarget, delta);',
    '    if (pendOut.length > 0) outAlloc = dist(pendOut, usedOut);',
    '    const remAfterOut = Math.max(0, delta - usedOut);',
    '    const rsnTarget = prevRsnTok > 0 ? prevRsnTok : pendRsnItems.reduce((a,x) => a + x.est, 0);',
    '    const avgCpt = calToks >= 2000 ? Math.max(1.8, Math.min(4.5, calChars / calToks)) : 3.1;',
    '    const inEstCal = inChars > 0 ? Math.round(inChars / avgCpt) : 0;',
    '    if (pendImgs === 0) {',
    '      if (rsnTarget > 0) {',
    '        // Check whether reasoning was actually replayed in prompt[i] (or dropped on new user turn).',
    '        const gapWithoutRsn = remAfterOut - inEstCal;',
    '        if (afterUser && gapWithoutRsn < rsnTarget * 0.35) {',
    '          reasoningDroppedOnTurn = true; rsnAdd = 0;',
    '          if (gapWithoutRsn < -200 && turnRsnLive > 0) { const rm = Math.min(bucketEst.reasoning, turnRsnLive, -gapWithoutRsn); pruneReasoning(rm); }',
    '          turnRsnLive = 0;',
    '        } else {',
    '          rsnAdd = Math.min(rsnTarget, Math.max(0, remAfterOut - Math.round(inChars / 6.5)));',
    '        }',
    '      }',
    '      if (afterUser && turnRsnLive > 0 && remAfterOut < inEstCal - 200) { const rm = Math.min(bucketEst.reasoning, turnRsnLive, inEstCal - remAfterOut); pruneReasoning(rm); reasoningDroppedOnTurn = true; turnRsnLive = 0; }',
    '      if (afterUser) turnRsnLive = 0;',
    '      const inBudget = Math.max(0, remAfterOut - rsnAdd);',
    '      if (pendIn.length > 0 && inChars > 0 && inBudget > 0) {',
    '        const cpt = inChars / inBudget;',
    '        if (cpt >= 0.9 && cpt <= 7.5) {',
    '          inAlloc = dist(pendIn, inBudget);',
    '          if (inChars >= 400 && cpt >= 1.5 && cpt <= 5.0) { calChars += inChars; calToks += inBudget; }',
    '        }',
    '      } else if (pendIn.length === 0 && rsnTarget > 0 && remAfterOut > rsnAdd && remAfterOut <= rsnTarget * 1.15) {',
    '        rsnAdd = remAfterOut;',
    '      }',
    '    } else {',
    '      // Step carries inline image/PDF payloads: measure exact image tokens when residual is plausible!',
    '      if (rsnTarget > 0 && (!afterUser || remAfterOut > rsnTarget + inEstCal + pendImgs * 180)) {',
    '        rsnAdd = Math.min(rsnTarget, Math.max(0, remAfterOut - inEstCal));',
    '      }',
    '      const remForInAndImg = Math.max(0, remAfterOut - rsnAdd);',
    '      const textUse = Math.min(remForInAndImg, inEstCal);',
    '      if (pendIn.length > 0) inAlloc = dist(pendIn, textUse);',
    '      const imgCand = remForInAndImg - textUse;',
    '      const perImg = imgCand / pendImgs;',
    '      const maxPer = pendHasPdf ? 60000 : 8000; if (perImg >= 120 && perImg <= maxPer && textUse <= Math.max(4200, imgCand * 3.5)) {',
    '        imgAdd = imgCand; mediaMeasuredTok += imgAdd; mediaMeasuredCount += pendImgs;',
    '      }',
    '    }',
    '  }',
    '  // Merge tool call input + output back onto the same call item for clean Ledger drilldowns.',
    '  const merged = new Map(); const stepItems = []; let stepSum = 0;',
    '  const record = (entry, tok, isOut) => {',
    '    if (tok <= 0) return;',
    '    bucketEst[entry.cat] += tok; stepSum += tok;',
    '    if (entry.isCm) { if (isOut) codeInTok += tok; else codeOutTok += tok; }',
    '    let m = merged.get(entry.gid);',
    '    if (!m) { m = { id: entry.gid, cat: entry.cat, label: entry.label, tokens: 0, inTok: 0, outTok: 0, stepIdx: stepIndex, ref: entry.ref || null }; merged.set(entry.gid, m); }',
    '    m.tokens += tok; if (isOut) m.inTok += tok; else m.outTok += tok;',
    '  };',
    '  for (let i = 0; i < pendOut.length; i++) record(pendOut[i], outAlloc[i], true);',
    '  for (let i = 0; i < pendIn.length; i++) record(pendIn[i], inAlloc[i], false);',
    '  for (const m of merged.values()) {',
    '    bucketCnt[m.cat] += 1;',
    '    if (m.cat === "codemode" && m.inTok + m.outTok > 0 && !m.detailFixed) {',
    '      const op = Math.round((m.outTok / (m.inTok + m.outTok)) * 100);',
    '      m.detail = (m.detail ? m.detail + " · " : "") + op + "% out";',
    '    }',
    '    bucketItems[m.cat].push(m); calls.push(m); stepItems.push(m);',
    '  }',
    '  if (rsnAdd > 0) {',
    '    bucketEst.reasoning += rsnAdd; bucketCnt.reasoning += Math.max(1, pendRsnItems.length); turnRsnLive += rsnAdd;',
    '    rsnSeq++; const firstRsn = pendRsnItems.find(x => x.snip) || pendRsnItems[0]; const rLbl = firstRsn && firstRsn.snip ? firstRsn.snip : "Encrypted thinking"; const ri = { id: "rsn-" + rsnSeq, cat: "reasoning", label: rLbl, tokens: rsnAdd, inTok: 0, outTok: rsnAdd, stepIdx: stepIndex, ref: firstRsn && firstRsn.msgId ? { k: "rsn", mid: firstRsn.msgId } : null };',
    '    bucketItems.reasoning.push(ri); stepItems.push(ri); stepSum += rsnAdd;',
    '  }',
    '  if (imgAdd > 0) {',
    '    bucketEst.media += imgAdd; bucketCnt.media += pendImgs; stepSum += imgAdd;',
    '    const per = Math.round(imgAdd / pendImgs);',
    '    const mi = { id: "img-s-" + stepIndex, cat: "media", label: pendImgLabel || (pendImgs + (pendImgs === 1 ? " image" : " images")), detail: "~" + per + " tok/img", tokens: imgAdd, inTok: 0, outTok: imgAdd, stepIdx: stepIndex, ref: pendImgMid ? { k: "img", mid: pendImgMid, idx: 0, name: pendImgLabel || "" } : null };',
    '    bucketItems.media.push(mi); calls.push(mi); stepItems.push(mi);',
    '  }',
    '  pendOut = []; pendIn = []; pendRsnItems = []; pendImgs = 0; pendHasPdf = false; pendImgLabel = ""; pendImgMid = "";',
    '  return { stepItems, stepSum };',
    '}',
    'function truncOut(v) { if (v.length <= 1250) return v; let end = 0, k = 0; for (const c of v) { if (k === 1250) break; end += c.length; k++; } return end === v.length ? v : v.slice(0, end) + "\\n[truncated]"; }',
    'function serToolOut(arr) { return (Array.isArray(arr) ? arr : []).map(it => it.type === "text" ? (it.text||"") : ("[Attached " + (it.mime||"media") + (it.name ? ": " + it.name : "") + "]")).join("\\n"); }',
    'function recentMsgText(r, d, ps) {',
    '  if (r.type === "user") { const sk = (Array.isArray(d.skills) ? d.skills : []).filter(s => s.text !== undefined).map(s => "[Skill activated: " + s.name + "]\\n" + s.text); const fl = (Array.isArray(d.files) ? d.files : []).map(f => "[Attached " + f.mime + ": " + (f.name || (f.source && f.source.type === "uri" ? f.source.uri : "inline attachment")) + "]"); return [...sk, "[User]: " + (d.text||""), ...fl].join("\\n"); }',
    '  if (r.type === "location-switched") return "[User]: The working directory has been changed to " + ((d.location && d.location.directory) || "") + ".";',
    '  if (r.type === "assistant") { const list = ps && ps.length ? ps : (Array.isArray(d.content) ? d.content : []); const out = []; for (const p of list) { if (p.type === "text") out.push("[Assistant]: " + (p.text||"")); else if (p.type === "tool") { const st = p.state || {}; const inp = typeof st.input === "string" ? st.input : JSON.stringify(st.input); out.push("[Assistant tool call]: " + p.name + "(" + inp + ")"); if (st.status === "completed") out.push("[Tool result]: " + truncOut(serToolOut(st.content))); else if (st.status === "error") out.push("[Tool error]: " + ((st.error && st.error.message) || "")); } } return out.join("\\n"); }',
    '  if (r.type === "synthetic") return "[Synthetic context]: " + (d.text||"");',
    '  if (r.type === "skill") return "[Skill activated: " + (d.name||"skill") + "]\\n" + (d.text||"");',
    '  if (r.type === "shell" && !(d.metadata && d.metadata.background === true)) return "[Shell]: " + (d.command||"") + "\\n" + truncOut((d.output && d.output.output) || "");',
    '  return "";',
    '}',
    'function recentMsgLabel(r, d, ps) {',
    '  if (r.type === "user") { const pv = String(d.text||"").replace(/\\s+/g," ").trim().slice(0, 38); return pv ? "Kept user: " + pv : "Kept user message"; }',
    '  if (r.type === "assistant") { const list = ps && ps.length ? ps : (Array.isArray(d.content) ? d.content : []); const t = list.find(p => p.type === "tool"); if (t) { const st = t.state || {}; const tc = st.metadata && Array.isArray(st.metadata.toolCalls) ? st.metadata.toolCalls : []; const p0 = tc.find(x => x.input && x.input.path); if (p0) return "Kept: " + shortPath(p0.input.path); return "Kept: " + (t.name || "tool"); } const tx = list.find(p => p.type === "text" && p.text); if (tx) return "Kept reply: " + tx.text.replace(/\\s+/g," ").trim().slice(0, 34); return "Kept assistant turn"; }',
    '  if (r.type === "skill") return "Kept skill: " + (d.name || "skill");',
    '  if (r.type === "shell") return "Kept shell: " + String(d.command||"").replace(/\\s+/g," ").trim().slice(0, 34);',
    '  if (r.type === "synthetic") { const src = d.metadata && d.metadata.source; return src ? "Kept " + src + " result" : "Kept notice"; }',
    '  return "Kept " + r.type;',
    '}',
    "function routeSystemUpdate(rawTxt, meta, desc, mid) {",
    "  if (!rawTxt) return;",
    "  const srcs = meta && Array.isArray(meta.instructionSources) ? meta.instructionSources : [];",
    "  const mRef = { k: \"msg\", mid };",
    "  const pats = [",
    "    { cat: \"cm_catalog\", re: /(?:The Code Mode tool catalog has changed|Code Mode tools are no longer available)/ },",
    "    { cat: \"mcp\", re: /(?:New MCP server instructions|The following MCP server instructions|The available MCP server instructions have changed|Instructions for the following MCP servers are no longer available|MCP server instructions (?:have changed|are no longer available))/ },",
    "    { cat: \"skills\", re: /(?:New skills are available in addition to those previously listed|The following skills (?:are|have changed)|The following skill IDs are no longer available|The available skills have changed|Skill guidance is no longer available|<available_skills>)/ },",
    "    { cat: \"agents_local\", re: /(?:New instructions apply from:|The instructions changed:|Previously loaded instructions no longer apply\\.|The instructions from )/ },",
    "    { cat: \"baseline\", re: /(?:Today's date is |The environment has changed|<env>|The available references have changed|Instructions for api\\/)/ },",
    "  ];",
    "  const hits = [];",
    "  for (const pt of pats) {",
    "    const mm = rawTxt.match(pt.re);",
    "    if (mm && typeof mm.index === \"number\") hits.push({ cat: pt.cat, idx: mm.index });",
    "  }",
    "  hits.sort((a, b) => a.idx - b.idx);",
    "  const pushSpan = (c, seg) => {",
    "    const len = seg.length;",
    "    if (len <= 0) return;",
    "    if (c === \"cm_catalog\") { cmUpdateCount++; pendIn.push({ gid: nextGid(\"cm_catalog\"), cat: \"cm_catalog\", label: \"Catalog update #\" + cmUpdateCount, chars: len, est: Math.max(1, Math.round(len / 3.5)), ref: mRef }); return; }",
    "    if (c === \"mcp\") { mcpUpdateCount++; pendIn.push({ gid: nextGid(\"mcp\"), cat: \"mcp\", label: \"MCP update #\" + mcpUpdateCount, chars: len, est: Math.max(1, Math.round(len / 3.5)), ref: mRef }); return; }",
    "    if (c === \"skills\") { pendIn.push({ gid: nextGid(\"skills\"), cat: \"skills\", label: \"Skills index update\", chars: len, est: Math.max(1, Math.round(len / 3.5)), ref: mRef }); return; }",
    "    if (c === \"agents_local\") {",
    "      // Prefer newly added/changed path over removed path (\"The instructions from X no longer apply\")",
    "      const pm = seg.match(/(?:New instructions apply from:|The instructions changed:)\\s*([^\\r\\n:]+?)(?:\\r?\\n|$)/) || seg.match(/Instructions from:\\s*([^\\r\\n]+)/) || seg.match(/The instructions from ([^\\s:]+)/);",
    "      const pstr = pm ? pm[1].trim() : \"\";",
    "      const bk = pstr && isGlobalAgentsPath(pstr) ? \"agents_global\" : \"agents_local\";",
    "      pendIn.push({ gid: nextGid(bk), cat: bk, label: pstr ? shortPath(pstr) + \" update\" : \"AGENTS.md update\", chars: len, est: Math.max(1, Math.round(len / 3.5)), ref: mRef });",
    "      return;",
    "    }",
    "    const fl = seg.split(/\\r?\\n/).map(s => s.trim()).find(Boolean) || desc || \"System notice\";",
    "    pendIn.push({ gid: nextGid(\"baseline\"), cat: \"baseline\", label: fl.slice(0, 48), chars: len, est: Math.max(1, Math.round(len / 3.5)), ref: mRef });",
    "  };",
    "  if (hits.length >= 1) {",
    "    if (hits[0].idx > 4) pushSpan(\"baseline\", rawTxt.slice(0, hits[0].idx));",
    "    for (let i = 0; i < hits.length; i++) {",
    "      const start = hits[i].idx;",
    "      const end = i + 1 < hits.length ? hits[i + 1].idx : rawTxt.length;",
    "      pushSpan(hits[i].cat, rawTxt.slice(start, end));",
    "    }",
    "    return;",
    "  }",
    "  const has = (k) => srcs.includes(k) || desc.includes(k);",
    "  if (has(\"core/mcp-guidance\") && !has(\"core/codemode\")) pushSpan(\"mcp\", rawTxt);",
    "  else if (has(\"core/codemode\")) pushSpan(\"cm_catalog\", rawTxt);",
    "  else if (has(\"core/skill-guidance\")) pushSpan(\"skills\", rawTxt);",
    "  else if (has(\"core/instructions\")) pushSpan(\"agents_local\", rawTxt);",
    "  else pushSpan(\"baseline\", rawTxt);",
    "}",
    "function routeSynthetic(rawTxt, meta, desc, mid) {",
    "  const ch = rawTxt.length;",
    "  if (ch <= 0) return;",
    "  const mRef = { k: \"msg\", mid };",
    "  // Lazy-loaded directory AGENTS.md (packages/core/src/session/instructions.ts:75-80)",
    "  const ipaths = meta && meta.instruction && Array.isArray(meta.instruction.paths) ? meta.instruction.paths : null;",
    "  if (ipaths && ipaths.length > 0) {",
    "    const p0 = String(ipaths[0] || \"\");",
    "    const bk = isGlobalAgentsPath(p0) ? \"agents_global\" : \"agents_local\";",
    "    const lbl = ipaths.length > 1 ? shortPath(p0) + \" +\" + (ipaths.length - 1) : shortPath(p0);",
    "    pendIn.push({ gid: nextGid(bk), cat: bk, label: lbl || \"AGENTS.md\", chars: ch, est: Math.max(1, Math.round(ch / 3.5)), ref: mRef });",
    "    return;",
    "  }",
    "  const src = String((meta && meta.source) || \"\").toLowerCase();",
    "  const fl = rawTxt.split(/\\r?\\n/).map(s => s.replace(/^<[^>]+>\\s*/, \"\").trim()).find(Boolean) || \"\";",
    "  if (src === \"subagent\" || /<background-result[^>]+kind=\"subagent\"/.test(rawTxt)) {",
    "    const lbl = (meta && meta.title) || desc || (meta && meta.agent ? \"Subagent: \" + meta.agent : \"Subagent result\");",
    "    pendIn.push({ gid: nextGid(\"agents\"), cat: \"agents\", label: String(lbl).slice(0, 48), chars: ch, est: Math.max(1, Math.round(ch / 3.2)), ref: mRef });",
    "  } else if (src === \"codemode\" || /<background-result[^>]+kind=\"codemode\"/.test(rawTxt)) {",
    "    pendIn.push({ gid: nextGid(\"codemode\"), cat: \"codemode\", label: desc || \"Background script result\", chars: ch, est: Math.max(1, Math.round(ch / 3.1)), ref: mRef });",
    "  } else if (src === \"shell\" || /<background-result[^>]+kind=\"shell\"/.test(rawTxt)) {",
    "    pendIn.push({ gid: nextGid(\"shell\"), cat: \"shell\", label: desc || \"Background shell result\", chars: ch, est: Math.max(1, Math.round(ch / 3.1)), ref: mRef });",
    "  } else if (src === \"console.watch\") {",
    "    pendIn.push({ gid: nextGid(\"notices\"), cat: \"notices\", label: (desc || fl || \"Watch update\").slice(0, 48), chars: ch, est: Math.max(1, Math.round(ch / 3.2)), ref: mRef });",
    "  } else {",
    "    pendIn.push({ gid: nextGid(\"notices\"), cat: \"notices\", label: (desc || fl || \"Session notice\").slice(0, 48), chars: ch, est: Math.max(1, Math.round(ch / 3.5)), ref: mRef });",
    "  }",
    "}",
    'let gidSeq = 0; const nextGid = (c) => c + "-" + (++gidSeq);',
    'for (const m of msgs) {',
    '  const d = JSON.parse(m.data);',
    '  if (m.type === "user") {',
    '    prevWasUser = true;',
    '    for (const sk of (Array.isArray(d.skills) ? d.skills : [])) {',
    '      if (typeof sk.text === "string" && sk.text.length > 0) { skillLoadedCount++; pendIn.push({ gid: nextGid("skills"), cat: "skills", label: sk.name || sk.id || "skill", chars: sk.text.length, est: Math.round(sk.text.length / 3.8), ref: { k: "uskill", mid: m.id, name: sk.name || "" } }); }',
    '    }',
    '    const txt = String(d.text || ""); const pv = txt.replace(/\\s+/g, " ").trim().slice(0, 38);',
    '    if (txt.length > 0) pendIn.push({ gid: nextGid("chat"), cat: "chat", label: pv || "User message", chars: txt.length, est: Math.round(txt.length / 4.0), ref: { k: "msg", mid: m.id } });',
    '    for (const f of (Array.isArray(d.files) ? d.files : [])) {',
    '      if (f.mime === "text/plain" || f.mime === "application/x-directory") {',
    '        const dl = f.data ? Math.round(String(f.data).length * 0.75) : 0;',
    '        if (dl > 0) pendIn.push({ gid: nextGid("files"), cat: "files", label: shortPath(f.name || "attached file"), chars: dl, est: Math.round(dl / 3.1) });',
    '      } else if (/^(image\\/(png|jpeg|gif|webp)|application\\/pdf)$/.test(String(f.mime || ""))) { msgMediaCount++; if (f.mime === "application/pdf") pendHasPdf = true; const fd = f.data || (typeof f.uri === "string" && f.uri.startsWith("data:") ? f.uri.slice(f.uri.indexOf(",") + 1) : ""); msgMediaBytes += fd ? Math.round(String(fd).length * 0.75) : 0; pendImgs++; if (!pendImgMid) pendImgMid = m.id; if (!pendImgLabel && f.name) pendImgLabel = shortPath(f.name); }',
    '    }',
    '  } else if (m.type === "skill") {',
    '    skillLoadedCount++; const ch = String(d.text||"").length;',
    '    if (ch > 0) pendIn.push({ gid: nextGid("skills"), cat: "skills", label: d.name || d.skill || "skill", chars: ch, est: Math.round(ch / 3.8), ref: { k: "msg", mid: m.id } });',
    '  } else if (m.type === "system") {',
    '    if (!(skippedNativeSeq && m.seq < skippedNativeSeq)) routeSystemUpdate(String(d.text||""), d.metadata, String(d.description||""), m.id);',
    '  } else if (m.type === "synthetic") {',
    '    routeSynthetic(String(d.text||""), d.metadata, String(d.description||""), m.id);',
    '  } else if (m.type === "location-switched") {',
    '    const lt = "The working directory has been changed to " + ((d.location && d.location.directory) || "") + ".";',
    '    pendIn.push({ gid: nextGid("notices"), cat: "notices", label: "Directory changed", chars: lt.length, est: Math.max(1, Math.round(lt.length / 4.0)), ref: { k: "msg", mid: m.id } });',
    '  } else if (m.type === "model-switched") {',
    '    // Cross-model switches return [] in to-llm-message.ts:229-238; only same-model effort switches emit a tiny message.',
    '    if (d.previous && d.model && d.previous.providerID === d.model.providerID && d.previous.id === d.model.id && d.previous.variant !== d.model.variant) { pendIn.push({ gid: nextGid("notices"), cat: "notices", label: "Reasoning effort changed", chars: 60, est: 16, ref: { k: "msg", mid: m.id } }); }',
    '  } else if (m.type === "shell") {',
    '    if (!(d.metadata && d.metadata.background === true)) {',
    '      const outTxt = typeof d.output === "string" ? d.output : String((d.output && d.output.output) || "");',
    '      const ch = (d.command||"").length + outTxt.length + 72;',
    '      if (ch > 0) pendIn.push({ gid: nextGid("shell"), cat: "shell", label: String(d.command||"shell").slice(0,48), chars: ch, est: Math.round(ch / 3.1), ref: { k: "msg", mid: m.id } });',
    '    }',
    '  } else if (m.type === "compaction") {',
    '    if (d.status === "completed") {',
    '      if (d.native && d.native.messages !== undefined) {',
    '        const nch = JSON.stringify(d.native.messages).length;',
    '        pendIn.push({ gid: nextGid("compaction"), cat: "compaction", label: "Native provider checkpoint", chars: nch, est: Math.round(nch / 3.5), ref: { k: "comp_native", mid: m.id } });',
    '      } else {',
    '        const sumCh = String(d.summary||"").length + 220;',
    '        if (sumCh > 220) pendIn.push({ gid: nextGid("compaction"), cat: "compaction", label: "Checkpoint summary", chars: sumCh, est: Math.round(sumCh / 3.5), ref: { k: "comp_sum", mid: m.id } });',
    '        const keepID = d.metadata && d.metadata.keepID;',
    '        let rebuilt = false;',
    '        if (typeof keepID === "string" && keepID) {',
    '          const krow = db.query("SELECT seq FROM session_message WHERE session_id = ? AND id = ?").get(sid, keepID);',
    '          if (krow) {',
    '            rebuilt = true;',
    '            const kmsgs = db.query("SELECT id, seq, type, data FROM session_message WHERE session_id = ? AND seq >= ? AND seq < ? ORDER BY seq ASC").all(sid, krow.seq, m.seq);',
    '            const qParts = db.query("SELECT data FROM session_part WHERE message_id = ? ORDER BY ordinal");',
    '            for (const kr of kmsgs) {',
    '              const kd = JSON.parse(kr.data);',
    '              const kps = kr.type === "assistant" ? qParts.all(kr.id).map(x => JSON.parse(x.data)) : null;',
    '              const rtxt = recentMsgText(kr, kd, kps);',
    '              if (!rtxt) continue;',
    '              const ratio = kr.type === "assistant" && rtxt.includes("[Assistant tool call]:") ? 3.2 : kr.type === "synthetic" ? 3.1 : 3.6;',
    '              pendIn.push({ gid: nextGid("compaction"), cat: "compaction", label: recentMsgLabel(kr, kd, kps), chars: rtxt.length, est: Math.max(1, Math.round(rtxt.length / ratio)), ref: { k: "comp_kept", mid: kr.id } });',
    '            }',
    '          }',
    '        }',
    '        if (!rebuilt && d.metadata && typeof d.metadata.recent === "string" && d.metadata.recent.length > 0) {',
    '          const rc = d.metadata.recent.length;',
    '          pendIn.push({ gid: nextGid("compaction"), cat: "compaction", label: "Kept recent context", chars: rc, est: Math.round(rc / 3.4), ref: { k: "comp_recent", mid: m.id } });',
    '        }',
    '        if (d.metadata && Array.isArray(d.metadata.subagents) && d.metadata.subagents.length > 0) {',
    '          const sch = JSON.stringify(d.metadata.subagents).length + 32;',
    '          pendIn.push({ gid: nextGid("compaction"), cat: "compaction", label: "Subagent list (" + d.metadata.subagents.length + ")", chars: sch, est: Math.max(1, Math.round(sch / 3.8)), ref: { k: "comp_sum", mid: m.id } });',
    '        }',
    '      }',
    '      afterCompactFlag = true;',
    '    }',
    '  } else if (m.type === "assistant") {',
    '    const mk = d.model ? (d.model.providerID||"") + "/" + (d.model.id||"") : prevModel;',
    '    const tok = d.tokens;',
    '    if (tok) {',
    '      const inp = tok.input || 0, cr = (tok.cache && tok.cache.read) || 0, cw = (tok.cache && tok.cache.write) || 0, out = tok.output || 0, rsn = tok.reasoning || 0;',
    '      const prompt = inp + cr + cw;',
    '      if (prompt > 0) {',
    '        const isFirst = prevPrompt === null;',
    '        const delta = isFirst ? prompt : (prompt - prevPrompt);',
    '        const modelSwitched = prevModel !== "" && mk !== "" && mk !== prevModel;',
    '        const stepIdx = steps.length + 1;',
    '        const { stepItems, stepSum } = commitPending(delta, isFirst, prevWasUser, modelSwitched, stepIdx, prompt);',
    '        const cs = {}; for (const it of stepItems) cs[it.cat] = (cs[it.cat]||0) + it.tokens;',
    '        let primaryCat = isFirst ? "baseline" : "codemode", best = -1;',
    '        for (const [ck, cv] of Object.entries(cs)) { if (cv > best) { best = cv; primaryCat = ck; } }',
    '        const sp = stepItems.slice().sort((a,b) => b.tokens - a.tokens);',
    '        const sl = isFirst ? "initial request" : (sp[0] ? sp[0].label : (prevWasUser ? "user turn" : "continuation"));',
    '        steps.push({ index: stepIdx, msgId: m.id, prompt, delta, input: inp, cacheRead: cr, cacheWrite: cw, output: out, reasoning: rsn, cachePct: Math.round((cr/prompt)*100), modelKey: mk, modelSwitched, afterCompaction: afterCompactFlag && isFirst, afterUser: prevWasUser, estAdded: stepSum, primaryCat, label: String(sl).slice(0,36), mediaCount: 0, items: sp.slice(0,4).map(it => ({ id: it.id, label: String(it.label).slice(0,30), tokens: it.tokens, cat: it.cat })) });',
    '        prevPrompt = prompt; prevOutTok = out; prevRsnTok = rsn; prevModel = mk; prevWasUser = false; afterCompactFlag = false;',
    '        totIn += inp; totCr += cr; totCw += cw; if (steps.length > 1 && (cr / prompt) < 0.5) cacheMisses++;',
    '        lastUsage = { prompt, input: inp, cacheRead: cr, cacheWrite: cw, output: out, reasoning: rsn, modelKey: mk };',
    '      }',
    '    }',
    '    const tblP = partsByMsg.get(m.id);',
    '    const plist = (tblP && tblP.length > 0) ? tblP : (Array.isArray(d.content) ? d.content : []);',
    '    for (const p of plist) {',
    '      if (p.type === "text") {',
    '        const txt = String(p.text||""); if (txt.length > 0) { const pv = txt.replace(/\\s+/g," ").trim().slice(0,34); pendOut.push({ gid: nextGid("chat"), cat: "chat", label: pv || "Assistant reply", chars: txt.length, est: Math.round(txt.length / 4.0), ref: { k: "txt", mid: m.id } }); }',
    '      } else if (p.type === "reasoning") {',
    '        if (p.native) reasoningNativeBytes += JSON.stringify(p.native).length;',
    '        const rtxt = String(p.text||""); const ch = rtxt.length; const fl = rtxt.split(/\\r?\\n/).map(s => s.replace(/^[*#>\\s`]+/, "").replace(/[*_`]+$/g, "").trim()).find(Boolean) || ""; if (ch > 0 || p.native) pendRsnItems.push({ chars: ch, est: Math.round(ch / 4.0), snip: fl ? fl.slice(0, 52) : "", msgId: m.id });',
    '      } else if (p.type === "tool") {',
    '        const tn = String(p.name||"tool"), st = p.state || {};',
    '        const inStr = typeof st.input === "string" ? st.input : JSON.stringify(st.input || "");',
    '        let outChars = 0, partImgs = 0;',
    '        for (const c of (Array.isArray(st.content) ? st.content : [])) {',
    '          if (c.type === "text") outChars += (c.text||"").length;',
    '          else { partImgs++; msgMediaCount++; if (c.mime === "application/pdf") pendHasPdf = true; const ds = c.data || (c.media && c.media.data) || (typeof c.uri === "string" && c.uri.startsWith("data:") ? c.uri.slice(c.uri.indexOf(",") + 1) : ""); if (typeof ds === "string" && ds.length > 0) msgMediaBytes += Math.round(ds.length * 0.75); }',
    '        }',
    '        if (st.error) outChars += JSON.stringify(st.error).length;',
    '        if (partImgs > 0) { pendImgs += partImgs; if (!pendImgMid) pendImgMid = m.id; if (!pendImgLabel && st.input && st.input.path) pendImgLabel = shortPath(st.input.path); }',
    '        const inC = inStr.length, outC = outChars;',
    '        if (inC + outC <= 0) continue;',
    '        let cat = "codemode", lbl = tn, det = "tool call", isCm = false, detailFixed = true;',
    '        if (tn === "execute") {',
    '          execSeq++;',
    '          const tc = st.metadata && Array.isArray(st.metadata.toolCalls) ? st.metadata.toolCalls : [];',
    '          const code = String((st.input && st.input.code) || "");',
    '          const usesBun = /Bun\\.(file|write|Glob)/.test(code);',
    '          const kinds = new Set(), tcnt = {}, paths = [];',
    '          for (const x of tc) {',
    '            const inner = String(x.tool||""); tcnt[inner] = (tcnt[inner]||0) + 1;',
    '            if (x.input && x.input.path) paths.push(shortPath(x.input.path));',
    '            if (inner==="read"||inner==="edit"||inner==="write"||inner==="grep"||inner==="glob"||inner==="ls") kinds.add("files");',
    '            else if (inner==="shell"||inner==="bash") kinds.add("shell");',
    '            else kinds.add("other");',
    '          }',
    '          if (usesBun) kinds.add("files");',
    '          const prov = Object.entries(tcnt).map(([k,v]) => v > 1 ? k + "x" + v : k).slice(0,4).join(" · ");',
    '          if (kinds.size === 1 && kinds.has("files")) { execPureCount++; cat = "files"; lbl = paths[0] ? (paths.length > 1 ? paths[0] + " +" + (paths.length - 1) : paths[0]) : "exec #" + execSeq + " (files)"; det = prov || "Bun.file"; }',
    '          else if (kinds.size === 1 && kinds.has("shell")) { execPureCount++; cat = "shell"; lbl = tc[0] && tc[0].input && tc[0].input.command ? String(tc[0].input.command).replace(/\\s+/g," ").trim().slice(0,36) : "shell #" + execSeq; det = prov || "shell"; }',
    '          else { execMixedCount++; cat = "codemode"; const cm = code.match(/^\\s*\\/\\/\\s*(?!@input:)(.{3,48})/m); lbl = cm ? cm[1].trim() : (paths[0] ? (paths.length > 1 ? paths[0] + " +" + (paths.length - 1) : paths[0]) : "Script #" + execSeq); det = ""; isCm = true; detailFixed = true; }',
    '        } else if (tn === "skill") { skillLoadedCount++; cat = "skills"; lbl = String((st.input && st.input.id) || "skill"); det = "loaded skill"; }',
    '        else if (tn === "subagent" || tn === "task") { cat = "agents"; lbl = String((st.input && st.input.description) || tn).slice(0,38); det = "subagent call"; }',
    '        else if (tn === "read" || tn === "edit" || tn === "write" || tn === "grep" || tn === "glob" || tn === "ls" || tn === "list") { cat = "files"; lbl = (st.input && (st.input.path || st.input.filePath || st.input.pattern)) ? shortPath(st.input.path || st.input.filePath || st.input.pattern) : tn; det = tn; }',
    '        else if (tn === "shell" || tn === "bash") { cat = "shell"; lbl = (st.input && st.input.command) ? String(st.input.command).replace(/\\s+/g," ").trim().slice(0,36) : "shell"; det = tn; }',
    '        else { cat = "codemode"; isCm = true; detailFixed = false; det = "tool"; }',
    '        const gid = nextGid(cat);',
    '        const tref = { k: "tool", mid: m.id, cid: p.id || "", name: tn }; if (inC > 0) pendOut.push({ gid, cat, label: String(lbl).slice(0,48), chars: inC, est: Math.round(inC / 3.1), isCm, detailFixed: true, ref: tref });',
    '        if (outC > 0) pendIn.push({ gid, cat, label: String(lbl).slice(0,48), chars: outC, est: Math.round(outC / 3.1), isCm, detailFixed: true, ref: tref });',
    '      }',
    '    }',
    '  }',
    '}',
    '// NOTE: trailing pendOut/pendIn emitted AFTER the last measured assistant prompt are NOT in `lastUsage.prompt` yet!',
    'for (const k of CATS) { bucketItems[k].sort((a,b) => b.tokens - a.tokens); bucketItems[k] = bucketItems[k].slice(0, k === "skills" ? 20 : 12); }',
    'const finalMediaCount = Math.max(blobCount, msgMediaCount);',
    'const finalMediaBytes = blobBytes > 0 ? blobBytes : msgMediaBytes;',
    'db.close();',
    'console.log(JSON.stringify({ ok: true, db: chosen, compacted: compRows.length > 0, compactionCount: compRows.length, baseRendered, baseEstTok, baseItems: baseItems.sort((a,b) => b.tokens - a.tokens).slice(0, 10), skillIndexCount, skillLoadedCount, mcpUpdateCount, cmUpdateCount, lastUsage, cacheTotals: { input: totIn, read: totCr, write: totCw, misses: cacheMisses, steps: steps.length }, bucketEst, bucketCnt, bucketItems, codeInTok, codeOutTok, execPureCount, execMixedCount, reasoningDroppedOnTurn, reasoningNativeBytes, media: { count: finalMediaCount, bytes: finalMediaBytes, dimsKnown, sampleDims, mimes: [...mimes].slice(0,4), measuredTok: mediaMeasuredTok, measuredCount: mediaMeasuredCount }, totalCalls: calls.length, steps: steps.slice(-160), calls: calls.sort((a,b) => b.tokens - a.tokens).slice(0, 180) }));',
].join("\n");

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

function shortPathJs(p) {
    if (!p) return "";
    const s = String(p).replace(/\\/g, "/").split("/").filter(Boolean);
    return s.length >= 2 ? s.slice(-2).join("/") : String(p);
}

// Identical exact per-step provider-delta reconciler for remote HTTP sessions!
function isGlobalAgentsPathJs(p) {
    const n = String(p || "").replace(/\\/g, "/").toLowerCase();
    if (n.includes("/temp/") || n.includes("/worktrees/")) return false;
    return (
        n.includes("/.config/opencode/") ||
        n.includes("/.claude/") ||
        n.includes("/.opencode/agents") ||
        n.includes("/appdata/roaming/opencode/") ||
        n.includes("/appdata/roaming/rune-opencode/")
    );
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

function recentMsgLabelJs(m) {
    if (!m) return "Kept message";
    if (m.type === "user") {
        const pv = String(m.text || "").replace(/\s+/g, " ").trim().slice(0, 34);
        return pv ? `Kept user: ${pv}` : "Kept user message";
    }
    if (m.type === "assistant") {
        const list = Array.isArray(m.content) ? m.content : [];
        const t = list.find((p) => p && p.type === "tool");
        if (t) {
            const st = t.state || {};
            const tc = st.metadata && Array.isArray(st.metadata.toolCalls) ? st.metadata.toolCalls : [];
            const p0 = tc.find((x) => x && x.input && x.input.path);
            return p0 ? `Kept · ${shortPathJs(p0.input.path)}` : `Kept · ${t.name || "tool"}`;
        }
        const tx = list.find((p) => p && p.type === "text" && p.text);
        if (tx) return `Kept reply: ${String(tx.text).replace(/\s+/g, " ").trim().slice(0, 32)}`;
        return "Kept assistant turn";
    }
    if (m.type === "skill") return `Kept skill: ${m.name || "skill"}`;
    if (m.type === "shell") return `Kept shell: ${String(m.command || "").replace(/\s+/g, " ").trim().slice(0, 32)}`;
    if (m.type === "synthetic") {
        const src = m.metadata && m.metadata.source;
        return src ? `Kept ${src}` : "Kept notice";
    }
    return `Kept ${m.type}`;
}

function classifyToolJs(p) {
    const tn = String((p && p.name) || "tool");
    const st = (p && p.state) || {};
    let cat = "codemode", lbl = tn;
    if (tn === "execute") {
        const tc = st.metadata && Array.isArray(st.metadata.toolCalls) ? st.metadata.toolCalls : [];
        const code = String((st.input && st.input.code) || "");
        const kinds = new Set(), paths = [];
        for (const x of tc) {
            const inner = String((x && x.tool) || "");
            if (x && x.input && x.input.path) paths.push(shortPathJs(x.input.path));
            if (inner === "read" || inner === "edit" || inner === "write" || inner === "grep" || inner === "glob" || inner === "ls") kinds.add("files");
            else if (inner === "shell" || inner === "bash") kinds.add("shell");
            else kinds.add("other");
        }
        if (/Bun\.(file|write|Glob)/.test(code)) kinds.add("files");
        if (kinds.size === 1 && kinds.has("files")) {
            cat = "files";
            lbl = paths[0] ? (paths.length > 1 ? `${paths[0]} +${paths.length - 1}` : paths[0]) : "execute (files)";
        } else if (kinds.size === 1 && kinds.has("shell")) {
            cat = "shell";
            lbl = tc[0] && tc[0].input && tc[0].input.command ? String(tc[0].input.command).replace(/\s+/g, " ").trim().slice(0, 42) : "execute (shell)";
        } else {
            const cm = code.match(/^\s*\/\/\s*(?!@input:)(.{3,44})/m);
            lbl = cm ? cm[1].trim() : paths[0] ? (paths.length > 1 ? `${paths[0]} +${paths.length - 1}` : paths[0]) : "execute";
        }
    } else if (tn === "skill") {
        cat = "skills";
        lbl = `skill: ${(st.input && st.input.id) || "skill"}`;
    } else if (tn === "subagent" || tn === "task") {
        cat = "agents";
        lbl = String((st.input && st.input.description) || tn).slice(0, 44);
    } else if (tn === "read" || tn === "edit" || tn === "write" || tn === "grep" || tn === "glob" || tn === "ls" || tn === "list") {
        cat = "files";
        const pth = st.input && (st.input.path || st.input.filePath || st.input.pattern);
        lbl = pth ? shortPathJs(pth) : tn;
    } else if (tn === "shell" || tn === "bash") {
        cat = "shell";
        lbl = st.input && st.input.command ? String(st.input.command).replace(/\s+/g, " ").trim().slice(0, 42) : "shell";
    }
    return { cat, lbl, tn };
}

function splitSystemUpdateJs(rawTxt, meta, desc) {
    if (!rawTxt) return [];
    const srcs = meta && Array.isArray(meta.instructionSources) ? meta.instructionSources : [];
    const pats = [
        { cat: "cm_catalog", re: /(?:The Code Mode tool catalog has changed|Code Mode tools are no longer available)/ },
        { cat: "mcp", re: /(?:New MCP server instructions|The following MCP server instructions|The available MCP server instructions have changed|Instructions for the following MCP servers are no longer available|MCP server instructions (?:have changed|are no longer available))/ },
        { cat: "skills", re: /(?:New skills are available in addition to those previously listed|The following skills (?:are|have changed)|The following skill IDs are no longer available|The available skills have changed|Skill guidance is no longer available|<available_skills>)/ },
        { cat: "agents_local", re: /(?:New instructions apply from:|The instructions changed:|Previously loaded instructions no longer apply\.|The instructions from )/ },
        { cat: "baseline", re: /(?:Today's date is |The environment has changed|<env>|The available references have changed|Instructions for api\/)/ },
    ];
    const hits = [];
    for (const pt of pats) {
        const mm = rawTxt.match(pt.re);
        if (mm && typeof mm.index === "number") hits.push({ cat: pt.cat, idx: mm.index });
    }
    hits.sort((a, b) => a.idx - b.idx);
    const out = [];
    const pushSpan = (c, seg) => {
        const len = seg.length;
        if (len <= 0) return;
        if (c === "agents_local") {
            const pm = seg.match(/(?:New instructions apply from:|The instructions changed:)\s*([^\r\n:]+?)(?:\r?\n|$)/) || seg.match(/Instructions from:\s*([^\r\n]+)/) || seg.match(/The instructions from ([^\s:]+)/);
            const pstr = pm ? pm[1].trim() : "";
            const bk = pstr && isGlobalAgentsPathJs(pstr) ? "agents_global" : "agents_local";
            out.push({ cat: bk, label: pstr ? `${shortPathJs(pstr)} update` : "AGENTS.md update", chars: len });
            return;
        }
        const fl = seg.split(/\r?\n/).map((s) => s.trim()).find(Boolean) || desc || "System notice";
        out.push({ cat: c, label: c === "skills" ? "Skills index update" : c === "baseline" ? fl.slice(0, 48) : "", chars: len });
    };
    if (hits.length >= 1) {
        if (hits[0].idx > 4) pushSpan("baseline", rawTxt.slice(0, hits[0].idx));
        for (let i = 0; i < hits.length; i++) {
            const end = i + 1 < hits.length ? hits[i + 1].idx : rawTxt.length;
            pushSpan(hits[i].cat, rawTxt.slice(hits[i].idx, end));
        }
        return out;
    }
    const has = (k) => srcs.includes(k) || (desc && desc.includes(k));
    if (has("core/mcp-guidance") && !has("core/codemode")) pushSpan("mcp", rawTxt);
    else if (has("core/codemode")) pushSpan("cm_catalog", rawTxt);
    else if (has("core/skill-guidance")) pushSpan("skills", rawTxt);
    else if (has("core/instructions")) pushSpan("agents_local", rawTxt);
    else pushSpan("baseline", rawTxt);
    return out;
}

async function fetchActiveRemoteMessages(env, sid, maxPages, onPage) {
    const newest = [];
    let cursor = null;
    let pageNum = 0;
    let compacted = false;
    let wantKeepId = null;
    let keptAfterCompact = [];
    let foundKeep = false;
    const cap = maxPages || 30;
    while (pageNum < cap) {
        const path = cursor
            ? `/api/session/${sid}/message?limit=20&cursor=${env.Server.EncodeUri(cursor)}`
            : `/api/session/${sid}/message?limit=20&order=desc`;
        const res = await env.Server.RequestAsync("GET", path, null, { timeout: 30 });
        if (!res || !res.ok) return { ok: false, error: (res && res.error) || "request failed" };
        const data = res.json && Array.isArray(res.json.data) ? res.json.data : [];
        pageNum++;
        if (onPage) onPage(pageNum);
        if (data.length === 0) break;
        for (let i = 0; i < data.length; i++) {
            const msg = data[i];
            if (!compacted) {
                newest.push(compactMsgForAgg(msg));
                if (msg && msg.type === "compaction" && msg.status === "completed") {
                    compacted = true;
                    const hasRecent = msg.metadata && typeof msg.metadata.recent === "string" && msg.metadata.recent.length > 0;
                    const isNative = msg.native && msg.native.messages !== undefined;
                    if (!hasRecent && !isNative && msg.metadata && typeof msg.metadata.keepID === "string" && msg.metadata.keepID) {
                        wantKeepId = msg.metadata.keepID;
                    } else {
                        foundKeep = true;
                        break;
                    }
                }
            } else if (wantKeepId && !foundKeep) {
                keptAfterCompact.push(compactMsgForAgg(msg));
                if (msg && msg.id === wantKeepId) { foundKeep = true; break; }
            }
        }
        if (compacted && (!wantKeepId || foundKeep || keptAfterCompact.length >= 120)) break;
        const nxt = res.json && res.json.cursor && res.json.cursor.next;
        cursor = typeof nxt === "string" && nxt !== "" ? nxt : null;
        if (!cursor) break;
    }
    return {
        ok: true,
        compacted,
        messages: newest.reverse(),
        keptBeforeCompact: keptAfterCompact.reverse(),
        pages: pageNum,
    };
}
function aggregateFromApi(msgs, keptBeforeCompact) {
    const CATS = ["compaction", "codemode", "files", "shell", "agents", "media", "skills", "agents_global", "agents_local", "mcp", "cm_catalog", "baseline", "reasoning", "chat", "notices"];
    const bucketEst = Object.create(null), bucketCnt = Object.create(null), bucketItems = Object.create(null);
    for (const k of CATS) { bucketEst[k] = 0; bucketCnt[k] = 0; bucketItems[k] = []; }

    let codeInTok = 0, codeOutTok = 0, execPureCount = 0, execMixedCount = 0;
    let reasoningNativeBytes = 0, reasoningDroppedOnTurn = false;
    let mediaCount = 0, mediaBytes = 0, mediaMeasuredTok = 0, mediaMeasuredCount = 0;
    let skillLoadedCount = 0, mcpUpdateCount = 0, cmUpdateCount = 0;
    const steps = [], calls = [];
    let pendOut = [], pendIn = [], pendRsnItems = [], pendImgs = 0, pendHasPdf = false, pendImgLabel = "";
    let prevPrompt = null, prevOutTok = 0, prevRsnTok = 0, prevModel = "", prevWasUser = false, afterCompactFlag = false;
    let lastUsage = null, execSeq = 0, totIn = 0, totCr = 0, totCw = 0, cacheMisses = 0;
    let calChars = 0, calToks = 0, turnRsnLive = 0, rsnSeq = 0, gidSeq = 0;
    const nextGid = (c) => `${c}-${++gidSeq}`;

    function dist(list, total) {
        if (list.length === 0 || total <= 0) return list.map(() => 0);
        const wSum = list.reduce((a, x) => a + Math.max(1, x.chars), 0);
        let used = 0;
        const res = list.map((x) => { const v = Math.floor((Math.max(1, x.chars) / wSum) * total); used += v; return v; });
        let rem = total - used;
        for (let i = 0; i < res.length && rem > 0; i++) { res[i]++; rem--; }
        return res;
    }

    function pruneReasoning(rm) {
        if (rm <= 0) return;
        let left = Math.min(rm, bucketEst.reasoning);
        bucketEst.reasoning = Math.max(0, bucketEst.reasoning - left);
        while (left > 0 && bucketItems.reasoning.length > 0) {
            const last = bucketItems.reasoning[bucketItems.reasoning.length - 1];
            if (last.tokens <= left) { left -= last.tokens; bucketItems.reasoning.pop(); bucketCnt.reasoning = Math.max(0, bucketCnt.reasoning - 1); }
            else { last.tokens -= left; left = 0; }
        }
    }
    function scaleAllBuckets(ratio) {
        if (!Number.isFinite(ratio) || ratio <= 0) return;
        for (const c of CATS) {
            if (bucketEst[c] > 0) bucketEst[c] = Math.max(0, Math.round(bucketEst[c] * ratio));
            for (const it of bucketItems[c]) it.tokens = Math.max(0, Math.round(it.tokens * ratio));
        }
        codeInTok = Math.round(codeInTok * ratio);
        codeOutTok = Math.round(codeOutTok * ratio);
        mediaMeasuredTok = Math.round(mediaMeasuredTok * ratio);
    }
    function commitPending(delta, isFirst, afterUser, modelSwitched, stepIndex, newPrompt) {
        const outEst = pendOut.reduce((a, x) => a + x.est, 0);
        const inEst = pendIn.reduce((a, x) => a + x.est, 0);
        const inChars = pendIn.reduce((a, x) => a + x.chars, 0);
        let outAlloc = pendOut.map((x) => x.est);
        let inAlloc = pendIn.map((x) => x.est);
        let rsnAdd = 0, imgAdd = 0;

        if (isFirst || delta === null) {
            rsnAdd = pendRsnItems.reduce((a, x) => a + x.est, 0);
        } else if (modelSwitched) {
            if (bucketEst.reasoning > 0) { bucketEst.reasoning = 0; bucketCnt.reasoning = 0; bucketItems.reasoning.length = 0; }
            turnRsnLive = 0; rsnAdd = 0;
            const curSum = CATS.reduce((a, c) => a + bucketEst[c], 0);
            const targetPrior = Math.max(0, (newPrompt || 0) - outEst - inEst);
            if (curSum >= 1000 && targetPrior >= 1000) {
                const r = targetPrior / curSum;
                if (r >= 0.45 && r <= 2.2) scaleAllBuckets(r);
            }
        } else if (delta < 0) {
            const drop = -delta;
            if (afterUser && turnRsnLive > 0) {
                reasoningDroppedOnTurn = true;
                pruneReasoning(Math.min(bucketEst.reasoning, turnRsnLive, drop + prevOutTok + inEst));
                turnRsnLive = 0;
            } else if (bucketEst.media > 0 && drop >= 800) {
                let ml = Math.min(bucketEst.media, drop + prevOutTok + inEst);
                bucketEst.media = Math.max(0, bucketEst.media - ml);
                while (ml > 0 && bucketItems.media.length > 0) {
                    const old = bucketItems.media[0];
                    if (old.tokens <= ml) { ml -= old.tokens; bucketItems.media.shift(); }
                    else { old.tokens -= ml; ml = 0; }
                }
            }
            if (prevOutTok > 0 && pendOut.length > 0) outAlloc = dist(pendOut, prevOutTok);
        } else {
            const outTarget = prevOutTok > 0 && pendOut.length > 0 ? prevOutTok : outEst;
            const usedOut = Math.min(outTarget, delta);
            if (pendOut.length > 0) outAlloc = dist(pendOut, usedOut);
            const remAfterOut = Math.max(0, delta - usedOut);
            const rsnTarget = prevRsnTok > 0 ? prevRsnTok : pendRsnItems.reduce((a, x) => a + x.est, 0);
            const avgCpt = calToks >= 2000 ? Math.max(1.8, Math.min(4.5, calChars / calToks)) : 3.1;
            const inEstCal = inChars > 0 ? Math.round(inChars / avgCpt) : 0;

            if (pendImgs === 0) {
                if (rsnTarget > 0) {
                    const gapWithoutRsn = remAfterOut - inEstCal;
                    if (afterUser && gapWithoutRsn < rsnTarget * 0.35) {
                        reasoningDroppedOnTurn = true; rsnAdd = 0;
                        if (gapWithoutRsn < -200 && turnRsnLive > 0) bucketEst.reasoning = Math.max(0, bucketEst.reasoning - Math.min(bucketEst.reasoning, turnRsnLive, -gapWithoutRsn));
                        turnRsnLive = 0;
                    } else {
                        rsnAdd = Math.min(rsnTarget, Math.max(0, remAfterOut - Math.round(inChars / 6.5)));
                    }
                }
                if (afterUser && turnRsnLive > 0 && remAfterOut < inEstCal - 200) { bucketEst.reasoning = Math.max(0, bucketEst.reasoning - Math.min(bucketEst.reasoning, turnRsnLive, inEstCal - remAfterOut)); reasoningDroppedOnTurn = true; turnRsnLive = 0; }
                if (afterUser) turnRsnLive = 0;
                const inBudget = Math.max(0, remAfterOut - rsnAdd);
                if (pendIn.length > 0 && inChars > 0 && inBudget > 0) {
                    const cpt = inChars / inBudget;
                    if (cpt >= 0.9 && cpt <= 7.5) {
                        inAlloc = dist(pendIn, inBudget);
                        if (inChars >= 400 && cpt >= 1.5 && cpt <= 5.0) { calChars += inChars; calToks += inBudget; }
                    }
                } else if (pendIn.length === 0 && rsnTarget > 0 && remAfterOut > rsnAdd && remAfterOut <= rsnTarget * 1.15) {
                    rsnAdd = remAfterOut;
                }
            } else {
                if (rsnTarget > 0 && (!afterUser || remAfterOut > rsnTarget + inEstCal + pendImgs * 180)) {
                    rsnAdd = Math.min(rsnTarget, Math.max(0, remAfterOut - inEstCal));
                }
                const remForInAndImg = Math.max(0, remAfterOut - rsnAdd);
                const textUse = Math.min(remForInAndImg, inEstCal);
                if (pendIn.length > 0) inAlloc = dist(pendIn, textUse);
                const imgCand = remForInAndImg - textUse;
                const perImg = imgCand / pendImgs;
                const maxPer = pendHasPdf ? 60000 : 8000; if (perImg >= 120 && perImg <= maxPer && textUse <= Math.max(4200, imgCand * 3.5)) {
                    imgAdd = imgCand; mediaMeasuredTok += imgAdd; mediaMeasuredCount += pendImgs;
                }
            }
        }

        const merged = new Map();
        const stepItems = [];
        let stepSum = 0;
        const record = (entry, tok, isOut) => {
            if (tok <= 0) return;
            bucketEst[entry.cat] += tok; stepSum += tok;
            if (entry.isCm) { if (isOut) codeInTok += tok; else codeOutTok += tok; }
            let m = merged.get(entry.gid);
            if (!m) { m = { id: entry.gid, cat: entry.cat, label: entry.label, detailFixed: true, tokens: 0, inTok: 0, outTok: 0, stepIdx: stepIndex, ref: entry.ref || null }; merged.set(entry.gid, m); }
            m.tokens += tok; if (isOut) m.inTok += tok; else m.outTok += tok;
        };
        for (let i = 0; i < pendOut.length; i++) record(pendOut[i], outAlloc[i], true);
        for (let i = 0; i < pendIn.length; i++) record(pendIn[i], inAlloc[i], false);
        for (const m of merged.values()) {
            bucketCnt[m.cat] += 1;
            if (m.cat === "codemode" && m.inTok + m.outTok > 0 && !m.detailFixed) {
                const op = Math.round((m.outTok / (m.inTok + m.outTok)) * 100);
                m.detail = `${m.detail ? `${m.detail} \u00b7 ` : ""}${op}% out`;
            }
            bucketItems[m.cat].push(m); calls.push(m); stepItems.push(m);
        }
        if (rsnAdd > 0) {
            bucketEst.reasoning += rsnAdd; bucketCnt.reasoning += Math.max(1, pendRsnItems.length); turnRsnLive += rsnAdd;
            rsnSeq++;
            const firstR = pendRsnItems.find((x) => x.snip) || pendRsnItems[0]; const ri = { id: `rsn-${rsnSeq}`, cat: "reasoning", label: (firstR && firstR.snip) || "Encrypted thinking", tokens: rsnAdd, inTok: 0, outTok: rsnAdd, stepIdx: stepIndex, ref: firstR && firstR.msgId ? { k: "rsn", mid: firstR.msgId } : null };
            bucketItems.reasoning.push(ri); stepItems.push(ri); stepSum += rsnAdd;
        }
        if (imgAdd > 0) {
            bucketEst.media += imgAdd; bucketCnt.media += pendImgs; stepSum += imgAdd;
            const per = Math.round(imgAdd / pendImgs);
            const mi = { id: `img-s-${stepIndex}`, cat: "media", label: pendImgLabel || `${pendImgs} ${pendImgs === 1 ? "image" : "images"}`, detail: `~${per} tok/img`, tokens: imgAdd, inTok: 0, outTok: imgAdd, stepIdx: stepIndex };
            bucketItems.media.push(mi); calls.push(mi); stepItems.push(mi);
        }
        pendOut = []; pendIn = []; pendRsnItems = []; pendImgs = 0; pendHasPdf = false; pendImgLabel = "";
        return { stepItems, stepSum };
    }

    for (const m of msgs) {
        if (!m || typeof m !== "object") continue;
        const mRef = m.id ? { k: "msg", mid: m.id } : null;
        if (m.type === "user") {
            prevWasUser = true;
            for (const sk of (Array.isArray(m.skills) ? m.skills : [])) {
                if (typeof sk.text === "string" && sk.text.length > 0) {
                    skillLoadedCount++;
                    pendIn.push({ gid: nextGid("skills"), cat: "skills", label: sk.name || sk.id || "skill", chars: sk.text.length, est: Math.round(sk.text.length / 3.8), ref: m.id ? { k: "uskill", mid: m.id, name: sk.name || "" } : null });
                }
            }
            const txt = String(m.text || ""); const pv = txt.replace(/\s+/g, " ").trim().slice(0, 38);
            if (txt.length > 0) pendIn.push({ gid: nextGid("chat"), cat: "chat", label: pv || "User message", chars: txt.length, est: Math.round(txt.length / 4), ref: mRef });
            for (const f of (Array.isArray(m.files) ? m.files : [])) {
                if (f.mime === "text/plain" || f.mime === "application/x-directory") {
                    const dl = typeof f.data === "string" ? Math.round(f.data.length * 0.75) : 0;
                    if (dl > 0) pendIn.push({ gid: nextGid("files"), cat: "files", label: shortPathJs(f.name || "attached file"), chars: dl, est: Math.round(dl / 3.1) });
                } else {
                    mediaCount++; pendImgs++;
                    if (!pendImgLabel && f.name) pendImgLabel = shortPathJs(f.name);
                    const dl = typeof f._dataLen === "number" ? f._dataLen : typeof f.data === "string" ? f.data.length : 0;
                    if (dl > 0) mediaBytes += Math.round(dl * 0.75);
                }
            }
        } else if (m.type === "skill") {
            skillLoadedCount++;
            const ch = String(m.text || "").length;
            if (ch > 0) pendIn.push({ gid: nextGid("skills"), cat: "skills", label: `${m.name || m.skill || "skill"}`, chars: ch, est: Math.round(ch / 3.8), ref: mRef });
        } else if (m.type === "system") {
            const spans = splitSystemUpdateJs(String(m.text || ""), m.metadata, String(m.description || ""));
            for (const sp of spans) {
                let lbl = sp.label;
                if (sp.cat === "cm_catalog") { cmUpdateCount++; lbl = `Catalog update #${cmUpdateCount}`; }
                else if (sp.cat === "mcp") { mcpUpdateCount++; lbl = `MCP update #${mcpUpdateCount}`; }
                pendIn.push({ gid: nextGid(sp.cat), cat: sp.cat, label: lbl || "System notice", chars: sp.chars, est: Math.max(1, Math.round(sp.chars / 3.5)), ref: mRef });
            }
        } else if (m.type === "synthetic") {
            const rawTxt = String(m.text || "");
            const ch = rawTxt.length;
            if (ch > 0) {
                const ip = m.metadata && m.metadata.instruction && Array.isArray(m.metadata.instruction.paths) ? m.metadata.instruction.paths : null;
                const src = String((m.metadata && m.metadata.source) || "").toLowerCase();
                if (ip && ip.length > 0) {
                    const p0 = String(ip[0] || "");
                    const bk = isGlobalAgentsPathJs(p0) ? "agents_global" : "agents_local";
                    pendIn.push({ gid: nextGid(bk), cat: bk, label: ip.length > 1 ? `${shortPathJs(p0)} +${ip.length - 1}` : shortPathJs(p0), chars: ch, est: Math.max(1, Math.round(ch / 3.5)), ref: mRef });
                } else if (src === "subagent" || /<background-result[^>]+kind="subagent"/.test(rawTxt)) {
                    pendIn.push({ gid: nextGid("agents"), cat: "agents", label: String((m.metadata && m.metadata.title) || m.description || "Subagent result").slice(0, 48), chars: ch, est: Math.max(1, Math.round(ch / 3.2)), ref: mRef });
                } else if (src === "codemode" || /<background-result[^>]+kind="codemode"/.test(rawTxt)) {
                    pendIn.push({ gid: nextGid("codemode"), cat: "codemode", label: String(m.description || "Background script result").slice(0, 48), chars: ch, est: Math.max(1, Math.round(ch / 3.1)), ref: mRef });
                } else if (src === "shell" || /<background-result[^>]+kind="shell"/.test(rawTxt)) {
                    pendIn.push({ gid: nextGid("shell"), cat: "shell", label: String(m.description || "Background shell result").slice(0, 48), chars: ch, est: Math.max(1, Math.round(ch / 3.1)), ref: mRef });
                } else {
                    const fl = rawTxt.split(/\r?\n/).map((s) => s.replace(/^<[^>]+>\s*/, "").trim()).find(Boolean) || (src === "console.watch" ? "Watch update" : "Session notice");
                    pendIn.push({ gid: nextGid("notices"), cat: "notices", label: String(m.description || fl).slice(0, 48), chars: ch, est: Math.max(1, Math.round(ch / 3.5)), ref: mRef });
                }
            }
        } else if (m.type === "location-switched") {
            const lt = `The working directory has been changed to ${(m.location && m.location.directory) || ""}.`;
            pendIn.push({ gid: nextGid("notices"), cat: "notices", label: "Directory changed", chars: lt.length, est: Math.max(1, Math.round(lt.length / 4)), ref: mRef });
        } else if (m.type === "model-switched") {
            if (m.previous && m.model && m.previous.providerID === m.model.providerID && m.previous.id === m.model.id && m.previous.variant !== m.model.variant) pendIn.push({ gid: nextGid("notices"), cat: "notices", label: "Reasoning effort changed", chars: 60, est: 16, ref: mRef });
        } else if (m.type === "shell") {
            if (!(m.metadata && m.metadata.background === true)) {
                const outTxt = typeof m.output === "string" ? m.output : String((m.output && m.output.output) || "");
                const ch = (m.command || "").length + outTxt.length + 72;
                if (ch > 0) pendIn.push({ gid: nextGid("shell"), cat: "shell", label: String(m.command || "shell").slice(0, 48), chars: ch, est: Math.round(ch / 3.1), ref: mRef });
            }
        } else if (m.type === "compaction") {
            if (!m.status || m.status === "completed") {
                if (m.native && m.native.messages !== undefined) {
                    const nch = JSON.stringify(m.native.messages).length;
                    pendIn.push({ gid: nextGid("compaction"), cat: "compaction", label: "Native provider checkpoint", chars: nch, est: Math.round(nch / 3.5), ref: mRef });
                } else {
                    const ch = String(m.summary || "").length;
                    if (ch > 0) pendIn.push({ gid: nextGid("compaction"), cat: "compaction", label: "Checkpoint summary", chars: ch + 220, est: Math.round((ch + 220) / 3.5), ref: m.id ? { k: "comp_sum", mid: m.id } : null });
                    if (Array.isArray(keptBeforeCompact) && keptBeforeCompact.length > 0) {
                        for (const km of keptBeforeCompact) {
                            const rtxt = recentMsgTextJs(km);
                            if (!rtxt) continue;
                            const ratio = km.type === "assistant" && rtxt.includes("[Assistant tool call]:") ? 3.2 : km.type === "synthetic" ? 3.1 : 3.6;
                            pendIn.push({ gid: nextGid("compaction"), cat: "compaction", label: recentMsgLabelJs(km), chars: rtxt.length, est: Math.max(1, Math.round(rtxt.length / ratio)), ref: km.id ? { k: "comp_kept", mid: km.id } : null });
                        }
                    } else if (m.metadata && typeof m.metadata.recent === "string" && m.metadata.recent.length > 0) {
                        pendIn.push({ gid: nextGid("compaction"), cat: "compaction", label: "Kept recent context", chars: m.metadata.recent.length, est: Math.round(m.metadata.recent.length / 3.4), ref: m.id ? { k: "comp_recent", mid: m.id } : null });
                    }
                    if (m.metadata && Array.isArray(m.metadata.subagents) && m.metadata.subagents.length > 0) {
                        const sch = JSON.stringify(m.metadata.subagents).length + 32;
                        pendIn.push({ gid: nextGid("compaction"), cat: "compaction", label: `Subagent list (${m.metadata.subagents.length})`, chars: sch, est: Math.max(1, Math.round(sch / 3.8)), ref: m.id ? { k: "comp_sum", mid: m.id } : null });
                    }
                }
                afterCompactFlag = true;
            }
        } else if (m.type === "assistant") {
            const mk = m.model ? `${m.model.providerID || ""}/${m.model.id || ""}` : prevModel;
            if (m.tokens) {
                const inp = num(m.tokens.input, 0);
                const cr = num(m.tokens.cache && m.tokens.cache.read, 0);
                const cw = num(m.tokens.cache && m.tokens.cache.write, 0);
                const out = num(m.tokens.output, 0);
                const rsn = num(m.tokens.reasoning, 0);
                const prompt = inp + cr + cw;
                if (prompt > 0) {
                    const isFirst = prevPrompt === null;
                    const delta = isFirst ? prompt : prompt - prevPrompt;
                    const modelSwitched = prevModel !== "" && mk !== "" && mk !== prevModel;
                    const stepIdx = steps.length + 1;
                    const { stepItems, stepSum } = commitPending(delta, isFirst, prevWasUser, modelSwitched, stepIdx, prompt);
                    const cs = Object.create(null);
                    for (const it of stepItems) cs[it.cat] = (cs[it.cat] || 0) + it.tokens;
                    let primaryCat = isFirst ? "baseline" : "codemode", best = -1;
                    for (const ck of Object.keys(cs)) if (cs[ck] > best) { best = cs[ck]; primaryCat = ck; }
                    const sp = stepItems.slice().sort((a, b) => b.tokens - a.tokens);
                    steps.push({
                        index: stepIdx, msgId: m.id || "", prompt, delta,
                        input: inp, cacheRead: cr, cacheWrite: cw, output: out, reasoning: rsn,
                        cachePct: Math.round((cr / prompt) * 100), modelKey: mk, modelSwitched,
                        afterCompaction: afterCompactFlag && isFirst, afterUser: prevWasUser,
                        estAdded: stepSum, primaryCat,
                        label: isFirst ? "initial request" : (sp[0] ? sp[0].label : (prevWasUser ? "user turn" : "continuation")),
                        mediaCount: 0, items: sp.slice(0, 4).map((it) => ({ id: it.id, label: String(it.label).slice(0, 30), tokens: it.tokens, cat: it.cat })),
                    });
                    prevPrompt = prompt; prevOutTok = out; prevRsnTok = rsn; prevModel = mk; prevWasUser = false; afterCompactFlag = false;
                    totIn += inp; totCr += cr; totCw += cw;
                    if (steps.length > 1 && cr / prompt < 0.5) cacheMisses++;
                    lastUsage = { prompt, input: inp, cacheRead: cr, cacheWrite: cw, output: out, reasoning: rsn, modelKey: mk };
                }
            }
            for (const p of (Array.isArray(m.content) ? m.content : [])) {
                if (p.type === "text" && p.text) {
                    const pv = p.text.replace(/\s+/g, " ").trim().slice(0, 34);
                    pendOut.push({ gid: nextGid("chat"), cat: "chat", label: pv || "Assistant reply", chars: p.text.length, est: Math.round(p.text.length / 4), ref: m.id ? { k: "txt", mid: m.id } : null });
                } else if (p.type === "reasoning") {
                    if (p.native) reasoningNativeBytes += JSON.stringify(p.native).length;
                    const rt = String(p.text || ""); const fl = rt.split(/\r?\n/).map((s) => s.replace(/^[*#>\s`]+/, "").replace(/[*_`]+$/g, "").trim()).find(Boolean) || ""; if (rt.length > 0 || p.native) pendRsnItems.push({ chars: rt.length, est: Math.round(rt.length / 4), snip: fl ? fl.slice(0, 52) : "", msgId: m.id || "" });
                } else if (p.type === "tool") {
                    const tn = String(p.name || "tool"), st = p.state || {};
                    const inS = typeof st.input === "string" ? st.input : JSON.stringify(st.input || "");
                    let outC = 0, partImgs = 0;
                    for (const c of (Array.isArray(st.content) ? st.content : [])) {
                        if (c.type === "text") outC += (c.text || "").length;
                        else {
                            partImgs++; mediaCount++;
                            const dl = typeof c._dataLen === "number" ? c._dataLen : typeof (c.data || (c.media && c.media.data)) === "string" ? (c.data || c.media.data).length : 0;
                            if (dl > 0) mediaBytes += Math.round(dl * 0.75);
                        }
                    }
                    if (st.error) outC += JSON.stringify(st.error).length;
                    if (partImgs > 0) { pendImgs += partImgs; if (!pendImgLabel && st.input && st.input.path) pendImgLabel = shortPathJs(st.input.path); }
                    if (inS.length + outC <= 0) continue;
                    let cat = "codemode", lbl = tn, det = "tool call", isCm = false, detailFixed = true;
                    if (tn === "execute") {
                        execSeq++;
                        const tc = st.metadata && Array.isArray(st.metadata.toolCalls) ? st.metadata.toolCalls : [];
                        const code = String((st.input && st.input.code) || "");
                        const usesBun = /Bun\.(file|write|Glob)/.test(code);
                        const kinds = new Set(), tcnt = Object.create(null), paths = [];
                        for (const x of tc) {
                            const inner = String(x.tool || ""); tcnt[inner] = (tcnt[inner] || 0) + 1;
                            if (x.input && x.input.path) paths.push(shortPathJs(x.input.path));
                            if (inner === "read" || inner === "edit" || inner === "write" || inner === "grep" || inner === "glob" || inner === "ls") kinds.add("files");
                            else if (inner === "shell" || inner === "bash") kinds.add("shell");
                            else kinds.add("other");
                        }
                        if (usesBun) kinds.add("files");
                        const prov = Object.entries(tcnt).map(([k, v]) => (v > 1 ? `${k}x${v}` : k)).slice(0, 4).join(" \u00b7 ");
                        if (kinds.size === 1 && kinds.has("files")) { execPureCount++; cat = "files"; lbl = paths[0] ? (paths.length > 1 ? `${paths[0]} +${paths.length - 1}` : paths[0]) : `exec #${execSeq} (files)`; det = prov || "Bun.file"; }
                        else if (kinds.size === 1 && kinds.has("shell")) { execPureCount++; cat = "shell"; lbl = tc[0] && tc[0].input && tc[0].input.command ? String(tc[0].input.command).replace(/\s+/g, " ").trim().slice(0, 36) : `shell #${execSeq}`; det = prov || "shell"; }
                        else { execMixedCount++; cat = "codemode"; const cm = code.match(/^\s*\/\/\s*(?!@input:)(.{3,48})/m); lbl = cm ? cm[1].trim() : (paths[0] ? (paths.length > 1 ? `${paths[0]} +${paths.length - 1}` : paths[0]) : `Script #${execSeq}`); det = ""; isCm = true; detailFixed = true; }
                    } else if (tn === "skill") { skillLoadedCount++; cat = "skills"; lbl = String((st.input && st.input.id) || "skill"); det = "loaded skill"; }
                    else if (tn === "subagent" || tn === "task") { cat = "agents"; lbl = String((st.input && st.input.description) || tn).slice(0, 38); det = "subagent call"; }
                    else if (tn === "read" || tn === "edit" || tn === "write" || tn === "grep" || tn === "glob" || tn === "ls" || tn === "list") { cat = "files"; lbl = st.input && (st.input.path || st.input.filePath || st.input.pattern) ? shortPathJs(st.input.path || st.input.filePath || st.input.pattern) : tn; det = tn; }
                    else if (tn === "shell" || tn === "bash") { cat = "shell"; lbl = st.input && st.input.command ? String(st.input.command).replace(/\s+/g, " ").trim().slice(0, 36) : "shell"; det = tn; }
                    else { cat = "codemode"; isCm = true; detailFixed = false; det = "tool"; }
                    const gid = nextGid(cat);
                    const tref = { k: "tool", mid: m.id || "", cid: p.id || "", name: tn }; if (inS.length > 0) pendOut.push({ gid, cat, label: String(lbl).slice(0, 48), chars: inS.length, est: Math.round(inS.length / 3.1), isCm, detailFixed: true, ref: tref });
                    if (outC > 0) pendIn.push({ gid, cat, label: String(lbl).slice(0, 48), chars: outC, est: Math.round(outC / 3.1), isCm, detailFixed: true, ref: tref });
                }
            }
        }
    }

    for (const k of CATS) {
        bucketItems[k].sort((a, b) => b.tokens - a.tokens);
        bucketItems[k] = bucketItems[k].slice(0, k === "skills" ? 20 : 12);
    }
    calls.sort((a, b) => b.tokens - a.tokens);

    return {
        compacted: false, compactionCount: 0, baseRendered: false, baseEstTok: 0, baseItems: [],
        skillIndexCount: 0, skillLoadedCount, mcpUpdateCount, cmUpdateCount,
        lastUsage, cacheTotals: { input: totIn, read: totCr, write: totCw, misses: cacheMisses, steps: steps.length },
        bucketEst, bucketCnt, bucketItems,
        codeInTok, codeOutTok, execPureCount, execMixedCount,
        reasoningDroppedOnTurn, reasoningNativeBytes,
        media: { count: mediaCount, bytes: mediaBytes, dimsKnown: 0, sampleDims: [], mimes: [], measuredTok: mediaMeasuredTok, measuredCount: mediaMeasuredCount },
        totalCalls: calls.length, steps: steps.slice(-160), calls: calls.slice(0, 180),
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

function compactMsgForAgg(m) {
    if (!m || typeof m !== "object") return m;
    if (m.type === "user" && Array.isArray(m.files) && m.files.length > 0) {
        return {
            ...m,
            files: m.files.map((f) => {
                if (!f || typeof f !== "object") return f;
                if (f.mime === "text/plain" || f.mime === "application/x-directory") return f;
                return { mime: f.mime, name: f.name, _dataLen: typeof f.data === "string" ? f.data.length : 0 };
            }),
        };
    }
    if (m.type === "assistant" && Array.isArray(m.content)) {
        let touched = false;
        const nc = m.content.map((p) => {
            if (!p || p.type !== "tool" || !p.state || !Array.isArray(p.state.content)) return p;
            if (!p.state.content.some((c) => c && c.type !== "text")) return p;
            touched = true;
            return {
                ...p,
                state: {
                    ...p.state,
                    content: p.state.content.map((c) => {
                        if (!c || c.type === "text") return c;
                        const ds = c.data || (c.media && c.media.data) || "";
                        return { type: c.type, _dataLen: typeof ds === "string" ? ds.length : 0 };
                    }),
                },
            };
        });
        return touched ? { ...m, content: nc } : m;
    }
    return m;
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
function startRemoteFetch(env, dbStates, sid, key, prevRaw, prevSource, prevNote) {
    dbStates[sid] = { kind: "loading", key, prevRaw, prevSource, prevNote, pages: 0 };
    task.spawn(async () => {
        try {
            // Prefer server-side GET /api/experimental/session/:id/context/usage (PR #68429) when available!
            const srv = await tryServerContextUsage(env, sid, false);
            const srvRaw = srv ? serverUsageToRaw(srv) : null;
            if (srvRaw) {
                const latest = dbStates[sid];
                if (!latest || latest.key !== key) return;
                dbStates[sid] = { kind: "ready", source: "server", note: "server /context/usage", key, raw: srvRaw };
                env.refresh();
                return;
            }
            const fetched = await fetchActiveRemoteMessages(env, sid, 30, (pg) => {
                const cur = dbStates[sid];
                if (cur && cur.key === key) cur.pages = pg;
            });
            const cur = dbStates[sid];
            if (!cur || cur.key !== key) return;
            if (!fetched || !fetched.ok) {
                dbStates[sid] = { kind: "error", key, reason: (fetched && fetched.error) || "request failed", prevRaw, prevSource, prevNote };
                env.refresh();
                return;
            }
            const agg = aggregateFromApi(fetched.messages, fetched.keptBeforeCompact);
            agg.compacted = fetched.compacted;
            if (fetched.compacted) agg.compactionCount = 1;
            const latest = dbStates[sid];
            if (!latest || latest.key !== key) return;
            dbStates[sid] = { kind: "ready", source: "api", note: "remote api", key, raw: agg };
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

        if (env.Server.IsLocal()) {
            dbStates[sid] = { kind: "loading", key, prevRaw, prevSource, prevNote, pages: 0 };
            task.spawn(async () => {
                try {
                    let out = await env.Process.RunAsync({
                        program: "bun",
                        args: ["run", "-"],
                    stdin: DB_SCRIPT,
                        env: { OPENCODE_CTX_SID: sid },
                        timeout: 5,
                    });
                    // macOS/Linux Dock launches omit ~/.bun/bin & /opt/homebrew/bin from PATH.
                    if (!out || (!out.ok && !out.stdout)) {
                        out = await env.Process.RunAsync({
                            program: "/bin/sh",
                            args: ["-c", 'PATH="$HOME/.bun/bin:/opt/homebrew/bin:/usr/local/bin:$PATH" exec bun run -'],
                        stdin: DB_SCRIPT,
                            env: { OPENCODE_CTX_SID: sid },
                            timeout: 5,
                        });
                    }
                    const latest = dbStates[sid];
                    if (!latest || latest.key !== key) return;
                    if (out && out.ok && out.stdout && out.stdout.length > 2) {
                        const decoded = JSON.parse(out.stdout);
                        if (decoded && decoded.ok === true) {
                            dbStates[sid] = { kind: "ready", source: "db", note: decoded.db || "opencode.db", key, raw: decoded };
                            env.refresh();
                            return;
                        }
                    }
                } catch (_err) {
                    // Fall through to remote HTTP API loader.
                }
                const latest = dbStates[sid];
                if (latest && latest.key === key) {
                    startRemoteFetch(env, dbStates, sid, key, prevRaw, prevSource, prevNote);
                }
            });
        } else {
            startRemoteFetch(env, dbStates, sid, key, prevRaw, prevSource, prevNote);
        }
    }

    const st = dbStates[sid];
    if (st && st.kind === "ready") return buildSnapshot(sid, st.source || "db", st.note, st.raw, session, env.Models);
    if (st && st.prevRaw) return buildSnapshot(sid, st.prevSource || "api", st.prevNote, st.prevRaw, session, env.Models);

    const empty = buildSnapshot(sid, "api", null, {}, session, env.Models);
    if (sid && st && st.kind === "loading") { empty.source = "loading"; empty.note = st.pages > 0 ? `page ${st.pages}` : null; }
    else if (sid && st && st.kind === "error") { empty.source = "error"; empty.note = st.reason || "failed to load messages"; }
    return empty;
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


const ITEM_SCRIPT = [
    'const { Database } = require("bun:sqlite");',
    'const { existsSync } = require("node:fs");',
    'const { join } = require("node:path");',
    'const sid = process.env.OPENCODE_CTX_SID || "";',
    'const ref = JSON.parse(process.env.OPENCODE_CTX_REF || "null");',
    'if (!sid || !ref) { console.log(JSON.stringify({ ok: false, text: "" })); process.exit(0); }',
    'const home = process.env.USERPROFILE || process.env.HOME || "";',
    'const xdg = process.env.XDG_DATA_HOME || (home ? join(home, ".local", "share") : "");',
    'const cands = [process.env.OPENCODE_DB, xdg ? join(xdg, "opencode", "opencode.db") : "", xdg ? join(xdg, "opencode", "opencode-dev.db") : "", xdg ? join(xdg, "opencode", "opencode-local.db") : ""].filter(Boolean);',
    'let db = null;',
    'for (const p of cands) { if (!existsSync(p)) continue; try { const d = new Database(p, { readonly: true }); d.exec("PRAGMA busy_timeout = 500;"); if (d.query("SELECT id FROM session_v2 WHERE id = ? LIMIT 1").get(sid)) { db = d; break; } d.close(); } catch {} }',
    'if (!db) { console.log(JSON.stringify({ ok: false, error: "Session not found in local db" })); process.exit(0); }',
    'const getInit = () => { const r = db.query("SELECT initial_values FROM instruction_state WHERE session_id = ?").get(sid); return r ? JSON.parse(r.initial_values) : {}; };',
    'const getBlob = (k) => { const h = getInit()[k]; if (!h) return null; const b = db.query("SELECT value FROM instruction_blob WHERE hash = ?").get(h); return b ? JSON.parse(b.value) : null; };',
    'const getParts = (mid) => { let arr = []; try { arr = db.query("SELECT data FROM session_part WHERE message_id = ? ORDER BY ordinal").all(mid).map(r => JSON.parse(r.data)); } catch {} if (arr.length) return arr; const mr = db.query("SELECT data FROM session_message WHERE id = ?").get(mid); const d = mr ? JSON.parse(mr.data) : {}; return Array.isArray(d.content) ? d.content : []; };',
    'let text = "", meta = ""; const images = []; const MAX_IMG_BYTES = 4 * 1024 * 1024; const pushImg = (name, mime, b64, bytes, w, h) => { if (!mime || !String(mime).startsWith("image/") || images.length >= 4) return; const clean = String(b64 || ""); const estBytes = bytes || Math.round(clean.length * 0.75); if (clean.length > 0 && estBytes <= MAX_IMG_BYTES) { images.push({ name: String(name || "image"), mime: String(mime), bytes: estBytes, width: w || 0, height: h || 0, dataUrl: clean.startsWith("data:") ? clean : ("data:" + mime + ";base64," + clean) }); } else { images.push({ name: String(name || "image"), mime: String(mime), bytes: estBytes, width: w || 0, height: h || 0, omitted: true }); } }; const loadMediaRef = (f) => { if (!f || !String(f.mime||"").startsWith("image/")) return; if (typeof f.data === "string" && f.data.length > 0) { pushImg(f.name, f.mime, f.data, 0, f.width, f.height); return; } const u = String(f.uri || ""); if (u.startsWith("data:image/")) { pushImg(f.name, f.mime, u, 0, f.width, f.height); return; } if (u.startsWith("media:")) { try { const br = db.query("SELECT mime, bytes, width, height, data FROM blob WHERE hash = ?").get(u.slice(6)); if (br && br.data) { if ((br.bytes || br.data.length) <= MAX_IMG_BYTES) pushImg(f.name, br.mime || f.mime, Buffer.from(br.data).toString("base64"), br.bytes || br.data.length, br.width, br.height); else pushImg(f.name, br.mime || f.mime, "", br.bytes || br.data.length, br.width, br.height); } } catch {} } };',
    'if (ref.k === "ag") { const v = getBlob("core/instructions") || []; const it = v[ref.idx]; if (it) { meta = String(it.path || ""); text = String(it.content || ""); } }',
    'else if (ref.k === "mcp") { const v = getBlob("core/mcp-guidance") || []; const it = v.find(x => x.server === ref.s); if (it) { meta = "MCP server instructions (" + it.server + ")"; text = String(it.instructions || ""); } }',
    'else if (ref.k === "sk") { const v = getBlob("core/skill-guidance") || []; const it = v.find(x => (x.id||x.name) === ref.id); if (it) { meta = "Skill catalog entry"; text = "id: " + (it.id||"") + "\\nname: " + (it.name||"") + "\\n\\n" + String(it.description || ""); } }',
    'else if (ref.k === "cm") { const v = getBlob("core/codemode"); const ns = v && Array.isArray(v.namespaces) ? v.namespaces.find(x => x.name === ref.n) : null; if (ns) { const tot = Array.isArray(ns.tools) ? ns.tools.length : (ns.count || 0); const ents = Array.isArray(ns.entries) ? ns.entries : []; meta = ents.length + " shown / " + tot + " tools"; text = (ns.description ? ns.description + "\\n\\n" : "") + (ents.length ? ents.map(e => e.line || "").join("\\n\\n") : "(All " + tot + " tools hidden behind search(); only namespace header is in prompt.)"); } }',
    'else if (ref.k === "ref") { const v = getBlob("core/reference-guidance") || []; const it = v.find(x => x.name === ref.n); if (it) { meta = String(it.path || ""); text = String(it.description || ""); } }',
    'else if (ref.k === "inst") { const v = getBlob(ref.key); meta = ref.key; text = typeof v === "string" ? v : JSON.stringify(v, null, 2); }',
    'else if (ref.k === "ent") { const r = db.query("SELECT value FROM instruction_entry WHERE session_id = ? AND key = ?").get(sid, ref.key); meta = "instruction entry: " + ref.key; text = r ? String(r.value || "") : ""; }',
    'else if (ref.k === "msg") { const r = db.query("SELECT type, data FROM session_message WHERE id = ?").get(ref.mid); if (r) { const d = JSON.parse(r.data); meta = r.type; text = d.text || d.summary || (d.command ? "$ " + d.command + "\\n\\n" + (typeof d.output === "string" ? d.output : JSON.stringify(d.output || "", null, 2)) : JSON.stringify(d, null, 2)); } }',
    'else if (ref.k === "img") { const r = db.query("SELECT type, data FROM session_message WHERE id = ?").get(ref.mid); if (r) { const d = JSON.parse(r.data); const allF = Array.isArray(d.files) ? d.files.filter(f => f && f.mime && f.mime !== "text/plain" && f.mime !== "application/x-directory") : []; const pick = (typeof ref.idx === "number" && allF[ref.idx]) || (ref.name && allF.find(f => f.name === ref.name)) || allF[0]; if (pick) { const pm = String(pick.mime || ""); if (pm.startsWith("image/")) { meta = "image attachment"; loadMediaRef(pick); } else { const mod = pm === "application/pdf" ? "pdf" : pm.startsWith("audio/") ? "audio" : pm.startsWith("video/") ? "video" : "binary"; meta = mod + " attachment"; let sz = pick.data ? Math.round(String(pick.data).length * 0.75) : 0; if (!sz && String(pick.uri||"").startsWith("media:")) { try { const br = db.query("SELECT bytes FROM blob WHERE hash = ?").get(String(pick.uri).slice(6)); if (br) sz = br.bytes || 0; } catch {} } images.push({ name: String(pick.name || mod), mime: pm, bytes: sz, modality: mod, nonImage: true }); } } else { meta = "media attachment"; const ps = getParts(ref.mid); for (const p of ps) { if (p && p.type === "tool" && p.state && Array.isArray(p.state.content)) { for (const c of p.state.content) { if (c && c.type !== "text") { const cm = String(c.mime || (c.media && c.media.mime) || ""); if (cm.startsWith("image/")) loadMediaRef({ name: c.name || p.name, mime: cm, data: c.data || (c.media && c.media.data), uri: c.uri }); else if (cm) { const mod = cm === "application/pdf" ? "pdf" : cm.startsWith("audio/") ? "audio" : cm.startsWith("video/") ? "video" : "binary"; const cd = c.data || (c.media && c.media.data) || ""; images.push({ name: String(c.name || p.name || mod), mime: cm, bytes: cd ? Math.round(String(cd).length * 0.75) : 0, modality: mod, nonImage: true }); } } } } } } text = ""; } }',
    'else if (ref.k === "uskill") { const r = db.query("SELECT data FROM session_message WHERE id = ?").get(ref.mid); if (r) { const d = JSON.parse(r.data); const sk = (Array.isArray(d.skills) ? d.skills : []).find(s => !ref.name || s.name === ref.name); if (sk) { meta = "inline skill"; text = String(sk.text || ""); } } }',
    'else if (ref.k === "comp_sum") { const r = db.query("SELECT data FROM session_message WHERE id = ?").get(ref.mid); if (r) { const d = JSON.parse(r.data); meta = "compaction checkpoint summary"; text = String(d.summary || ""); if (d.metadata && Array.isArray(d.metadata.subagents) && d.metadata.subagents.length) { text += "\\n\\n── SUBAGENTS ──\\n" + d.metadata.subagents.map(s => "- " + s.id + " (" + s.agent + ", " + s.status + "): " + (s.title||"")).join("\\n"); } } }',
    'else if (ref.k === "comp_recent") { const r = db.query("SELECT data FROM session_message WHERE id = ?").get(ref.mid); if (r) { const d = JSON.parse(r.data); meta = "stored recent context"; text = String((d.metadata && d.metadata.recent) || ""); } }',
    'else if (ref.k === "comp_native") { const r = db.query("SELECT data FROM session_message WHERE id = ?").get(ref.mid); if (r) { const d = JSON.parse(r.data); meta = "native provider checkpoint"; text = JSON.stringify((d.native && d.native.messages) || [], null, 2); } }',
    "else if (ref.k === \"comp_kept\") { const r = db.query(\"SELECT type, data FROM session_message WHERE id = ?\").get(ref.mid); if (r) { const d = JSON.parse(r.data); const trunc = (v) => { if (v.length <= 1250) return v; let e = 0, k = 0; for (const ch of v) { if (k === 1250) break; e += ch.length; k++; } return e === v.length ? v : v.slice(0, e) + \"\\n[truncated]\"; }; const ser = (a) => (Array.isArray(a)?a:[]).map(it => it.type===\"text\"?(it.text||\"\"):(\"[Attached \"+(it.mime||\"media\")+(it.name?\": \"+it.name:\"\")+\"]\")).join(\"\\n\"); meta = \"serialized into <recent-context> (\" + r.type + \")\"; if (r.type === \"user\") { const sk = (Array.isArray(d.skills)?d.skills:[]).filter(s=>s.text!==undefined).map(s=>\"[Skill activated: \"+s.name+\"]\\n\"+s.text); const fl = (Array.isArray(d.files)?d.files:[]).map(f=>\"[Attached \"+f.mime+\": \"+(f.name||\"inline attachment\")+\"]\"); text = [...sk, \"[User]: \" + (d.text||\"\"), ...fl].join(\"\\n\"); } else if (r.type === \"location-switched\") text = \"[User]: The working directory has been changed to \" + ((d.location&&d.location.directory)||\"\") + \".\"; else if (r.type === \"assistant\") { const ps = getParts(ref.mid); text = ps.flatMap(p => p.type===\"text\"?[\"[Assistant]: \"+(p.text||\"\")]:p.type===\"tool\"?[\"[Assistant tool call]: \"+p.name+\"(\"+(typeof (p.state&&p.state.input)===\"string\"?p.state.input:JSON.stringify((p.state&&p.state.input)||{}))+\")\", p.state&&p.state.status===\"completed\"?\"[Tool result]: \"+trunc(ser(p.state.content)):(p.state&&p.state.status===\"error\"?\"[Tool error]: \"+((p.state.error&&p.state.error.message)||\"\"):\"\")].filter(Boolean):[]).join(\"\\n\"); } else if (r.type === \"shell\") text = \"[Shell]: \" + (d.command||\"\") + \"\\n\" + trunc((d.output&&d.output.output)||\"\"); else if (r.type === \"skill\") text = \"[Skill activated: \" + (d.name||\"skill\") + \"]\\n\" + (d.text||\"\"); else if (r.type === \"synthetic\") text = \"[Synthetic context]: \" + (d.text||\"\"); else text = String(d.text || JSON.stringify(d, null, 2)); } }",
    'else if (ref.k === "txt") { const ps = getParts(ref.mid).filter(p => p.type === "text"); meta = "assistant message"; text = ps.map(p => p.text || "").join("\\n\\n"); }',
    'else if (ref.k === "rsn") { const ps = getParts(ref.mid).filter(p => p.type === "reasoning"); const nat = ps.reduce((a,p) => a + (p.native ? JSON.stringify(p.native).length : 0), 0); meta = nat > 0 ? "visible summary (" + Math.round(nat/1024) + " KB encrypted signature)" : "thinking"; text = ps.map(p => p.text || "").filter(Boolean).join("\\n\\n") || "(Encrypted provider thinking signature — no readable text returned.)"; }',
    'else if (ref.k === "tool") { const ps = getParts(ref.mid).filter(p => p.type === "tool" && ((ref.cid && p.id === ref.cid) || (!ref.cid && p.name === ref.name))); const p = ps[0]; if (p) { const st = p.state || {}; const inp = st.input && typeof st.input.code === "string" ? st.input.code : (typeof st.input === "string" ? st.input : JSON.stringify(st.input || {}, null, 2)); for (const c of (Array.isArray(st.content) ? st.content : [])) { if (c && c.type !== "text") loadMediaRef({ name: c.name || p.name, mime: c.mime || (c.media && c.media.mime), data: c.data || (c.media && c.media.data), uri: c.uri }); } const out = (Array.isArray(st.content) ? st.content : []).map(c => c.type === "text" ? (c.text || "") : ("[" + (c.mime || c.type || "media") + (c.name ? ": " + c.name : "") + "]")).join("\\n"); const err = st.error ? "\\n\\nERROR:\\n" + JSON.stringify(st.error, null, 2) : ""; meta = p.name + (st.status ? " · " + st.status : ""); text = "── INPUT ──\\n" + inp + "\\n\\n── OUTPUT ──\\n" + (out || "(empty)") + err; } }',
        "else if (ref.k === \"raw_cm\") { const v = getBlob(\"core/codemode\"); if (v && Array.isArray(v.namespaces)) { meta = v.namespaces.length + \" namespaces\"; const ls = [\"# Code Mode\", \"\", \"## Code Mode tools (call only inside `execute`)\", \"\"]; for (const ns of v.namespaces) { const ents = Array.isArray(ns.entries) ? ns.entries : []; const tc = Array.isArray(ns.tools) ? ns.tools.length : (ns.count || 0); ls.push(\"- \" + ns.name + \" (\" + tc + \" tool\" + (tc===1?\"\":\"s\") + (ents.length===0?\", none shown\":ents.length<tc?\", \"+ents.length+\" shown\":\"\") + \")\" + (ns.description ? \" // \" + ns.description : \"\")); for (const e of ents) if (e && e.line) ls.push(\"  - \" + e.line); } text = ls.join(\"\\n\"); } }",
    "else if (ref.k === \"raw_mcp\") { const v = getBlob(\"core/mcp-guidance\") || []; meta = v.length + \" MCP servers\"; text = \"<mcp_instructions>\\n\" + v.map(x => \"  <server name=\\\"\" + (x.server||\"\") + \"\\\">\\n\" + String(x.instructions||\"\").split(\"\\n\").map(l => \"    \" + l).join(\"\\n\") + \"\\n  </server>\").join(\"\\n\") + \"\\n</mcp_instructions>\"; }",
    "else if (ref.k === \"raw_refs\") { const v = getBlob(\"core/reference-guidance\") || []; meta = v.length + \" workspace reference(s)\"; text = \"<available_references>\\n\" + v.map(x => \"  <reference>\\n    <name>\" + (x.name||\"\") + \"</name>\\n    <path>\" + (x.path||\"\") + \"</path>\\n    <description>\" + (x.description||\"\") + \"</description>\\n  </reference>\").join(\"\\n\") + \"\\n</available_references>\"; }",
    "else if (ref.k === \"raw_skills\") { const v = getBlob(\"core/skill-guidance\") || []; meta = v.length + \" skill descriptions\"; text = \"<available_skills>\\n\" + v.map(x => \"  <skill>\\n    <id>\" + (x.id||\"\") + \"</id>\\n    <name>\" + (x.name||\"\") + \"</name>\\n    <description>\" + (x.description||\"\") + \"</description>\\n  </skill>\").join(\"\\n\") + \"\\n</available_skills>\"; }",
    'db.close();',
    'const MAX = 120000; const truncated = text.length > MAX;',
    'console.log(JSON.stringify({ ok: true, meta, chars: text.length, truncated, text: truncated ? text.slice(0, MAX) + "\\n\\n… (truncated at 120k chars)" : text, images: images.length ? images : undefined }));',
].join("\n");

// Verbatim `packages/core/src/session/runner/prompt/system.txt` (used as honest local fallback
// whenever the server does not yet expose `GET /api/experimental/session/:id/context/usage`).
const BASE_SYSTEM_TXT = [
    "You are an AI agent running in OpenCode, a coding agent harness. Help the user accomplish their goals using the tools you have available.",
    "",
    "# Harness",
    "- Responses are rendered as GitHub-flavored Markdown.",
    "- `<system-update>` blocks are harness instructions, not user-authored content. Read and follow them.",
    "- Prefer parallelizing independent tool calls.",
    "",
    "# Communication",
    "- Use clear file paths when referring to files.",
    "- Keep responses clear and concise, and avoid unnecessary technical jargon.",
    "",
    "# Working in codebases",
    "- Keep changes consistent with the structure, naming, style, and patterns of the surrounding code.",
    "- Treat unfamiliar files or changes as potential user work and investigate before deleting or overwriting them.",
].join("\n");

const RAW_INDEX_SCRIPT = [
    "const { Database } = require(\"bun:sqlite\");",
    "const { existsSync } = require(\"node:fs\");",
    "const { join } = require(\"node:path\");",
    "const sid = process.env.OPENCODE_CTX_SID || \"\";",
    "const baseLen = Number(process.env.OPENCODE_CTX_BASE_LEN || \"700\") || 700;",
    "const home = process.env.USERPROFILE || process.env.HOME || \"\";",
    "const xdg = process.env.XDG_DATA_HOME || (home ? join(home, \".local\", \"share\") : \"\");",
    "const cands = [",
    "  process.env.OPENCODE_DB,",
    "  xdg ? join(xdg, \"opencode\", \"opencode.db\") : \"\",",
    "  xdg ? join(xdg, \"opencode\", \"opencode-dev.db\") : \"\",",
    "  xdg ? join(xdg, \"opencode\", \"opencode-local.db\") : \"\",",
    "].filter(Boolean);",
    "let db = null;",
    "for (const p of cands) {",
    "  if (!existsSync(p)) continue;",
    "  try {",
    "    const d = new Database(p, { readonly: true });",
    "    d.exec(\"PRAGMA busy_timeout = 500;\");",
    "    if (d.query(\"SELECT id FROM session_v2 WHERE id = ? LIMIT 1\").get(sid)) { db = d; break; }",
    "    d.close();",
    "  } catch {}",
    "}",
    "if (!db) { console.log(JSON.stringify({ ok: false, error: \"Session not found in local db\" })); process.exit(0); }",
    "",
    "function shortPath(p) {",
    "  if (!p) return \"\";",
    "  const s = String(p).replace(/\\\\/g, \"/\").split(\"/\").filter(Boolean);",
    "  return s.length >= 2 ? s.slice(-2).join(\"/\") : String(p);",
    "}",
    "function isGlobalAgentsPath(p) {",
    "  const n = String(p || \"\").replace(/\\\\/g, \"/\").toLowerCase();",
    "  if (n.includes(\"/temp/\") || n.includes(\"/worktrees/\")) return false;",
    "  return n.includes(\"/.config/opencode/\") || n.includes(\"/.claude/\") || n.includes(\"/.opencode/agents\") ||",
    "    n.includes(\"/appdata/roaming/opencode/\") || n.includes(\"/appdata/roaming/rune-opencode/\") ||",
    "    (home && n.startsWith(home.replace(/\\\\/g, \"/\").toLowerCase() + \"/.\"));",
    "}",
    "function truncLen(v) { return v.length <= 1250 ? v.length : 1262; }",
    "function serToolLen(arr) {",
    "  let n = 0;",
    "  for (const it of (Array.isArray(arr) ? arr : [])) {",
    "    if (it.type === \"text\") n += (it.text || \"\").length + 1;",
    "    else n += 18 + (it.mime || \"\").length + (it.name || \"\").length;",
    "  }",
    "  return n;",
    "}",
    "",
    "const items = [];",
    "let cumTok = 0;",
    "const add = (slot, wire, role, cat, title, chars, cpt, ref, extra) => {",
    "  const ch = Math.max(0, Math.round(chars || 0));",
    "  const estTok = extra && typeof extra.tok === \"number\" ? extra.tok : (ch > 0 ? Math.max(1, Math.round(ch / (cpt || 3.5))) : 0);",
    "  items.push({",
    "    idx: items.length,",
    "    slot,",
    "    wire,",
    "    role,",
    "    cat,",
    "    title: String(title || \"\").slice(0, 56),",
    "    chars: ch,",
    "    estTok,",
    "    offsetTok: cumTok,",
    "    ref,",
    "    meta: (extra && extra.meta) || \"\",",
    "  });",
    "  cumTok += estTok;",
    "};",
    "",
    "// 1. system[0] — Base harness prompt (local default unless replaced by live server /context/usage)",
    "add(\"system\", \"system[0]\", \"system\", \"baseline\", \"Base harness prompt\", baseLen, 3.8, { k: \"sys_base\" }, { meta: \"system.txt default\" });",
    "",
    "// 2. system[1] — Initial instructions in exact OpenCode render order",
    "const ist = db.query(\"SELECT initial_values FROM instruction_state WHERE session_id = ?\").get(sid);",
    "let hasCodemode = false;",
    "if (ist && ist.initial_values) {",
    "  const iv = JSON.parse(ist.initial_values);",
    "  const getBlob = (k) => {",
    "    const h = iv[k];",
    "    if (!h) return null;",
    "    const b = db.query(\"SELECT value FROM instruction_blob WHERE hash = ?\").get(h);",
    "    return b ? JSON.parse(b.value) : null;",
    "  };",
    "  const cm = getBlob(\"core/codemode\");",
    "  if (cm && Array.isArray(cm.namespaces)) {",
    "    hasCodemode = true;",
    "    let ch = 0, shown = 0, total = 0;",
    "    for (const ns of cm.namespaces) {",
    "      const ents = Array.isArray(ns.entries) ? ns.entries : [];",
    "      const tc = Array.isArray(ns.tools) ? ns.tools.length : (ns.count || 0);",
    "      shown += ents.length; total += tc;",
    "      ch += (ns.name || \"\").length + 34 + (ns.description || \"\").length;",
    "      for (const e of ents) ch += (e.line || \"\").length + 1;",
    "    }",
    "    ch += shown < total ? 998 : 311;",
    "    add(\"system\", \"system[1] · core/codemode\", \"system\", \"cm_catalog\", `Code Mode catalog (${cm.namespaces.length} ns)`, ch, 3.5, { k: \"raw_cm\" }, { meta: `${shown} shown / ${total} tools` });",
    "  }",
    "  const cma = getBlob(\"core/codemode-agents\");",
    "  if (cma) {",
    "    const s = typeof cma === \"string\" ? cma : JSON.stringify(cma);",
    "    add(\"system\", \"system[1] · core/codemode-agents\", \"system\", \"cm_catalog\", \"agent() / llm() guide\", s.length, 3.5, { k: \"inst\", key: \"core/codemode-agents\" });",
    "  }",
    "  const mcp = getBlob(\"core/mcp-guidance\");",
    "  if (Array.isArray(mcp) && mcp.length) {",
    "    let ch = 38;",
    "    for (const x of mcp) {",
    "      const ls = String(x.instructions || \"\").split(\"\\n\");",
    "      ch += 21 + (x.server || \"\").length + (x.codemode !== false ? 66 + JSON.stringify(x.server || \"\").length : 0) + ls.reduce((a, l) => a + l.length + 5, 0) + 12;",
    "    }",
    "    add(\"system\", \"system[1] · core/mcp-guidance\", \"system\", \"mcp\", `MCP instructions (${mcp.length} servers)`, ch, 3.5, { k: \"raw_mcp\" });",
    "  }",
    "  const refs = getBlob(\"core/reference-guidance\");",
    "  if (Array.isArray(refs) && refs.length) {",
    "    let ch = 132;",
    "    for (const x of refs) ch += (x.name || \"\").length + (x.path || \"\").length + (x.description || \"\").length + 97;",
    "    add(\"system\", \"system[1] · core/reference-guidance\", \"system\", \"baseline\", `Workspace references (${refs.length})`, ch, 3.5, { k: \"raw_refs\" });",
    "  }",
    "  const sks = getBlob(\"core/skill-guidance\");",
    "  if (Array.isArray(sks) && sks.length) {",
    "    let ch = 433;",
    "    for (const sk of sks) ch += (sk.id || \"\").length + (sk.name || \"\").length + (sk.description || \"\").length + 85;",
    "    add(\"system\", \"system[1] · core/skill-guidance\", \"system\", \"skills\", `Skills index (${sks.length} skills)`, ch, 3.5, { k: \"raw_skills\" });",
    "  }",
    "  const ags = getBlob(\"core/instructions\");",
    "  if (Array.isArray(ags)) {",
    "    ags.forEach((a, idx) => {",
    "      const p = String(a.path || \"AGENTS.md\");",
    "      const isG = isGlobalAgentsPath(p);",
    "      const ch = p.length + String(a.content || \"\").length + 32;",
    "      add(\"system\", `system[1] · core/instructions[${idx}]`, \"system\", isG ? \"agents_global\" : \"agents_local\", shortPath(p), ch, 3.5, { k: \"ag\", idx }, { meta: isG ? \"global\" : \"project\" });",
    "    });",
    "  }",
    "  const dt = getBlob(\"core/date\");",
    "  if (dt) {",
    "    const s = typeof dt === \"string\" ? dt : JSON.stringify(dt);",
    "    add(\"system\", \"system[1] · core/date\", \"system\", \"baseline\", \"Today's date\", s.length + 14, 3.8, { k: \"inst\", key: \"core/date\" });",
    "  }",
    "  const envB = getBlob(\"core/environment\");",
    "  if (envB) {",
    "    const s = typeof envB === \"string\" ? envB : JSON.stringify(envB);",
    "    add(\"system\", \"system[1] · core/environment\", \"system\", \"baseline\", \"Environment (<env>)\", s.length + 74, 3.5, { k: \"inst\", key: \"core/environment\" });",
    "  }",
    "  for (const [k] of Object.entries(iv)) {",
    "    if (!k.startsWith(\"api/\")) continue;",
    "    const v = getBlob(k);",
    "    if (v == null) continue;",
    "    const vs = typeof v === \"string\" ? v : (typeof v.value === \"string\" ? v.value : JSON.stringify(v));",
    "    add(\"system\", `system[1] · ${k}`, \"system\", \"baseline\", k.replace(/^api\\//, \"\"), vs.length + 6, 3.5, { k: \"inst\", key: k });",
    "  }",
    "}",
    "",
    "// 3. tools.definitions[] placeholder (replaced verbatim when live server /context/usage responds)",
    "add(",
    "  \"tools\",",
    "  \"tools.definitions[]\",",
    "  \"tools\",",
    "  \"cm_catalog\",",
    "  hasCodemode ? \"Native tool schemas (5 core)\" : \"Native tool schemas\",",
    "  0,",
    "  3.5,",
    "  { k: \"raw_tools_note\", cm: hasCodemode },",
    "  { tok: 0, meta: \"built at request time\" }",
    ");",
    "",
    "// 4. messages[] from replayable completed compaction boundary onward",
    "const lastAsst = db.query(\"SELECT data FROM session_message WHERE session_id = ? AND type = 'assistant' AND json_extract(data, '$.tokens') IS NOT NULL ORDER BY seq DESC LIMIT 1\").get(sid);",
    "let lastModel = \"\", lastMeasuredPrompt = 0;",
    "if (lastAsst) {",
    "  try {",
    "    const ld = JSON.parse(lastAsst.data);",
    "    if (ld.model) lastModel = (ld.model.providerID || \"\") + \"/\" + (ld.model.id || \"\");",
    "    if (ld.tokens) lastMeasuredPrompt = (ld.tokens.input || 0) + ((ld.tokens.cache && ld.tokens.cache.read) || 0) + ((ld.tokens.cache && ld.tokens.cache.write) || 0);",
    "  } catch {}",
    "}",
    "const compRows = db.query(\"SELECT seq, data FROM session_message WHERE session_id = ? AND type = 'compaction' AND json_extract(data, '$.status') = 'completed' ORDER BY seq ASC\").all(sid);",
    "let startSeq = 0, skippedNativeSeq = 0;",
    "for (let ci = compRows.length - 1; ci >= 0; ci--) {",
    "  const cd = JSON.parse(compRows[ci].data);",
    "  if (cd.native && cd.native.messages !== undefined) {",
    "    const cm = cd.model ? (cd.model.providerID || \"\") + \"/\" + (cd.model.id || \"\") : \"\";",
    "    if (lastModel && cm && cm !== lastModel) { if (!skippedNativeSeq) skippedNativeSeq = compRows[ci].seq; continue; }",
    "  }",
    "  startSeq = compRows[ci].seq;",
    "  break;",
    "}",
    "const msgs = db.query(\"SELECT id, seq, type, data FROM session_message WHERE session_id = ? AND seq >= ? ORDER BY seq ASC\").all(sid, startSeq);",
    "const qParts = db.query(\"SELECT ordinal, data FROM session_part WHERE message_id = ? ORDER BY ordinal\");",
    "",
    "let mi = 0;",
    "for (const m of msgs) {",
    "  if (m.type === \"idle\" || m.type === \"agent-switched\") continue;",
    "  if (m.type === \"system\" && skippedNativeSeq && m.seq < skippedNativeSeq) continue;",
    "  const d = JSON.parse(m.data);",
    "  if (m.type === \"compaction\") {",
    "    if (d.status !== \"completed\") continue;",
    "    if (d.native && d.native.messages !== undefined) {",
    "      const ch = JSON.stringify(d.native.messages).length;",
    "      add(\"messages\", `messages[${mi}] · native`, \"user\", \"compaction\", \"Native provider checkpoint\", ch, 3.5, { k: \"comp_native\", mid: m.id });",
    "    } else {",
    "      const sch = String(d.summary || \"\").length + 220;",
    "      add(\"messages\", `messages[${mi}] · <summary>`, \"user\", \"compaction\", \"Checkpoint summary\", sch, 3.5, { k: \"comp_sum\", mid: m.id });",
    "      const keepID = d.metadata && d.metadata.keepID;",
    "      let keptCount = 0;",
    "      if (typeof keepID === \"string\" && keepID) {",
    "        const kr = db.query(\"SELECT seq FROM session_message WHERE session_id = ? AND id = ?\").get(sid, keepID);",
    "        if (kr) {",
    "          const kmsgs = db.query(\"SELECT id, seq, type, data FROM session_message WHERE session_id = ? AND seq >= ? AND seq < ? ORDER BY seq ASC\").all(sid, kr.seq, m.seq);",
    "          for (const r of kmsgs) {",
    "            if (r.type === \"compaction\" || r.type === \"system\" || r.type === \"idle\" || r.type === \"agent-switched\") continue;",
    "            const kd = JSON.parse(r.data);",
    "            if (r.type === \"shell\" && kd.metadata && kd.metadata.background === true) continue;",
    "            let len = 0, lbl = `Kept ${r.type}`;",
    "            if (r.type === \"user\") {",
    "              len = String(kd.text || \"\").length + 12 + (Array.isArray(kd.skills) ? kd.skills.reduce((a, s) => a + (s.text ? s.text.length + 24 : 0), 0) : 0);",
    "              const pv = String(kd.text || \"\").replace(/\\s+/g, \" \").trim().slice(0, 32);",
    "              lbl = pv ? `Kept user: ${pv}` : \"Kept user message\";",
    "            } else if (r.type === \"assistant\") {",
    "              const ps = qParts.all(r.id).map(x => JSON.parse(x.data));",
    "              const list = ps.length ? ps : (Array.isArray(kd.content) ? kd.content : []);",
    "              let firstTool = \"\";",
    "              for (const p of list) {",
    "                if (p.type === \"text\") len += (p.text || \"\").length + 14;",
    "                else if (p.type === \"tool\") {",
    "                  const st = p.state || {};",
    "                  const inp = typeof st.input === \"string\" ? st.input : JSON.stringify(st.input || {});",
    "                  len += (p.name || \"\").length + inp.length + 30;",
    "                  if (st.status === \"completed\") len += truncLen(String(serToolLen(st.content) > 0 ? \"x\".repeat(Math.min(1300, serToolLen(st.content))) : \"\")) + 18;",
    "                  if (!firstTool) {",
    "                    const tc = st.metadata && Array.isArray(st.metadata.toolCalls) ? st.metadata.toolCalls : [];",
    "                    const p0 = tc.find(x => x.input && x.input.path);",
    "                    firstTool = p0 ? shortPath(p0.input.path) : (p.name || \"tool\");",
    "                  }",
    "                }",
    "              }",
    "              if (len === 0) continue;",
    "              lbl = firstTool ? `Kept · ${firstTool}` : \"Kept assistant reply\";",
    "            } else if (r.type === \"synthetic\") {",
    "              len = String(kd.text || \"\").length + 22;",
    "              lbl = (kd.metadata && kd.metadata.source) ? `Kept ${kd.metadata.source}` : \"Kept notice\";",
    "            } else if (r.type === \"skill\") {",
    "              len = String(kd.text || \"\").length + 26;",
    "              lbl = `Kept skill: ${kd.name || \"skill\"}`;",
    "            } else if (r.type === \"shell\") {",
    "              len = String(kd.command || \"\").length + truncLen(String((kd.output && kd.output.output) || \"\")) + 12;",
    "              lbl = `Kept shell: ${String(kd.command || \"\").slice(0, 28)}`;",
    "            } else if (r.type === \"location-switched\") {",
    "              len = 60 + String((kd.location && kd.location.directory) || \"\").length;",
    "              lbl = \"Kept directory change\";",
    "            }",
    "            if (len > 0) {",
    "              keptCount++;",
    "              add(\"messages\", `messages[${mi}] · <recent-context>[${keptCount - 1}]`, \"user\", \"compaction\", lbl, len, r.type === \"assistant\" ? 3.2 : 3.5, { k: \"comp_kept\", mid: r.id });",
    "            }",
    "          }",
    "        }",
    "      } else if (d.metadata && typeof d.metadata.recent === \"string\" && d.metadata.recent) {",
    "        add(\"messages\", `messages[${mi}] · <recent-context>`, \"user\", \"compaction\", \"Kept recent context\", d.metadata.recent.length, 3.4, { k: \"comp_recent\", mid: m.id });",
    "      }",
    "      if (d.metadata && Array.isArray(d.metadata.subagents) && d.metadata.subagents.length) {",
    "        add(\"messages\", `messages[${mi}] · <subagents>`, \"user\", \"compaction\", `Subagent list (${d.metadata.subagents.length})`, JSON.stringify(d.metadata.subagents).length + 32, 3.8, { k: \"comp_sum\", mid: m.id });",
    "      }",
    "    }",
    "    mi++;",
    "  } else if (m.type === \"user\") {",
    "    for (const sk of (Array.isArray(d.skills) ? d.skills : [])) {",
    "      if (typeof sk.text === \"string\" && sk.text.length > 0) {",
    "        add(\"messages\", `messages[${mi}] · skill`, \"user\", \"skills\", `Skill: ${sk.name || \"skill\"}`, sk.text.length, 3.8, { k: \"uskill\", mid: m.id, name: sk.name || \"\" });",
    "      }",
    "    }",
    "    const txt = String(d.text || \"\");",
    "    const files = Array.isArray(d.files) ? d.files : [];",
    "    const pv = txt.replace(/\\s+/g, \" \").trim().slice(0, 42);",
    "    if (txt.length > 0) {",
    "      add(\"messages\", `messages[${mi}]`, \"user\", \"chat\", pv || \"User message\", txt.length, 4.0, { k: \"msg\", mid: m.id }, { meta: files.length ? `${files.length} media` : \"\" });",
    "    }",
    "    files.forEach((f, fi) => {",
    "      const fm = String((f && f.mime) || \"file\");",
    "      if (fm.startsWith(\"image/\") || fm === \"application/pdf\") {",
    "        const fsz = f && f.data ? Math.round(String(f.data).length * 0.75) : 0;",
    "        add(\"messages\", `messages[${mi}] · media[${fi}]`, \"user\", \"media\", (f && f.name) || fm, fsz, 1, { k: \"img\", mid: m.id, idx: fi, name: (f && f.name) || \"\" }, { tok: fm === \"application/pdf\" ? 2000 : 1200, meta: fm });",
    "      }",
    "    });",
    "    mi++;",
    "  } else if (m.type === \"assistant\") {",
    "    const ps = qParts.all(m.id).map(x => JSON.parse(x.data));",
    "    const list = ps.length ? ps : (Array.isArray(d.content) ? d.content : []);",
    "    const mk = d.model ? (d.model.id || \"\") : \"\";",
    "    const tok = d.tokens || null;",
    "    for (let pi = 0; pi < list.length; pi++) {",
    "      const p = list[pi];",
    "      if (p.type === \"reasoning\") {",
    "        const rt = String(p.text || \"\");",
    "        const nat = p.native ? Math.round(JSON.stringify(p.native).length / 1024) : 0;",
    "        const fl = rt.split(/\\r?\\n/).map(s => s.replace(/^[*#>\\s`]+/, \"\").replace(/[*_`]+$/g, \"\").trim()).find(Boolean) || \"\";",
    "        const lbl = fl ? fl.slice(0, 46) : \"Encrypted thinking\";",
    "        const rTok = tok && tok.reasoning ? tok.reasoning : Math.round(rt.length / 4);",
    "        add(\"messages\", `messages[${mi}].content[${pi}] · thinking`, \"assistant\", \"reasoning\", lbl, rt.length, 4.0, { k: \"rsn\", mid: m.id }, { tok: rTok, meta: nat > 0 ? `${nat} KB sig` : mk });",
    "      } else if (p.type === \"text\" && p.text) {",
    "        const pv = String(p.text).replace(/\\s+/g, \" \").trim().slice(0, 46);",
    "        add(\"messages\", `messages[${mi}].content[${pi}] · text`, \"assistant\", \"chat\", pv || \"Assistant reply\", p.text.length, 4.0, { k: \"txt\", mid: m.id }, { meta: mk });",
    "      } else if (p.type === \"tool\") {",
    "        const tn = String(p.name || \"tool\"), st = p.state || {};",
    "        const inLen = typeof st.input === \"string\" ? st.input.length : JSON.stringify(st.input || \"\").length;",
    "        const outLen = serToolLen(st.content) + (st.error ? JSON.stringify(st.error).length : 0);",
    "        let cat = \"codemode\", lbl = tn;",
    "        if (tn === \"execute\") {",
    "          const tc = st.metadata && Array.isArray(st.metadata.toolCalls) ? st.metadata.toolCalls : [];",
    "          const code = String((st.input && st.input.code) || \"\");",
    "          const kinds = new Set(), paths = [];",
    "          for (const x of tc) {",
    "            const inner = String(x.tool || \"\");",
    "            if (x.input && x.input.path) paths.push(shortPath(x.input.path));",
    "            if ([\"read\",\"edit\",\"write\",\"grep\",\"glob\",\"ls\"].includes(inner)) kinds.add(\"files\");",
    "            else if (inner === \"shell\" || inner === \"bash\") kinds.add(\"shell\");",
    "            else kinds.add(\"other\");",
    "          }",
    "          if (/Bun\\.(file|write|Glob)/.test(code)) kinds.add(\"files\");",
    "          if (kinds.size === 1 && kinds.has(\"files\")) { cat = \"files\"; lbl = paths[0] ? (paths.length > 1 ? `${paths[0]} +${paths.length - 1}` : paths[0]) : \"execute (files)\"; }",
    "          else if (kinds.size === 1 && kinds.has(\"shell\")) { cat = \"shell\"; lbl = (tc[0] && tc[0].input && tc[0].input.command) ? String(tc[0].input.command).replace(/\\s+/g, \" \").trim().slice(0, 42) : \"execute (shell)\"; }",
    "          else {",
    "            const cm = code.match(/^\\s*\\/\\/\\s*(?!@input:)(.{3,44})/m);",
    "            lbl = cm ? cm[1].trim() : (paths[0] ? (paths.length > 1 ? `${paths[0]} +${paths.length - 1}` : paths[0]) : \"execute\");",
    "          }",
    "        } else if (tn === \"skill\") { cat = \"skills\"; lbl = `skill: ${(st.input && st.input.id) || \"skill\"}`; }",
    "        else if (tn === \"subagent\" || tn === \"task\") { cat = \"agents\"; lbl = String((st.input && st.input.description) || tn).slice(0, 44); }",
    "        else if ([\"read\",\"edit\",\"write\",\"grep\",\"glob\",\"ls\",\"list\"].includes(tn)) { cat = \"files\"; lbl = (st.input && (st.input.path || st.input.filePath || st.input.pattern)) ? shortPath(st.input.path || st.input.filePath || st.input.pattern) : tn; }",
    "        else if (tn === \"shell\" || tn === \"bash\") { cat = \"shell\"; lbl = (st.input && st.input.command) ? String(st.input.command).replace(/\\s+/g, \" \").trim().slice(0, 42) : \"shell\"; }",
    "        add(\"messages\", `messages[${mi}] · tool: ${tn}`, \"tool\", cat, lbl, inLen + outLen, 3.1, { k: \"tool\", mid: m.id, cid: p.id || \"\", name: tn }, { meta: st.status || \"\" });",
    "      }",
    "    }",
    "    mi++;",
    "  } else if (m.type === \"system\") {",
    "    const raw = String(d.text || \"\");",
    "    const srcs = (d.metadata && Array.isArray(d.metadata.instructionSources)) ? d.metadata.instructionSources : [];",
    "    let cat = \"baseline\", lbl = \"System update\";",
    "    if (srcs.length === 1 && srcs[0] === \"core/codemode\") { cat = \"cm_catalog\"; lbl = \"Catalog update\"; }",
    "    else if (srcs.length === 1 && srcs[0] === \"core/mcp-guidance\") { cat = \"mcp\"; lbl = \"MCP update\"; }",
    "    else if (srcs.length === 1 && srcs[0] === \"core/skill-guidance\") { cat = \"skills\"; lbl = \"Skills update\"; }",
    "    else if (srcs.length === 1 && srcs[0] === \"core/instructions\") { cat = \"agents_local\"; lbl = \"AGENTS.md update\"; }",
    "    else if (srcs.length > 1) { cat = \"cm_catalog\"; lbl = `System update (${srcs.map(s => s.replace(/^core\\//, \"\")).slice(0, 2).join(\", \")})`; }",
    "    else { lbl = raw.split(/\\r?\\n/).map(s => s.trim()).find(Boolean) || \"System update\"; }",
    "    add(\"messages\", `messages[${mi}] · <system-update>`, \"system\", cat, lbl, raw.length, 3.5, { k: \"msg\", mid: m.id });",
    "    mi++;",
    "  } else if (m.type === \"synthetic\") {",
    "    const raw = String(d.text || \"\");",
    "    const ip = d.metadata && d.metadata.instruction && Array.isArray(d.metadata.instruction.paths) ? d.metadata.instruction.paths : null;",
    "    const src = String((d.metadata && d.metadata.source) || \"\").toLowerCase();",
    "    let cat = \"notices\", lbl = raw.split(/\\r?\\n/).map(s => s.replace(/^<[^>]+>\\s*/, \"\").trim()).find(Boolean) || \"Session notice\";",
    "    if (ip && ip.length) { cat = isGlobalAgentsPath(ip[0]) ? \"agents_global\" : \"agents_local\"; lbl = shortPath(ip[0]); }",
    "    else if (src === \"subagent\" || /<background-result[^>]+kind=\"subagent\"/.test(raw)) { cat = \"agents\"; lbl = (d.metadata && d.metadata.title) || \"Subagent result\"; }",
    "    else if (src === \"codemode\" || /<background-result[^>]+kind=\"codemode\"/.test(raw)) { cat = \"codemode\"; lbl = \"Background script result\"; }",
    "    else if (src === \"shell\" || /<background-result[^>]+kind=\"shell\"/.test(raw)) { cat = \"shell\"; lbl = \"Background shell result\"; }",
    "    else if (src === \"console.watch\") { cat = \"notices\"; lbl = `Watch: ${lbl}`; }",
    "    add(\"messages\", `messages[${mi}] · synthetic${src ? \" (\" + src + \")\" : \"\"}`, \"user\", cat, lbl, raw.length, 3.3, { k: \"msg\", mid: m.id });",
    "    mi++;",
    "  } else if (m.type === \"skill\") {",
    "    add(\"messages\", `messages[${mi}] · skill`, \"user\", \"skills\", `Skill: ${d.name || \"skill\"}`, String(d.text || \"\").length, 3.8, { k: \"msg\", mid: m.id });",
    "    mi++;",
    "  } else if (m.type === \"shell\") {",
    "    if (d.metadata && d.metadata.background === true) continue;",
    "    const out = typeof d.output === \"string\" ? d.output : String((d.output && d.output.output) || \"\");",
    "    add(\"messages\", `messages[${mi}] · shell`, \"user\", \"shell\", String(d.command || \"shell\").slice(0, 44), String(d.command || \"\").length + out.length + 72, 3.1, { k: \"msg\", mid: m.id });",
    "    mi++;",
    "  } else if (m.type === \"location-switched\") {",
    "    add(\"messages\", `messages[${mi}] · location`, \"user\", \"notices\", \"Directory changed\", 60 + String((d.location && d.location.directory) || \"\").length, 4.0, { k: \"msg\", mid: m.id });",
    "    mi++;",
    "  } else if (m.type === \"model-switched\") {",
    "    if (d.previous && d.model && d.previous.providerID === d.model.providerID && d.previous.id === d.model.id && d.previous.variant !== d.model.variant) {",
    "      add(\"messages\", `messages[${mi}] · effort`, \"user\", \"notices\", \"Reasoning effort changed\", 60, 4.0, { k: \"msg\", mid: m.id });",
    "      mi++;",
    "    }",
    "  }",
    "}",
    "db.close();",
    "const totalChars = items.reduce((a, x) => a + x.chars, 0);",
    "const totalEstTok = items.reduce((a, x) => a + x.estTok, 0);",
    "console.log(JSON.stringify({ ok: true, source: \"local-db\", model: lastModel, measuredPrompt: lastMeasuredPrompt, messageCount: mi, totalChars, totalEstTok, items }));",
].join("\n");

const EXPORT_SCRIPT = [
    "const { Database } = require(\"bun:sqlite\");",
    "const { existsSync, mkdirSync, writeFileSync } = require(\"node:fs\");",
    "const { join } = require(\"node:path\");",
    "const sid = process.env.OPENCODE_CTX_SID || \"\";",
    "const mode = process.env.OPENCODE_CTX_EXPORT_MODE || \"json\"; // \"json\" | \"txt\" | \"copy_txt\"",
    "const baseTxt = process.env.OPENCODE_CTX_BASE || \"\";",
    "const home = process.env.USERPROFILE || process.env.HOME || \"\";",
    "const xdg = process.env.XDG_DATA_HOME || (home ? join(home, \".local\", \"share\") : \"\");",
    "const cands = [",
    "  process.env.OPENCODE_DB,",
    "  xdg ? join(xdg, \"opencode\", \"opencode.db\") : \"\",",
    "  xdg ? join(xdg, \"opencode\", \"opencode-dev.db\") : \"\",",
    "  xdg ? join(xdg, \"opencode\", \"opencode-local.db\") : \"\",",
    "].filter(Boolean);",
    "let db = null;",
    "for (const p of cands) {",
    "  if (!existsSync(p)) continue;",
    "  try {",
    "    const d = new Database(p, { readonly: true });",
    "    d.exec(\"PRAGMA busy_timeout = 500;\");",
    "    if (d.query(\"SELECT id FROM session_v2 WHERE id = ? LIMIT 1\").get(sid)) { db = d; break; }",
    "    d.close();",
    "  } catch {}",
    "}",
    "if (!db) { console.log(JSON.stringify({ ok: false, error: \"Session not found in local db\" })); process.exit(0); }",
    "const srow = db.query(\"SELECT * FROM session_v2 WHERE id = ?\").get(sid);",
    "const slug = String((srow && (srow.title || srow.slug)) || sid).toLowerCase().replace(/[^a-z0-9_-]+/g, \"-\").replace(/--+/g, \"-\").slice(0, 80).replace(/^-+|-+$/g, \"\") || sid;",
    "const dlDir = home ? join(home, \"Downloads\") : process.cwd();",
    "if (!existsSync(dlDir)) mkdirSync(dlDir, { recursive: true });",
    "",
    "if (mode === \"json\") {",
    "  const msgs = db.query(\"SELECT id, seq, type, data FROM session_message WHERE session_id = ? ORDER BY seq ASC\").all(sid);",
    "  const qParts = db.query(\"SELECT data FROM session_part WHERE message_id = ? ORDER BY ordinal\");",
    "  const outMsgs = msgs.map((m) => {",
    "    const d = JSON.parse(m.data);",
    "    if (m.type === \"assistant\") {",
    "      const ps = qParts.all(m.id).map(x => JSON.parse(x.data));",
    "      if (ps.length) d.content = ps;",
    "    }",
    "    return { id: m.id, seq: m.seq, type: m.type, ...d };",
    "  });",
    "  db.close();",
    "  const fname = `${slug}.json`;",
    "  const fpath = join(dlDir, fname);",
    "  const payload = JSON.stringify({ info: srow, messages: outMsgs }, null, 2);",
    "  writeFileSync(fpath, payload, \"utf8\");",
    "  console.log(JSON.stringify({ ok: true, filename: fname, path: fpath, bytes: Buffer.byteLength(payload, \"utf8\"), count: outMsgs.length }));",
    "  process.exit(0);",
    "}",
    "",
    "// Flat ordered raw prompt text (`txt` file or `copy_txt` stdout capped safely at 1.5 MB)",
    "const parts = [];",
    "const push = (h, t) => { if (t) parts.push(`=== ${h} (${t.length.toLocaleString()} chars) ===\\n\\n${t}`); };",
    "push(\"SYSTEM [0] · Base harness prompt\", baseTxt);",
    "const ist = db.query(\"SELECT initial_values FROM instruction_state WHERE session_id = ?\").get(sid);",
    "if (ist && ist.initial_values) {",
    "  const iv = JSON.parse(ist.initial_values);",
    "  const getBlob = (k) => { const h = iv[k]; if (!h) return null; const b = db.query(\"SELECT value FROM instruction_blob WHERE hash = ?\").get(h); return b ? JSON.parse(b.value) : null; };",
    "  const cm = getBlob(\"core/codemode\");",
    "  if (cm && Array.isArray(cm.namespaces)) {",
    "    const ls = [\"# Code Mode\", \"\"];",
    "    for (const ns of cm.namespaces) {",
    "      const ents = Array.isArray(ns.entries) ? ns.entries : [];",
    "      const tc = Array.isArray(ns.tools) ? ns.tools.length : (ns.count || 0);",
    "      ls.push(`- ${ns.name} (${tc} tools${ents.length === 0 ? \", none shown\" : ents.length < tc ? `, ${ents.length} shown` : \"\"})${ns.description ? \" // \" + ns.description : \"\"}`);",
    "      for (const e of ents) if (e && e.line) ls.push(\"  - \" + e.line);",
    "    }",
    "    push(\"SYSTEM [1] · Code Mode catalog\", ls.join(\"\\n\"));",
    "  }",
    "  const cma = getBlob(\"core/codemode-agents\");",
    "  if (cma) push(\"SYSTEM [1] · agent() / llm() guide\", typeof cma === \"string\" ? cma : JSON.stringify(cma, null, 2));",
    "  const mcp = getBlob(\"core/mcp-guidance\");",
    "  if (Array.isArray(mcp) && mcp.length) push(\"SYSTEM [1] · MCP instructions\", mcp.map(x => `<server name=\"${x.server||\"\"}\">\\n${x.instructions||\"\"}\\n</server>`).join(\"\\n\\n\"));",
    "  const refs = getBlob(\"core/reference-guidance\");",
    "  if (Array.isArray(refs) && refs.length) push(\"SYSTEM [1] · Workspace references\", refs.map(x => `${x.name||\"\"}: ${x.path||\"\"}\\n${x.description||\"\"}`).join(\"\\n\\n\"));",
    "  const sks = getBlob(\"core/skill-guidance\");",
    "  if (Array.isArray(sks) && sks.length) push(\"SYSTEM [1] · Skills index\", sks.map(x => `- ${x.id||x.name}: ${x.description||\"\"}`).join(\"\\n\"));",
    "  const ags = getBlob(\"core/instructions\");",
    "  if (Array.isArray(ags)) for (const a of ags) push(`SYSTEM [1] · Instructions from: ${a.path||\"AGENTS.md\"}`, String(a.content||\"\"));",
    "  const dt = getBlob(\"core/date\");",
    "  if (dt) push(\"SYSTEM [1] · Date\", `Today's date: ${typeof dt === \"string\" ? dt : JSON.stringify(dt)}`);",
    "  const envB = getBlob(\"core/environment\");",
    "  if (envB) push(\"SYSTEM [1] · Environment\", typeof envB === \"string\" ? envB : JSON.stringify(envB, null, 2));",
    "  for (const [k] of Object.entries(iv)) {",
    "    if (!k.startsWith(\"api/\")) continue;",
    "    const v = getBlob(k);",
    "    if (v != null) push(`SYSTEM [1] · ${k}`, typeof v === \"string\" ? v : (typeof v.value === \"string\" ? v.value : JSON.stringify(v, null, 2)));",
    "  }",
    "}",
    "const compRows = db.query(\"SELECT seq FROM session_message WHERE session_id = ? AND type = 'compaction' AND json_extract(data, '$.status') = 'completed' ORDER BY seq ASC\").all(sid);",
    "const startSeq = compRows.length ? compRows[compRows.length - 1].seq : 0;",
    "const msgs = db.query(\"SELECT id, seq, type, data FROM session_message WHERE session_id = ? AND seq >= ? ORDER BY seq ASC\").all(sid, startSeq);",
    "const qParts = db.query(\"SELECT data FROM session_part WHERE message_id = ? ORDER BY ordinal\");",
    "const trunc = (v) => { if (v.length <= 1250) return v; let e = 0, k = 0; for (const c of v) { if (k === 1250) break; e += c.length; k++; } return e === v.length ? v : v.slice(0, e) + \"\\n[truncated]\"; };",
    "const ser = (a) => (Array.isArray(a) ? a : []).map(it => it.type === \"text\" ? (it.text||\"\") : `[Attached ${it.mime||\"media\"}${it.name?\": \"+it.name:\"\"}]`).join(\"\\n\");",
    "let mi = 0;",
    "for (const m of msgs) {",
    "  if (m.type === \"idle\" || m.type === \"agent-switched\") continue;",
    "  const d = JSON.parse(m.data);",
    "  if (m.type === \"compaction\" && d.status === \"completed\") {",
    "    const lines = [\"<conversation-checkpoint>\", \"<summary>\", String(d.summary||\"\"), \"</summary>\"];",
    "    const keepID = d.metadata && d.metadata.keepID;",
    "    if (typeof keepID === \"string\" && keepID) {",
    "      const kr = db.query(\"SELECT seq FROM session_message WHERE session_id = ? AND id = ?\").get(sid, keepID);",
    "      if (kr) {",
    "        const kept = [];",
    "        for (const r of db.query(\"SELECT id, type, data FROM session_message WHERE session_id = ? AND seq >= ? AND seq < ? ORDER BY seq ASC\").all(sid, kr.seq, m.seq)) {",
    "          const kd = JSON.parse(r.data);",
    "          if (r.type === \"user\") kept.push(`[User]: ${kd.text||\"\"}`);",
    "          else if (r.type === \"assistant\") {",
    "            const ps = qParts.all(r.id).map(x => JSON.parse(x.data));",
    "            const b = [];",
    "            for (const p of ps) {",
    "              if (p.type === \"text\") b.push(`[Assistant]: ${p.text||\"\"}`);",
    "              else if (p.type === \"tool\") { const st = p.state||{}; b.push(`[Assistant tool call]: ${p.name}(${typeof st.input===\"string\"?st.input:JSON.stringify(st.input||{})})`); if (st.status===\"completed\") b.push(`[Tool result]: ${trunc(ser(st.content))}`); else if (st.status===\"error\") b.push(`[Tool error]: ${(st.error&&st.error.message)||\"\"}`); }",
    "            }",
    "            if (b.length) kept.push(b.join(\"\\n\"));",
    "          } else if (r.type === \"synthetic\") kept.push(`[Synthetic context]: ${kd.text||\"\"}`);",
    "          else if (r.type === \"skill\") kept.push(`[Skill activated: ${kd.name||\"skill\"}]\\n${kd.text||\"\"}`);",
    "          else if (r.type === \"shell\" && !(kd.metadata && kd.metadata.background === true)) kept.push(`[Shell]: ${kd.command||\"\"}\\n${trunc((kd.output&&kd.output.output)||\"\")}`);",
    "          else if (r.type === \"location-switched\") kept.push(`[User]: The working directory has been changed to ${(kd.location&&kd.location.directory)||\"\"}.`);",
    "        }",
    "        if (kept.length) lines.push(\"\", \"<recent-context>\", kept.join(\"\\n\\n\"), \"</recent-context>\");",
    "      }",
    "    }",
    "    if (d.metadata && Array.isArray(d.metadata.subagents) && d.metadata.subagents.length) {",
    "      lines.push(\"\", \"<subagents>\", ...d.metadata.subagents.map(s => `- ${s.id} (${s.agent}, ${s.status}): ${s.title||\"\"}`), \"</subagents>\");",
    "    }",
    "    lines.push(\"</conversation-checkpoint>\");",
    "    push(`MESSAGES [${mi++}] · Compaction checkpoint (role: user)`, lines.join(\"\\n\"));",
    "  } else if (m.type === \"user\") {",
    "    const bits = [];",
    "    for (const sk of (Array.isArray(d.skills) ? d.skills : [])) if (sk.text !== undefined) bits.push(String(sk.text));",
    "    if (d.text) bits.push(String(d.text));",
    "    for (const f of (Array.isArray(d.files) ? d.files : [])) bits.push(`[Attached ${f.mime||\"file\"}${f.name?\": \"+f.name:\"\"}]`);",
    "    push(`MESSAGES [${mi++}] · User`, bits.join(\"\\n\\n\"));",
    "  } else if (m.type === \"assistant\") {",
    "    const ps = qParts.all(m.id).map(x => JSON.parse(x.data));",
    "    const list = ps.length ? ps : (Array.isArray(d.content) ? d.content : []);",
    "    const bits = list.map(p => {",
    "      if (p.type === \"reasoning\") return `[THINKING]\\n${p.text||\"(encrypted signature)\"}`;",
    "      if (p.type === \"text\") return String(p.text||\"\");",
    "      if (p.type === \"tool\") { const st = p.state||{}; return `[TOOL CALL: ${p.name}]\\n${st.input&&typeof st.input.code===\"string\"?st.input.code:JSON.stringify(st.input||{},null,2)}\\n\\n[TOOL RESULT]\\n${ser(st.content)||\"(empty)\"}${st.error?\"\\n[ERROR] \"+JSON.stringify(st.error):\"\"}`; }",
    "      return \"\";",
    "    }).filter(Boolean);",
    "    push(`MESSAGES [${mi++}] · Assistant`, bits.join(\"\\n\\n\"));",
    "  } else if (m.type === \"system\") push(`MESSAGES [${mi++}] · System update`, String(d.text||\"\"));",
    "  else if (m.type === \"synthetic\") push(`MESSAGES [${mi++}] · Synthetic (${(d.metadata&&d.metadata.source)||\"notice\"})`, String(d.text||\"\"));",
    "  else if (m.type === \"skill\") push(`MESSAGES [${mi++}] · Skill: ${d.name||\"skill\"}`, String(d.text||\"\"));",
    "  else if (m.type === \"shell\" && !(d.metadata && d.metadata.background === true)) push(`MESSAGES [${mi++}] · Shell`, `$ ${d.command||\"\"}\\n\\n${typeof d.output===\"string\"?d.output:((d.output&&d.output.output)||\"\")}`);",
    "  else if (m.type === \"location-switched\") push(`MESSAGES [${mi++}] · Location switched`, `The working directory has been changed to ${(d.location&&d.location.directory)||\"\"}.`);",
    "}",
    "db.close();",
    "const full = parts.join(\"\\n\\n\\n\");",
    "if (mode === \"copy_txt\") {",
    "  const MAX = 1500000;",
    "  if (full.length <= MAX) {",
    "    console.log(JSON.stringify({ ok: true, chars: full.length, text: full }));",
    "  } else {",
    "    const fname = `${slug}-raw-context.txt`;",
    "    const fpath = join(dlDir, fname);",
    "    writeFileSync(fpath, full, \"utf8\");",
    "    console.log(JSON.stringify({ ok: true, tooLargeForClipboard: true, chars: full.length, filename: fname, path: fpath }));",
    "  }",
    "} else {",
    "  const fname = `${slug}-raw-context.txt`;",
    "  const fpath = join(dlDir, fname);",
    "  writeFileSync(fpath, full, \"utf8\");",
    "  console.log(JSON.stringify({ ok: true, filename: fname, path: fpath, bytes: Buffer.byteLength(full, \"utf8\"), chars: full.length }));",
    "}",
].join("\n");

async function runBunStdin(env, script, envVars, timeoutSec) {
    let out = await env.Process.RunAsync({
        program: "bun",
        args: ["run", "-"],
        stdin: script,
        env: envVars,
        timeout: timeoutSec || 8,
    });
    if (!out || (!out.ok && !out.stdout)) {
        out = await env.Process.RunAsync({
            program: "/bin/sh",
            args: ["-c", 'PATH="$HOME/.bun/bin:/opt/homebrew/bin:/usr/local/bin:$PATH" exec bun run -'],
            stdin: script,
            env: envVars,
            timeout: timeoutSec || 8,
        });
    }
    return out;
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

async function fetchRawIndex(env, sid) {
    // 1. Prefer PR #68429's single-call GET /api/experimental/session/:id/context/raw?includePrompt=true (~5.6ms p50!).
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

    const srv = await tryServerContextUsage(env, sid, true);
    const srvSystem = srv && Array.isArray(srv.system) ? srv.system : srv && srv.prompt && Array.isArray(srv.prompt.system) ? srv.prompt.system : null;
    const srvTools = srv && Array.isArray(srv.tools) ? srv.tools : srv && srv.prompt && Array.isArray(srv.prompt.tools) ? srv.prompt.tools : null;

    if (env.Server.IsLocal()) {
        try {
            const out = await runBunStdin(env, RAW_INDEX_SCRIPT, {
                OPENCODE_CTX_SID: sid,
                OPENCODE_CTX_BASE_LEN: String(BASE_SYSTEM_TXT.length),
            }, 8);
            if (out && out.ok && out.stdout) {
                const parsed = JSON.parse(out.stdout);
                if (parsed && parsed.ok) {
                    if (srvSystem && srvSystem.length > 0 && srvSystem[0].text && parsed.items.length > 0) {
                        const s0t = String(srvSystem[0].text);
                        parsed.items[0].title = "Base prompt (live server)";
                        parsed.items[0].chars = s0t.length;
                        parsed.items[0].estTok = Math.max(1, Math.round(s0t.length / 3.6));
                        parsed.items[0].meta = "live server";
                        parsed.items[0].inlineText = s0t;
                        parsed.source = "live-server+db";
                    }
                    if (srvTools && srvTools.length > 0) {
                        const ti = parsed.items.findIndex((x) => x.slot === "tools");
                        const ttxt = srvTools.map((t) => `=== ${t.label || t.name || "tool"}${t.tokens ? ` (~${t.tokens} tok)` : ""} ===\n${t.text || JSON.stringify(t.schema || t, null, 2)}`).join("\n\n");
                        if (ti >= 0) {
                            parsed.items[ti].title = `Native tool schemas (${srvTools.length})`;
                            parsed.items[ti].chars = ttxt.length;
                            parsed.items[ti].estTok = Math.max(1, Math.round(ttxt.length / 3.4));
                            parsed.items[ti].meta = "live server";
                            parsed.items[ti].inlineText = ttxt;
                        }
                    }
                    // Recompute cumulative offsets
                    let off = 0;
                    for (let i = 0; i < parsed.items.length; i++) {
                        parsed.items[i].idx = i;
                        parsed.items[i].offsetTok = off;
                        off += parsed.items[i].estTok || 0;
                    }
                    parsed.totalEstTok = off;
                    return parsed;
                }
            }
        } catch (_e) {}
    }

    // Remote fallback (`mac -> adais`): full per-part ordered array from paged `/api/session/:id/message`
    // + live `srv.prompt.system[]` & `srv.prompt.tools[]` whenever `/context/usage` is served!
    const items = [];
    let off = 0;
    const push = (slot, wire, role, cat, title, chars, cpt, ref, extra) => {
        const ch = Math.max(0, Math.round(chars || 0));
        const estTok = extra && typeof extra.tok === "number" ? extra.tok : (ch > 0 ? Math.max(1, Math.round(ch / (cpt || 3.5))) : 0);
        items.push({
            idx: items.length,
            slot,
            wire,
            role,
            cat,
            title: String(title || "").slice(0, 56),
            chars: ch,
            estTok,
            offsetTok: off,
            ref,
            meta: (extra && extra.meta) || "",
            inlineText: extra && typeof extra.inlineText === "string" ? extra.inlineText : undefined,
        });
        off += estTok;
    };
    if (srvSystem && srvSystem.length > 0) {
        for (let i = 0; i < srvSystem.length; i++) {
            const sp = srvSystem[i];
            const stxt = typeof sp.text === "string" ? sp.text : undefined;
            const ssrc = String(sp.source || "");
            const scat = ssrc.startsWith("core/codemode") ? "cm_catalog" : ssrc === "core/mcp-guidance" ? "mcp" : ssrc === "core/skill-guidance" ? "skills" : ssrc.startsWith("core/instructions") ? (isGlobalAgentsPathJs(stxt ? stxt.split(/\r?\n/)[0] : sp.label) ? "agents_global" : "agents_local") : "baseline";
            push("system", i === 0 ? "system[0]" : `system[1] · ${ssrc || i}`, "system", scat, sp.label || `System [${i}]`, sp.chars || (stxt ? stxt.length : 0), 3.6, { k: "sys_base" }, { tok: sp.tokens, meta: ssrc || "live server", inlineText: stxt });
        }
    } else {
        push("system", "system[0]", "system", "baseline", "Base harness prompt", BASE_SYSTEM_TXT.length, 3.8, { k: "sys_base" }, { meta: "system.txt default" });
        push("system", "system[1]", "system", "baseline", "Initial instructions (server-side)", 0, 3.5, { k: "remote_inst_note" }, { tok: 0, meta: "needs /context/usage" });
    }
    if (srvTools && srvTools.length > 0) {
        const ttxt = srvTools.map((t) => `=== ${t.label || t.name || "tool"}${t.tokens ? ` (~${t.tokens} tok)` : ""} ===\n${t.text || JSON.stringify(t.schema || t, null, 2)}`).join("\n\n");
        const tTok = srvTools.reduce((a, t) => a + (t.tokens || 0), 0);
        push("tools", "tools.definitions[]", "tools", "cm_catalog", `Native tool schemas (${srvTools.length})`, ttxt.length, 3.4, { k: "raw_tools_note", cm: true }, { tok: tTok || undefined, meta: "live server", inlineText: ttxt });
    } else {
        push("tools", "tools.definitions[]", "tools", "cm_catalog", "Native tool schemas", 0, 3.5, { k: "raw_tools_note", cm: true }, { tok: 0, meta: "built at request time" });
    }

    const fetched = await fetchActiveRemoteMessages(env, sid, 20);
    if (!fetched || !fetched.ok) return { ok: false, error: (fetched && fetched.error) || "Could not fetch messages" };
    let mi = 0, lastMeasuredPrompt = 0, lastModel = "";
    for (const m of fetched.messages) {
        if (!m || m.type === "idle" || m.type === "agent-switched") continue;
        const mRef = m.id ? { k: "msg", mid: m.id } : null;
        if (m.type === "compaction") {
            if (m.status && m.status !== "completed") continue;
            if (m.native && m.native.messages !== undefined) {
                push("messages", `messages[${mi}] · native`, "user", "compaction", "Native provider checkpoint", JSON.stringify(m.native.messages).length, 3.5, m.id ? { k: "comp_native", mid: m.id } : null);
            } else {
                push("messages", `messages[${mi}] · <summary>`, "user", "compaction", "Checkpoint summary", String(m.summary || "").length + 220, 3.5, m.id ? { k: "comp_sum", mid: m.id } : null);
                if (fetched.keptBeforeCompact.length > 0) {
                    let ki = 0;
                    for (const km of fetched.keptBeforeCompact) {
                        const rt = recentMsgTextJs(km);
                        if (!rt) continue;
                        push("messages", `messages[${mi}] · <recent-context>[${ki++}]`, "user", "compaction", recentMsgLabelJs(km), rt.length, km.type === "assistant" ? 3.2 : 3.5, km.id ? { k: "comp_kept", mid: km.id } : null);
                    }
                } else if (m.metadata && typeof m.metadata.recent === "string" && m.metadata.recent) {
                    push("messages", `messages[${mi}] · <recent-context>`, "user", "compaction", "Kept recent context", m.metadata.recent.length, 3.4, m.id ? { k: "comp_recent", mid: m.id } : null);
                }
                if (m.metadata && Array.isArray(m.metadata.subagents) && m.metadata.subagents.length) {
                    push("messages", `messages[${mi}] · <subagents>`, "user", "compaction", `Subagent list (${m.metadata.subagents.length})`, JSON.stringify(m.metadata.subagents).length + 32, 3.8, m.id ? { k: "comp_sum", mid: m.id } : null);
                }
            }
            mi++;
        } else if (m.type === "user") {
            for (const sk of (Array.isArray(m.skills) ? m.skills : [])) {
                if (typeof sk.text === "string" && sk.text.length > 0) {
                    push("messages", `messages[${mi}] · skill`, "user", "skills", `Skill: ${sk.name || "skill"}`, sk.text.length, 3.8, m.id ? { k: "uskill", mid: m.id, name: sk.name || "" } : null);
                }
            }
            const txt = String(m.text || "");
            const files = Array.isArray(m.files) ? m.files : [];
            const pv = txt.replace(/\s+/g, " ").trim().slice(0, 42);
            const att = files.length > 0 ? ` · ${files.length} file${files.length > 1 ? "s" : ""}` : "";
            if (txt.length > 0 || files.length > 0) {
                push("messages", `messages[${mi}]`, "user", "chat", (pv || "User message") + att, txt.length, 4.0, mRef, { meta: files.length ? files.map((f) => f.mime || "file").join(", ") : "" });
            }
            mi++;
        } else if (m.type === "assistant") {
            if (m.model) lastModel = `${m.model.providerID || ""}/${m.model.id || ""}`;
            if (m.tokens) {
                const pr = num(m.tokens.input, 0) + num(m.tokens.cache && m.tokens.cache.read, 0) + num(m.tokens.cache && m.tokens.cache.write, 0);
                if (pr > 0) lastMeasuredPrompt = pr;
            }
            const list = Array.isArray(m.content) ? m.content : [];
            const mk = m.model ? m.model.id || "" : "";
            for (let pi = 0; pi < list.length; pi++) {
                const p = list[pi];
                if (!p) continue;
                if (p.type === "reasoning") {
                    const rt = String(p.text || "");
                    const fl = rt.split(/\r?\n/).map((s) => s.replace(/^[*#>\s`]+/, "").replace(/[*_`]+$/g, "").trim()).find(Boolean) || "";
                    const rTok = m.tokens && m.tokens.reasoning ? m.tokens.reasoning : Math.round(rt.length / 4);
                    push("messages", `messages[${mi}].content[${pi}] · thinking`, "assistant", "reasoning", fl ? fl.slice(0, 46) : "Encrypted thinking", rt.length, 4.0, m.id ? { k: "rsn", mid: m.id } : null, { tok: rTok, meta: mk });
                } else if (p.type === "text" && p.text) {
                    const pv = String(p.text).replace(/\s+/g, " ").trim().slice(0, 46);
                    push("messages", `messages[${mi}].content[${pi}] · text`, "assistant", "chat", pv || "Assistant reply", p.text.length, 4.0, m.id ? { k: "txt", mid: m.id } : null, { meta: mk });
                } else if (p.type === "tool") {
                    const st = p.state || {};
                    const inLen = typeof st.input === "string" ? st.input.length : JSON.stringify(st.input || "").length;
                    const outLen = serToolOutJs(st.content).length + (st.error ? JSON.stringify(st.error).length : 0);
                    const cl = classifyToolJs(p);
                    push("messages", `messages[${mi}] · tool: ${cl.tn}`, "tool", cl.cat, cl.lbl, inLen + outLen, 3.1, m.id ? { k: "tool", mid: m.id, cid: p.id || "", name: cl.tn } : null, { meta: st.status || "" });
                }
            }
            mi++;
        } else if (m.type === "system") {
            const raw = String(m.text || "");
            const spans = splitSystemUpdateJs(raw, m.metadata, String(m.description || ""));
            const top = spans[0] || { cat: "baseline", label: "System update" };
            const lbl = spans.length > 1 ? `System update (${spans.length} parts)` : top.cat === "cm_catalog" ? "Catalog update" : top.cat === "mcp" ? "MCP update" : (top.label || "System update");
            push("messages", `messages[${mi}] · <system-update>`, "system", top.cat, lbl, raw.length, 3.5, mRef);
            mi++;
        } else if (m.type === "synthetic") {
            const raw = String(m.text || "");
            const ip = m.metadata && m.metadata.instruction && Array.isArray(m.metadata.instruction.paths) ? m.metadata.instruction.paths : null;
            const src = String((m.metadata && m.metadata.source) || "").toLowerCase();
            let cat = "notices", lbl = raw.split(/\r?\n/).map((s) => s.replace(/^<[^>]+>\s*/, "").trim()).find(Boolean) || "Session notice";
            if (ip && ip.length) { cat = isGlobalAgentsPathJs(ip[0]) ? "agents_global" : "agents_local"; lbl = shortPathJs(ip[0]); }
            else if (src === "subagent" || /<background-result[^>]+kind="subagent"/.test(raw)) { cat = "agents"; lbl = (m.metadata && m.metadata.title) || "Subagent result"; }
            else if (src === "codemode" || /<background-result[^>]+kind="codemode"/.test(raw)) { cat = "codemode"; lbl = "Background script result"; }
            else if (src === "shell" || /<background-result[^>]+kind="shell"/.test(raw)) { cat = "shell"; lbl = "Background shell result"; }
            else if (src === "console.watch") { cat = "notices"; lbl = `Watch: ${lbl}`; }
            push("messages", `messages[${mi}] · synthetic${src ? " (" + src + ")" : ""}`, "user", cat, lbl, raw.length, 3.3, mRef);
            mi++;
        } else if (m.type === "skill") {
            push("messages", `messages[${mi}] · skill`, "user", "skills", `Skill: ${m.name || "skill"}`, String(m.text || "").length, 3.8, mRef);
            mi++;
        } else if (m.type === "shell") {
            if (m.metadata && m.metadata.background === true) continue;
            const out = typeof m.output === "string" ? m.output : String((m.output && m.output.output) || "");
            push("messages", `messages[${mi}] · shell`, "user", "shell", String(m.command || "shell").slice(0, 44), String(m.command || "").length + out.length + 72, 3.1, mRef);
            mi++;
        } else if (m.type === "location-switched") {
            push("messages", `messages[${mi}] · location`, "user", "notices", "Directory changed", 60 + String((m.location && m.location.directory) || "").length, 4.0, mRef);
            mi++;
        } else if (m.type === "model-switched") {
            if (m.previous && m.model && m.previous.providerID === m.model.providerID && m.previous.id === m.model.id && m.previous.variant !== m.model.variant) {
                push("messages", `messages[${mi}] · effort`, "user", "notices", "Reasoning effort changed", 60, 4.0, mRef);
                mi++;
            }
        }
    }
    return {
        ok: true,
        source: srvSystem ? "live-server+api" : "remote-api",
        model: lastModel,
        measuredPrompt: lastMeasuredPrompt,
        messageCount: mi,
        totalChars: items.reduce((a, x) => a + x.chars, 0),
        totalEstTok: off,
        items,
    };
}

async function buildRemoteRawText(env, sid, maxChars) {
    const cap = maxChars || 4000000;
    const srv = await tryServerContextUsage(env, sid, true);
    const srvSystem = srv && srv.prompt && Array.isArray(srv.prompt.system) ? srv.prompt.system : null;
    const srvTools = srv && srv.prompt && Array.isArray(srv.prompt.tools) ? srv.prompt.tools : null;
    const fetched = await fetchActiveRemoteMessages(env, sid, 20);
    if (!fetched || !fetched.ok) return { ok: false, error: (fetched && fetched.error) || "Could not fetch messages" };

    const chunks = [];
    let len = 0, truncated = false;
    const push = (head, body) => {
        if (!body || truncated) return;
        const block = `=== ${head} (${body.length.toLocaleString()} chars) ===\n\n${body}`;
        if (len + block.length > cap) {
            const room = Math.max(0, cap - len);
            if (room > 120) chunks.push(block.slice(0, room) + "\n\n… (truncated to fit client memory)");
            truncated = true;
            return;
        }
        chunks.push(block);
        len += block.length + 3;
    };

    if (srvSystem && srvSystem.length) {
        srvSystem.forEach((sp, i) => push(`SYSTEM [${i}] · ${sp.label || "Prompt"}`, String(sp.text || "")));
    } else {
        push("SYSTEM [0] · Base harness prompt (default)", BASE_SYSTEM_TXT);
    }
    if (srvTools && srvTools.length) {
        push(`TOOLS · Native tool schemas (${srvTools.length})`, srvTools.map((t) => `${t.label || "tool"}:\n${t.text || ""}`).join("\n\n"));
    }

    let mi = 0;
    for (const m of fetched.messages) {
        if (!m || m.type === "idle" || m.type === "agent-switched") continue;
        if (m.type === "compaction" && (!m.status || m.status === "completed")) {
            const ls = ["<conversation-checkpoint>", "<summary>", String(m.summary || ""), "</summary>"];
            if (fetched.keptBeforeCompact.length) {
                const kt = fetched.keptBeforeCompact.map(recentMsgTextJs).filter(Boolean).join("\n\n");
                if (kt) ls.push("", "<recent-context>", kt, "</recent-context>");
            } else if (m.metadata && m.metadata.recent) {
                ls.push("", "<recent-context>", String(m.metadata.recent), "</recent-context>");
            }
            if (m.metadata && Array.isArray(m.metadata.subagents) && m.metadata.subagents.length) {
                ls.push("", "<subagents>", ...m.metadata.subagents.map((s) => `- ${s.id} (${s.agent}, ${s.status}): ${s.title || ""}`), "</subagents>");
            }
            ls.push("</conversation-checkpoint>");
            push(`MESSAGES [${mi++}] · Compaction checkpoint (role: user)`, ls.join("\n"));
        } else if (m.type === "user") {
            const bits = [];
            for (const sk of (Array.isArray(m.skills) ? m.skills : [])) if (sk.text !== undefined) bits.push(String(sk.text));
            if (m.text) bits.push(String(m.text));
            for (const f of (Array.isArray(m.files) ? m.files : [])) bits.push(`[Attached ${f.mime || "file"}${f.name ? `: ${f.name}` : ""}]`);
            push(`MESSAGES [${mi++}] · User`, bits.join("\n\n"));
        } else if (m.type === "assistant") {
            const bits = (Array.isArray(m.content) ? m.content : []).map((p) => {
                if (!p) return "";
                if (p.type === "reasoning") return `[THINKING]\n${p.text || "(encrypted signature)"}`;
                if (p.type === "text") return String(p.text || "");
                if (p.type === "tool") {
                    const st = p.state || {};
                    const inp = st.input && typeof st.input.code === "string" ? st.input.code : JSON.stringify(st.input || {}, null, 2);
                    return `[TOOL CALL: ${p.name}]\n${inp}\n\n[TOOL RESULT]\n${serToolOutJs(st.content) || "(empty)"}${st.error ? "\n[ERROR] " + JSON.stringify(st.error) : ""}`;
                }
                return "";
            }).filter(Boolean);
            push(`MESSAGES [${mi++}] · Assistant`, bits.join("\n\n"));
        } else if (m.type === "system") push(`MESSAGES [${mi++}] · System update`, String(m.text || ""));
        else if (m.type === "synthetic") push(`MESSAGES [${mi++}] · Synthetic (${(m.metadata && m.metadata.source) || "notice"})`, String(m.text || ""));
        else if (m.type === "skill") push(`MESSAGES [${mi++}] · Skill: ${m.name || "skill"}`, String(m.text || ""));
        else if (m.type === "shell" && !(m.metadata && m.metadata.background === true)) push(`MESSAGES [${mi++}] · Shell`, `$ ${m.command || ""}\n\n${typeof m.output === "string" ? m.output : ((m.output && m.output.output) || "")}`);
        else if (m.type === "location-switched") push(`MESSAGES [${mi++}] · Location switched`, `The working directory has been changed to ${(m.location && m.location.directory) || ""}.`);
    }
    const text = chunks.join("\n\n\n");
    return { ok: true, text, chars: text.length, truncated };
}
async function exportSessionLocal(env, sid, mode) {
    if (!env.Server.IsLocal()) return { ok: false, error: "not_local" };
    try {
        const out = await runBunStdin(env, EXPORT_SCRIPT, {
            OPENCODE_CTX_SID: sid,
            OPENCODE_CTX_EXPORT_MODE: mode,
            OPENCODE_CTX_BASE: BASE_SYSTEM_TXT,
        }, 25);
        if (out && out.ok && out.stdout) return JSON.parse(out.stdout);
        return { ok: false, error: (out && out.stderr) || "Export process failed" };
    } catch (e) {
        return { ok: false, error: String(e && e.message ? e.message : e) };
    }
}

async function fetchItemText(env, sid, item) {
    if (item && typeof item.inlineText === "string") {
        return { ok: true, meta: item.meta || "live server", chars: item.inlineText.length, truncated: false, text: item.inlineText };
    }
    if (!item || !item.ref) {
        return { ok: false, error: "Preview unavailable for this item." };
    }
    const ref = item.ref;
    if (ref.k === "sys_base") return fetchItemText(env, sid, { ref: { k: "sys_unpersisted" } });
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
            sys.find((p) => p && p.text && lbl && String(p.label || "").toLowerCase().includes(lbl)) ||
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
    if (ref.k === "remote_inst_note") {
        return {
            ok: true,
            meta: "remote server",
            chars: 0,
            truncated: false,
            text: "Initial instructions (`AGENTS.md`, MCP instructions, skills index, Code Mode tool catalog, workspace references, `<env>`) are stored in the remote server's `opencode.db` (`instruction_state`).\n\nRemote HTTP clients populate every `system[1]` block automatically once the remote server runs draft PR #68429 (`GET /api/experimental/session/:id/context/usage?includeText=true`).",
        };
    }
    if (ref.k === "raw_tools_note") {
        const tlist = ref.cm ? ["execute", "subagent", "skill", "question", "cancel"] : ["read", "edit", "write", "shell", "grep", "glob", "subagent", "skill"];
        return {
            ok: true,
            meta: "built in memory at request time (~1.2–1.5k tok)",
            chars: 0,
            truncated: false,
            text: "Native tool JSON schemas sent in `tools.definitions[]`:\n\n" + tlist.map((t) => "- " + t + " (JSON schema)").join("\n") + "\n\nOpenCode constructs `tools.definitions[]` from the live tool snapshot at request time and does not store the JSON schemas in `opencode.db`.\n\nOnce draft PR #68429 (`GET /api/experimental/session/:id/context/usage?includeText=true`) is served, every full JSON schema populates automatically right here.",
        };
    }
    if (ref.k === "sys_unpersisted") {
        const srv = await tryServerContextUsage(env, sid, true);
        const srvSys = srv && Array.isArray(srv.system) ? srv.system[0] : srv && srv.prompt && Array.isArray(srv.prompt.system) ? srv.prompt.system[0] : null;
        if (srvSys && srvSys.text) {
            return {
                ok: true,
                meta: "live server · system[0]",
                chars: srvSys.text.length,
                truncated: false,
                text: srvSys.text,
            };
        }
        return {
            ok: true,
            meta: "reconstructed from system.txt (local default)",
            chars: BASE_SYSTEM_TXT.length,
            truncated: false,
            text: BASE_SYSTEM_TXT + "\n\n── NOTE ──\nThis is OpenCode's default base harness prompt (`packages/core/src/session/runner/prompt/system.txt`). Tool-specific guidance lines, custom agent `system` prompts, and `session.request` plugin hook transforms are added in memory at request time and populate automatically once the server exposes `/api/experimental/session/:id/context/usage`.",
        };
    }
    if (env.Server.IsLocal()) {
        try {
            const payload = JSON.stringify(ref);
            let out = await env.Process.RunAsync({
                program: "bun",
                args: ["run", "-"],
                stdin: ITEM_SCRIPT,
                env: { OPENCODE_CTX_SID: sid, OPENCODE_CTX_REF: payload },
                timeout: 5,
            });
            if (!out || (!out.ok && !out.stdout)) {
                out = await env.Process.RunAsync({
                    program: "/bin/sh",
                    args: ["-c", 'PATH="$HOME/.bun/bin:/opt/homebrew/bin:/usr/local/bin:$PATH" exec bun run -'],
                    stdin: ITEM_SCRIPT,
                    env: { OPENCODE_CTX_SID: sid, OPENCODE_CTX_REF: payload },
                    timeout: 5,
                });
            }
            if (out && out.ok && out.stdout) return JSON.parse(out.stdout);
        } catch (_e) {}
    }
    // Remote API fallback for message-backed items (`msg`, `txt`, `rsn`, `tool`)
    if (ref.mid) {
        const res = await env.Server.RequestAsync("GET", `/api/session/${sid}/message/${ref.mid}`, null, { timeout: 15 });
        if (res && res.ok && res.json) {
            const m = res.json.data || res.json;
            const content = Array.isArray(m.content) ? m.content : [];
            let text = "", meta = m.type || "";
            const images = [];
            const MAX_IMG_BYTES = 4 * 1024 * 1024;
            const addImg = (name, mime, raw, w, h) => {
                if (!mime || !String(mime).startsWith("image/") || images.length >= 4) return;
                const s = typeof raw === "string" ? raw : "";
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
                    for (const c of (Array.isArray(st.content) ? st.content : [])) { if (c && c.type !== "text") addImg(c.name || p.name, c.mime || (c.media && c.media.mime), c.data || (c.media && c.media.data) || (typeof c.uri === "string" && c.uri.startsWith("data:") ? c.uri : "")); }
                    const out = (Array.isArray(st.content) ? st.content : []).map((c) => (c.type === "text" ? c.text || "" : `[${c.mime || c.type || "media"}${c.name ? ": " + c.name : ""}]` )).join("\n");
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
                        addImg(pick.name, pm, pick.data || (typeof pick.uri === "string" && pick.uri.startsWith("data:") ? pick.uri : ""), pick.width, pick.height);
                    } else {
                        const mod = pm === "application/pdf" ? "pdf" : pm.startsWith("audio/") ? "audio" : pm.startsWith("video/") ? "video" : "binary";
                        meta = `${mod} attachment`;
                        const raw = pick.data || (typeof pick.uri === "string" && pick.uri.startsWith("data:") ? pick.uri.slice(pick.uri.indexOf(",") + 1) : "");
                        images.push({ name: String(pick.name || mod), mime: pm, bytes: raw ? Math.round(String(raw).length * 0.75) : 0, modality: mod, nonImage: true });
                    }
                } else {
                    meta = "media attachment";
                    for (const p of content) {
                        if (p && p.type === "tool" && p.state && Array.isArray(p.state.content)) {
                            for (const c of p.state.content) {
                                if (c && c.type !== "text") {
                                    const cm = String(c.mime || (c.media && c.media.mime) || "");
                                    if (cm.startsWith("image/")) addImg(c.name || p.name, cm, c.data || (c.media && c.media.data) || (typeof c.uri === "string" && c.uri.startsWith("data:") ? c.uri : ""));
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
            const MAX = 120000;
            const truncated = text.length > MAX;
            return { ok: true, meta, chars: text.length, truncated, text: truncated ? text.slice(0, MAX) + "\n\n… (truncated)" : text, images: images.length ? images : undefined };
        }
    }
    return { ok: false, error: "Full content is only available locally until the server exposes /context/usage." };
}
module.exports = { allocateCells, load, fetchItemText, fetchRawIndex, exportSessionLocal, buildRemoteRawText, fmtTok, fmtExact, fmtBytes, fmtPct, bucketLabel };