// OOM-safe session JSON export (local SQLite direct-to-Downloads via `bun`, remote paged HTTP).
// Stays until core adds a streaming `GET /api/session/:id/export` download endpoint.
// Intentionally has ZERO dependency on `./fallback` so `fallback.js` can be deleted cleanly.

const json = require("./json");

const EXPORT_JSON_SCRIPT = [
    'const { Database } = require("bun:sqlite");',
    'const { existsSync, mkdirSync, writeFileSync } = require("node:fs");',
    'const { join } = require("node:path");',
    'const sid = process.env.OPENCODE_CTX_SID || "";',
    'const home = process.env.USERPROFILE || process.env.HOME || "";',
    'const xdg = process.env.XDG_DATA_HOME || (home ? join(home, ".local", "share") : "");',
    "const cands = [",
    "  process.env.OPENCODE_DB,",
    '  xdg ? join(xdg, "opencode", "opencode.db") : "",',
    '  xdg ? join(xdg, "opencode", "opencode-dev.db") : "",',
    '  xdg ? join(xdg, "opencode", "opencode-local.db") : "",',
    "].filter(Boolean);",
    "let db = null;",
    "for (const p of cands) {",
    "  if (!existsSync(p)) continue;",
    "  try {",
    "    const d = new Database(p, { readonly: true });",
    '    d.exec("PRAGMA busy_timeout = 500;");',
    '    if (d.query("SELECT id FROM session_v2 WHERE id = ? LIMIT 1").get(sid)) { db = d; break; }',
    "    d.close();",
    "  } catch {}",
    "}",
    'if (!db) { console.log(JSON.stringify({ ok: false, error: "Session not found in local db" })); process.exit(0); }',
    'const srow = db.query("SELECT * FROM session_v2 WHERE id = ?").get(sid);',
    'const slug = String((srow && (srow.title || srow.slug)) || sid).toLowerCase().replace(/[^a-z0-9_-]+/g, "-").replace(/--+/g, "-").slice(0, 80).replace(/^-+|-+$/g, "") || sid;',
    'const dlDir = home ? join(home, "Downloads") : process.cwd();',
    "if (!existsSync(dlDir)) mkdirSync(dlDir, { recursive: true });",
    'const msgs = db.query("SELECT id, seq, type, data FROM session_message WHERE session_id = ? ORDER BY seq ASC").all(sid);',
    'const qParts = db.query("SELECT data FROM session_part WHERE message_id = ? ORDER BY ordinal");',
    "const outMsgs = msgs.map((m) => {",
    "  const d = JSON.parse(m.data);",
    '  if (m.type === "assistant") {',
    "    const ps = qParts.all(m.id).map((x) => JSON.parse(x.data));",
    "    if (ps.length) d.content = ps;",
    "  }",
    "  return { id: m.id, seq: m.seq, type: m.type, ...d };",
    "});",
    "db.close();",
    "const fname = `${slug}.json`;",
    "const fpath = join(dlDir, fname);",
    "const payload = JSON.stringify({ info: srow, messages: outMsgs }, null, 2);",
    'writeFileSync(fpath, payload, "utf8");',
    'console.log(JSON.stringify({ ok: true, filename: fname, path: fpath, bytes: Buffer.byteLength(payload, "utf8"), count: outMsgs.length }));',
].join("\n");

async function runBunStdin(env, script, envVars, timeoutSec) {
    let out = await env.Process.RunAsync({
        program: "bun",
        args: ["run", "-"],
        stdin: script,
        env: envVars,
        timeout: timeoutSec || 25,
    });
    // macOS/Linux Dock launches omit ~/.bun/bin & /opt/homebrew/bin from PATH.
    if (!out || (!out.ok && !out.stdout)) {
        out = await env.Process.RunAsync({
            program: "/bin/sh",
            args: ["-c", 'PATH="$HOME/.bun/bin:/opt/homebrew/bin:/usr/local/bin:$PATH" exec bun run -'],
            stdin: script,
            env: envVars,
            timeout: timeoutSec || 25,
        });
    }
    return out;
}

