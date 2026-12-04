// Guards the three load-bearing timeline/sidebar invalidation surfaces against accidental
// 60 Hz clock reads, whole-projection unkeyed disclosure wipes, and cross-session transcript
// coupling:
//   1. `projection::Global` + `rows` preamble (`crates/session-view/src/timeline/projection.rs`)
//   2. `"timeline-fade"` region inputs (`apps/desktop/src/shell/view/session.rs`)
//   3. `"sidebar-contents"` region inputs (`apps/desktop/src/shell/view/sidebar.rs`)
//
// Every top-level expression feeding those three invalidation keys is listed in
// `scripts/perf-invalidation-allow.txt` (`surface | expr | count | reason`) with exact counts.
// Runs on Bun or Node >= 18. Usage: node scripts/guardrails/timeline-invalidation.mjs [--list]
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { extractBalanced, stripRust } from "./rust-scan.mjs";

const root = join(fileURLToPath(new URL("../..", import.meta.url)));
const LIST = "scripts/perf-invalidation-allow.txt";

const BANNED = [
  { re: /\bclock\b/, why: "60 Hz clock read invalidates the region every frame; use Working::synced_clock or Live tracks" },
  { re: /\bnow_ms\b/, why: "60 Hz wall-clock read invalidates the region every frame; use NOW_MINUTE or NOW_SECOND" },
  { re: /\bInstant::now\b|\bSystemTime::now\b/, why: "wall/monotonic clock read inside region inputs defeats memoization" },
  { re: /\.expanded\s*\(\s*\)\s*\.\s*iter\s*\(\s*\)\s*\.\s*any\b/, why: "unkeyed expanded().iter().any(...) wipes projection across all sessions" },
  { re: /\bfamily_transcript_version\b/, why: "family_transcript_version couples parent timeline rebuilds to child token deltas" },
  { re: /Tracked::version\s*\(\s*&\s*(?:self|s)\.transcripts\b/, why: "global transcripts map version couples unrelated streaming sessions" },
];

function splitTopLevel(src) {
  const items = [];
  let depth = 0;
  let start = 0;
  for (let i = 0; i < src.length; i++) {
    const ch = src[i];
    if (ch === "(" || ch === "[" || ch === "{") depth++;
    else if (ch === ")" || ch === "]" || ch === "}") depth = Math.max(0, depth - 1);
    else if (ch === "," && depth === 0) {
      const piece = src.slice(start, i).trim();
      if (piece) items.push(piece);
      start = i + 1;
    }
  }
  const tail = src.slice(start).trim();
  if (tail) items.push(tail);
  return items;
}

function normalizeExpr(s) {
  return s.replace(/\s+/g, " ").trim();
}

function flattenTupleItems(rawBody) {
  const out = [];
  for (const item of splitTopLevel(rawBody)) {
    const t = item.trim();
    if (t.startsWith("(") && t.endsWith(")")) {
      const inner = extractBalanced(t, 0, "(", ")");
      if (inner && inner.content.length + 2 === t.length) {
        out.push(...flattenTupleItems(inner.content));
        continue;
      }
    }
    out.push(normalizeExpr(t));
  }
  return out;
}

let errors = 0;
const fail = (msg) => {
  console.error(`  ERROR  ${msg}`);
  errors++;
};

const found = new Map(); // "surface | expr" -> count
const record = (surface, expr) => {
  const key = `${surface} | ${expr}`;
  found.set(key, (found.get(key) ?? 0) + 1);
};

function checkBanned(file, label, snippet) {
  for (const rule of BANNED) {
    if (rule.re.test(snippet)) {
      fail(`${file} (${label}): banned pattern ${rule.re} — ${rule.why}`);
    }
  }
}

// 1. projection::Global (`crates/session-view/src/timeline/projection.rs`)
{
  const rel = "crates/session-view/src/timeline/projection.rs";
  const raw = readFileSync(join(root, rel), "utf8");
  const clean = stripRust(raw);
  const fnIdx = clean.indexOf("pub fn rows");
  const globalIdx = clean.indexOf("let global = Global", fnIdx);
  if (fnIdx === -1 || globalIdx === -1) {
    fail(`${rel}: could not locate \`pub fn rows\` / \`let global = Global { ... }\``);
  } else {
    const preamble = clean.slice(fnIdx, globalIdx);
    checkBanned(rel, "rows preamble", preamble);
    const braceOpen = clean.indexOf("{", globalIdx);
    const body = extractBalanced(clean, braceOpen, "{", "}");
    if (!body) {
      fail(`${rel}: unbalanced \`Global { ... }\``);
    } else {
      checkBanned(rel, "Global { ... }", body.content);
      for (const field of splitTopLevel(body.content)) {
        record("projection::Global", normalizeExpr(field));
      }
    }
  }
}

// Helper for `let inputs = (...); ... rune::region_with("<region>", ...)`
function scanRegionInputs(rel, regionName, surfaceLabel) {
  const raw = readFileSync(join(root, rel), "utf8");
  const clean = stripRust(raw);
  const marker = `rune::region_with("${regionName}"`;
  const regIdx = clean.indexOf(marker);
  if (regIdx === -1) {
    fail(`${rel}: could not locate \`${marker}\``);
    return;
  }
  const before = clean.slice(0, regIdx);
  const inputsIdx = before.lastIndexOf("let inputs =");
  if (inputsIdx === -1) {
    fail(`${rel}: could not locate \`let inputs = (...)\` preceding \`${marker}\``);
    return;
  }
  const openParen = clean.indexOf("(", inputsIdx);
  const tuple = extractBalanced(clean, openParen, "(", ")");
  if (!tuple || inputsIdx + openParen === -1) {
    fail(`${rel}: unbalanced \`let inputs = (...)\` for \`${regionName}\``);
    return;
  }
  checkBanned(rel, `${surfaceLabel} inputs`, tuple.content);
  for (const expr of flattenTupleItems(tuple.content)) {
    if (expr === "region_inputs(s, p)") {
      const fnIdx = clean.indexOf("fn region_inputs");
      if (fnIdx === -1) {
        fail(`${rel}: could not locate fn region_inputs referenced by ${surfaceLabel}`);
        continue;
      }
      const fnBrace = clean.indexOf("{", fnIdx);
      const fnBody = fnBrace !== -1 ? extractBalanced(clean, fnBrace, "{", "}") : null;
      if (!fnBody) {
        fail(`${rel}: unbalanced fn region_inputs`);
        continue;
      }
      checkBanned(rel, `${surfaceLabel} region_inputs`, fnBody.content);
      for (const inner of flattenTupleItems(fnBody.content)) {
        record(surfaceLabel, inner);
      }
      continue;
    }
    record(surfaceLabel, expr);
  }
}

scanRegionInputs("apps/desktop/src/shell/view/session.rs", "timeline-fade", "session::timeline-fade");
scanRegionInputs("apps/desktop/src/shell/view/sidebar.rs", "sidebar-contents", "sidebar::sidebar-contents");

if (process.argv.includes("--list")) {
  for (const key of [...found.keys()].sort()) {
    console.log(`${key} | ${found.get(key)} | ?`);
  }
  process.exit(errors > 0 ? 1 : 0);
}

if (!existsSync(join(root, LIST))) {
  fail(`missing ${LIST}`);
} else {
  const listed = new Map();
  readFileSync(join(root, LIST), "utf8")
    .split(/\r?\n/)
    .forEach((line, i) => {
      if (!line.trim() || line.startsWith("#")) return;
      const parts = line.split(" | ");
      if (parts.length < 4) {
        fail(`${LIST}:${i + 1}  expected \`surface | expr | count | reason\`: ${line}`);
        return;
      }
      const surface = parts[0].trim();
      const expr = parts[1].trim();
      const count = Number(parts[2].trim());
      const reason = parts.slice(3).join(" | ").trim();
      if (!Number.isInteger(count) || count < 1) {
        fail(`${LIST}:${i + 1}  invalid count in: ${line}`);
        return;
      }
      if (!reason || reason === "?") {
        fail(`${LIST}:${i + 1}  missing justification for \`${surface} | ${expr}\``);
        return;
      }
      const key = `${surface} | ${expr}`;
      if (listed.has(key)) {
        fail(`${LIST}:${i + 1}  duplicate entry: ${key}`);
        return;
      }
      listed.set(key, count);
    });

  for (const [key, count] of [...found.entries()].sort()) {
    const want = listed.get(key);
    if (want === undefined) {
      fail(`unlisted invalidation input \`${key}\` (count ${count}): verify it cannot tick at 60 Hz or couple unrelated sessions, then add to ${LIST}`);
    } else if (want !== count) {
      fail(`count mismatch for \`${key}\`: found ${count}, ${LIST} says ${want}`);
    }
  }
  for (const key of listed.keys()) {
    if (!found.has(key)) {
      fail(`stale entry in ${LIST}: remove \`${key}\``);
    }
  }
}

console.log(
  `timeline invalidation allow-list: ${found.size} inputs across 3 hot regions, errors: ${errors}`
);
if (errors > 0) process.exit(1);