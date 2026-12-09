// Prevents private machine hostnames, tailnet literals, CGNAT/Tailscale IPv4 literals, personal
// `/Users/<name>` paths, and machine-specific `hostname` guards from landing in script, config,
// and TypeScript/JavaScript files (`*.sh`, `*.json`, `*.jsonl`, `*.ts`, `*.tsx`, `*.mjs`, `*.cjs`,
// `*.js`, `*.ps1`, `*.py`, and extensionless scripts under `scripts/` or `*/scripts/`).
//
// Allowed generic placeholders:
//   - `*.example.ts.net` (per AGENTS.md convention)
//   - `/Users/demo`, `/Users/runner`, `/Users/Shared` (fixture data, CI runners, macOS shared dir)
//
// Runs on Bun or Node >= 18. Usage: node scripts/guardrails/private-strings.mjs
import { execFileSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(fileURLToPath(new URL("../..", import.meta.url)));
const SELF = "scripts/guardrails/private-strings.mjs";

const SKIP_DIR_RE = /^(?:vendor|target|captures|node_modules)\/|\/(?:node_modules|target)\//;
const TARGET_FILE_RE = /\.(?:sh|json|jsonl|ts|tsx|mjs|cjs|js|ps1|py)$|(?:^|\/)scripts\/[^/]+$/;
const NON_SCRIPT_ASSET_RE = /\.(?:txt|profdata|png|icns|ico|ttf|otf|wav|woff2)$/;

const ALLOWED_USER_DIRS = new Set(["demo", "runner", "shared"]);

// 1. Tailnet hostnames (`<host>.ts.net`, except `*.example.ts.net`).
const TAILNET_RE = /\b[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*\.ts\.net\b/gi;

// 2. CGNAT / Tailscale `100.64.0.0/10` IPv4 literals (`100.64.0.0` - `100.127.255.255`, excluding `100.64.0.0/10` CIDR prose).
const CGNAT_IPV4_RE =
  /(?<![.\d])100\.(?:6[4-9]|[7-9][0-9]|1[01][0-9]|12[0-7])\.(?:25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)\.(?:25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)(?![.\d]|\/10\b)/g;

// 3. Personal `/Users/<name>` or `C:\Users\<name>` home paths.
const USERS_PATH_RE =
  /(?:(?<![A-Za-z0-9_.-])\/Users\/|\b[A-Za-z]:(?:\/|\\+)Users(?:\/|\\+))([A-Za-z0-9_][A-Za-z0-9._-]*)(?=$|[\/\\"'`\s,;)\]}:])/g;

// 4. Machine-specific `hostname` / host-identity checks across shell, JS/TS, Python, and PowerShell.
const HOSTNAME_SUBST_OR_GUARD_RE =
  /\$\(\s*(?:\/usr\/bin\/|\/bin\/)?hostname(?:\s+-[A-Za-z0-9-]+)*\s*\)|`\s*(?:\/usr\/bin\/|\/bin\/)?hostname(?:\s+-[A-Za-z0-9-]+)*\s*`|\$\(\s*uname\s+-n\s*\)|`\s*uname\s+-n\s*`|\bscutil\s+--get\s+(?:ComputerName|LocalHostName|HostName)\b|\bcase\s+(?:\\?["'])?\$\{?HOST(?:NAME)?\}?(?:\\?["'])?\s+in\b|\[\[?\s*(?:\\?["'])?\$\{?HOST(?:NAME)?\}?(?:\\?["'])?\s*(?:=|==|!=|=~)/;
const HOSTNAME_SH_CMD_RE =
  /(?:^|[;|&]\s*)(?:if\s+|elif\s+|!\s*)?(?:\/usr\/bin\/|\/bin\/)?hostname(?:\s+-[A-Za-z0-9-]+)*\s*(?:$|[|;&><])/;
const HOSTNAME_JS_RE =
  /\bos\.hostname\s*\(\s*\)|(?<![.\w$])hostname\s*\(\s*\)|\bimport\s*\{[^}]*\bhostname\b[^}]*\}\s*from\s*["'](?:node:)?os["']|\b(?:process|Bun)\.env\.HOST(?:NAME)?\b|\b(?:spawn|spawnSync|exec|execSync|execFile|execFileSync)\s*\(\s*\[?\s*["'](?:\/usr\/bin\/|\/bin\/)?hostname["']|\$`\s*hostname\b/;
const HOSTNAME_PY_RE = /\bsocket\.gethostname\s*\(|\bplatform\.node\s*\(|\b\.nodename\b/;
const HOSTNAME_PS1_RE = /\$env:COMPUTERNAME\b|\[\s*(?:System\.)?Net\.Dns\s*\]::GetHostName\s*\(/i;

const allFiles = execFileSync(
  "git",
  ["ls-files", "-z", "--cached", "--others", "--exclude-standard"],
  { cwd: root, maxBuffer: 32 * 1024 * 1024 },
)
  .toString("utf8")
  .split("\0")
  .filter(Boolean);

const targetFiles = allFiles
  .filter(
    (f) =>
      f !== SELF &&
      !SKIP_DIR_RE.test(f) &&
      TARGET_FILE_RE.test(f) &&
      !NON_SCRIPT_ASSET_RE.test(f),
  )
  .sort();

const gh = process.env.GITHUB_ACTIONS === "true";
let scanned = 0;
let errors = 0;

function report(file, lineNo, kind, matched, detail, rawLine) {
  const compact = rawLine.trim().replace(/\s+/g, " ").slice(0, 160);
  const msg = `[${kind}] ${detail} (${matched}): ${compact}`;
  console.error(`  ERROR  ${file}:${lineNo}  ${msg}`);
  if (gh) console.log(`::error file=${file},line=${lineNo}::${msg}`);
  errors++;
}

for (const file of targetFiles) {
  const full = join(root, file);
  if (!existsSync(full)) continue;
  const text = readFileSync(full, "utf8");
  scanned++;

  const isShell = file.endsWith(".sh") || /^#!.*\b(?:sh|bash|zsh)\b/.test(text);
  const isJsTs = /\.(?:ts|tsx|mjs|cjs|js)$/.test(file);
  const isPy = file.endsWith(".py") || /^#!.*\bpython[0-9.]*\b/.test(text);
  const isPs1 = file.endsWith(".ps1");

  const lines = text.split(/\r?\n/);
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i];
    const lineNo = i + 1;
    const seenOnLine = new Set();
    const emitOnce = (kind, matched, detail) => {
      const key = `${kind}|${matched}`;
      if (seenOnLine.has(key)) return;
      seenOnLine.add(key);
      report(file, lineNo, kind, matched, detail, line);
    };

    for (const m of line.matchAll(TAILNET_RE)) {
      const host = m[0];
      if (/(?:^|\.)example\.ts\.net$/i.test(host)) continue;
      emitOnce("tailnet", host, "do not commit private *.ts.net hostnames (use *.example.ts.net for placeholders)");
    }

    for (const m of line.matchAll(CGNAT_IPV4_RE)) {
      emitOnce("cgnat-ip", m[0], "do not commit Tailscale/CGNAT 100.64.0.0/10 IP literals");
    }

    for (const m of line.matchAll(USERS_PATH_RE)) {
      const user = m[1];
      if (ALLOWED_USER_DIRS.has(user.toLowerCase())) continue;
      emitOnce("personal-path", m[0], "do not commit personal /Users/<name> home paths (use $HOME, ~, or /Users/demo)");
    }

    const substM = line.match(HOSTNAME_SUBST_OR_GUARD_RE);
    if (substM) {
      emitOnce("hostname-guard", substM[0].trim(), "do not branch on or query machine hostnames in scripts");
    }
    if (isShell) {
      const noComment = line.replace(/^\s*#.*$/, "").replace(/\s+#.*$/, "");
      const shM = noComment.match(HOSTNAME_SH_CMD_RE);
      if (shM) {
        emitOnce("hostname-guard", shM[0].trim(), "do not invoke machine hostname checks in shell scripts");
      }
    }
    if (isJsTs) {
      const noComment = line.replace(/^\s*\/\/.*$/, "");
      const jsM = noComment.match(HOSTNAME_JS_RE);
      if (jsM) {
        emitOnce("hostname-guard", jsM[0].trim(), "do not query machine hostnames in JS/TS scripts");
      }
    }
    if (isPy) {
      const noComment = line.replace(/^\s*#.*$/, "");
      const pyM = noComment.match(HOSTNAME_PY_RE);
      if (pyM) {
        emitOnce("hostname-guard", pyM[0].trim(), "do not query machine hostnames in Python scripts");
      }
    }
    if (isPs1) {
      const noComment = line.replace(/^\s*#.*$/, "");
      const psM = noComment.match(HOSTNAME_PS1_RE);
      if (psM) {
        emitOnce("hostname-guard", psM[0].trim(), "do not query machine hostnames in PowerShell scripts");
      }
    }
  }
}

console.log(`private strings: ${scanned} files checked, errors: ${errors}`);
if (errors > 0) process.exit(1);