async function exportSessionLocal(env, sid) {
    if (!env.Server.IsLocal()) return { ok: false, error: "not_local" };
    try {
        const out = await runBunStdin(env, EXPORT_JSON_SCRIPT, { OPENCODE_CTX_SID: sid }, 25);
        if (out && out.ok && out.stdout) return JSON.parse(out.stdout);
        return { ok: false, error: (out && out.stderr) || "Export process failed" };
    } catch (e) {
        return { ok: false, error: String(e && e.message ? e.message : e) };
    }
}

function exportFilename(info, id) {
    let name = id;
    if (info && typeof info === "object") {
        for (const k of ["title", "slug"]) {
            if (typeof info[k] === "string" && info[k] !== "") { name = info[k]; break; }
        }
    }
    const clean = name.toLowerCase().replace(/[^a-z0-9_-]+/g, "-").replace(/--+/g, "-").slice(0, 250).replace(/^-+|-+$/g, "");
    return `${clean || id}.json`;
}

function startExport(env, sid, bump) {
    if (!sid) return;
    env.state.export = { kind: "exporting", sessionId: sid };
    bump(env);
    task.spawn(async () => {
        const I18n = env.I18n;
        const failed = (err) => {
            env.state.export = { kind: "idle" };
            bump(env);
            env.Toast.Error(I18n.T("export.failed.title"), err && err !== "" ? err : I18n.T("export.failed.description"));
        };
        // Local sessions: stream directly from opencode.db to ~/Downloads via external `bun`
        // so large sessions never exceed the 64 MB plugin VM heap!
        if (env.Server.IsLocal()) {
            const loc = await exportSessionLocal(env, sid);
            if (loc && loc.ok) {
                env.state.export = { kind: "idle" };
                bump(env);
                const mb = loc.bytes >= 1048576 ? `${(loc.bytes / 1048576).toFixed(1)} MB` : `${Math.round(loc.bytes / 1024)} KB`;
                env.Toast.Info("Exported session JSON", `${loc.filename} (${mb}) → Downloads`);
                return;
            }
        }
        // Remote fallback: smaller pages, strip huge base64 strings above 6 MB, skip json.pretty above 1.5 MB
        const res = await env.Server.RequestAsync("GET", `/api/session/${sid}`, null, { timeout: 60 });
        if (!res.ok) return failed(res.error);
        const info = json.member(res.text, "data") || res.text;
        const messages = [];
        let totalLen = (info || "").length;
        let strippedMedia = false;
        let cursor = null;
        const MAX_VM_BYTES = 12 * 1024 * 1024;
        do {
            const path = cursor
                ? `/api/session/${sid}/message?limit=40&cursor=${env.Server.EncodeUri(cursor)}`
                : `/api/session/${sid}/message?limit=40&order=asc`;
            const p = await env.Server.RequestAsync("GET", path, null, { timeout: 60 });
            if (!p.ok) return failed(p.error);
            let txt = json.member(p.text, "data") || "[]";
            if (totalLen + txt.length > 6 * 1024 * 1024) {
                const next = txt.replace(/"(data|uri)"\s*:\s*"[^"]{65536,}"/g, (m, k) => {
                    strippedMedia = true;
                    return `"${k}":"[omitted ${Math.round(m.length / 1024)} KB inline media]"`;
                });
                txt = next;
            }
            for (const item of json.items(txt)) {
                if (totalLen + item.length > MAX_VM_BYTES) {
                    cursor = null;
                    break;
                }
                messages.push(item);
                totalLen += item.length + 1;
            }
            if (totalLen >= MAX_VM_BYTES) break;
            const nxt = p.json && p.json.cursor && p.json.cursor.next;
            cursor = typeof nxt === "string" ? nxt : null;
        } while (cursor !== null);
        const raw = `{"info":${info || "{}"},"messages":[${messages.join(",")}]}`;
        const name = exportFilename(res.json && (res.json.data || res.json), sid);
        const body = raw.length <= 1500000 ? json.pretty(raw) : raw;
        const saved = await env.Workspace.SaveDownloadAsync(name, body);
        env.state.export = { kind: "idle" };
        bump(env);
        if (saved.error) env.Toast.Error(I18n.T("export.failed.title"), saved.error);
        else env.Toast.Info(
            I18n.T("export.success.title"),
            strippedMedia ? `${name} (inline media omitted to fit memory)` : I18n.T("export.success.description", { filename: name })
        );
    });
}

module.exports = { startExport, exportSessionLocal, exportFilename };
