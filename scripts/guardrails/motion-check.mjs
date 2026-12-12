// Enforces structural motion and disclosure invariants across `crates/session-view/src/`:
//   1. Collapse `.h(0.0)` wrapper containers (such as `body-wrap`, `steps-box`, `summary-box`, or
//      any `el()` binding that sets `.h(0.0)` and wraps `.child(`) must use `col()` so `.h(0.0)`
//      acts on the main axis rather than cross-stretching children on Frame 0.
//   2. Animated `.growth(...)` (excluding `GrowthSpec::default()`) paired with `.virtual_rows(`
//      must also call `.whole_rows()` so inner virtualization matches integer-point row stacking.
//   3. `Drum::new(` inside `reasoning_in_row` must set `.pad_y(TRIGGER_INSET)` (or `.pad_y(6.0)`)
//      so its vertical fade window fits flush inside 28 pt disclosure triggers, and disclosure
//      header bindings (`head` / `trigger`) must not apply negative `.mt(-...)`.
//   4. Every `.sticky_top(` in `crates/session-view/src/` must carry an opaque `.fill(` on the
//      same chain or preceding assignment of that binding (opt out with `// motion-check: spacer`).
//
// Add `// motion-check: ok` on the flagged line (or immediately above it) to opt out intentionally.
// Runs on Bun or Node >= 18. Usage: node scripts/guardrails/motion-check.mjs
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { extractBalanced, gitLsFiles, stripRust } from "./rust-scan.mjs";

const root = join(fileURLToPath(new URL("../..", import.meta.url)));

function buildLineIndex(src) {
  const starts = [0];
  for (let i = 0; i < src.length; i++) {
    if (src[i] === "\n") starts.push(i + 1);
  }
  return (idx) => {
    let lo = 0;
    let hi = starts.length - 1;
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if (starts[mid] <= idx) lo = mid;
      else hi = mid - 1;
    }
    return lo + 1;
  };
}

function escapeOk(rawLines, lineNum, extraTag = null) {
  const cur = rawLines[lineNum - 1] ?? "";
  const prev = rawLines[lineNum - 2] ?? "";
  const match = (s) =>
    s.includes("// motion-check: ok") || (extraTag !== null && s.includes(extraTag));
  return match(cur) || match(prev);
}

// Extracts the fluent statement containing `pos` at balanced paren/bracket/brace depth.
function extractStmt(src, pos) {
  let start = pos;
  let dp = 0, db = 0, dk = 0;
  while (start > 0) {
    const c = src[start - 1];
    if (c === ")") dp++;
    else if (c === "(") {
      if (dp === 0) break;
      dp--;
    } else if (c === "}") db++;
    else if (c === "{") {
      if (db === 0) break;
      db--;
    } else if (c === "]") dk++;
    else if (c === "[") {
      if (dk === 0) break;
      dk--;
    } else if (dp === 0 && db === 0 && dk === 0 && c === ";") {
      break;
    }
    start--;
  }
  let end = pos;
  dp = 0; db = 0; dk = 0;
  while (end < src.length) {
    const c = src[end];
    if (c === "(") dp++;
    else if (c === ")") {
      if (dp === 0) break;
      dp--;
    } else if (c === "{") db++;
    else if (c === "}") {
      if (db === 0) break;
      db--;
    } else if (c === "[") dk++;
    else if (c === "]") {
      if (dk === 0) break;
      dk--;
    } else if (dp === 0 && db === 0 && dk === 0 && c === ";") {
      break;
    }
    end++;
  }
  return { text: src.slice(start, end), start, end };
}

function extractFnBody(cleanSrc, fnName) {
  const re = new RegExp(`\\bfn\\s+${fnName}\\b`);
  const m = re.exec(cleanSrc);
  if (!m) return null;
  const openBrace = cleanSrc.indexOf("{", m.index + m[0].length);
  if (openBrace === -1) return null;
  const bal = extractBalanced(cleanSrc, openBrace, "{", "}");
  if (!bal) return null;
  return { body: bal.content, start: openBrace + 1, end: bal.endIdx - 1 };
}

const QUICK_RE = /\.h\s*\(\s*0|body-wrap|\.virtual_rows\s*\(|Drum::new|\.mt\s*\(\s*-|\.sticky_top\s*\(/;
const files = gitLsFiles(root, "crates/session-view/src/*.rs", "crates/session-view/src/**/*.rs");
const violations = [];

for (const rel of files) {
  const abs = join(root, rel);
  if (!existsSync(abs)) continue;
  const raw = readFileSync(abs, "utf8");
  if (!QUICK_RE.test(raw)) continue;
  const clean = stripRust(raw);
  const rawLines = raw.split(/\r?\n/);
  const lineAt = buildLineIndex(clean);

  // Rule 1: `.h(0.0)` collapse wrapper containers must use `col()`, never `el()`.
  {
    const h0Re = /\.h\s*\(\s*0(?:\.0*)?(?:_?f32)?\s*\)/g;
    let m;
    while ((m = h0Re.exec(clean)) !== null) {
      const lineNum = lineAt(m.index);
      if (escapeOk(rawLines, lineNum)) continue;
      const stmt = extractStmt(clean, m.index);
      const hasChild = /\.child(?:ren)?\s*\(/.test(stmt.text);
      const usesEl = /\bel\s*\(\s*\)/.test(stmt.text);
      if (usesEl && hasChild) {
        violations.push(
          `${rel}:${lineNum}: collapse \`.h(0.0)\` wrapper uses \`el()\` instead of \`col()\` (cross-stretches children on Frame 0)`
        );
        continue;
      }
      // Also catch multi-statement wrappers (`let wrap = el()...; let wrap = if closing { wrap.h(0.0) } ...; wrap.child(...)`).
      const recvMatch = clean.slice(Math.max(0, m.index - 40), m.index).match(/\b([a-z_][a-z0-9_]*)\s*$/);
      if (recvMatch) {
        const varName = recvMatch[1];
        const winStart = Math.max(0, m.index - 400);
        const winEnd = Math.min(clean.length, m.index + 300);
        const before = clean.slice(winStart, m.index);
        const after = clean.slice(m.index, winEnd);
        const initEl = new RegExp(`\\blet\\s+(?:mut\\s+)?${varName}\\s*=\\s*el\\s*\\(\\s*\\)`).test(before);
        const wrapsChild = new RegExp(`\\b${varName}\\s*\\.child(?:ren)?\\s*\\(`).test(after) || hasChild;
        if (initEl && wrapsChild) {
          violations.push(
            `${rel}:${lineNum}: collapse \`.h(0.0)\` wrapper \`${varName}\` initialized with \`el()\` instead of \`col()\``
          );
        }
      }
    }
    // Directly guard `body-wrap` key anywhere in session-view.
    const bwRe = /\bel\s*\(\s*\)\s*\.key\s*\(\s*"body-wrap"\s*\)/g;
    while ((m = bwRe.exec(clean)) !== null) {
      const lineNum = lineAt(m.index);
      if (!escapeOk(rawLines, lineNum)) {
        violations.push(`${rel}:${lineNum}: \`body-wrap\` container must use \`col()\`, not \`el()\``);
      }
    }
  }

  // Rule 2: Animated `.growth(...)` + `.virtual_rows(` must chain `.whole_rows()`.
  {
    const vrRe = /\.virtual_rows\s*\(/g;
    let m;
    while ((m = vrRe.exec(clean)) !== null) {
      const lineNum = lineAt(m.index);
      if (escapeOk(rawLines, lineNum)) continue;
      // Inspect the fluent statement and up to ~1200 chars back in the same function for `.growth(` on the same chain/binding.
      const stmt = extractStmt(clean, m.index);
      const growthRe = /\.growth\s*\(/g;
      let gm;
      let animatedGrowth = false;
      let hasWhole = /\.whole_rows\s*\(\s*\)/.test(stmt.text);
      const inspectText = (text) => {
        growthRe.lastIndex = 0;
        while ((gm = growthRe.exec(text)) !== null) {
          const openParen = text.indexOf("(", gm.index);
          const bal = openParen === -1 ? null : extractBalanced(text, openParen, "(", ")");
          const arg = bal ? bal.content.trim() : "";
          if (!/^(?:rune::)?GrowthSpec::default\(\)$/.test(arg)) {
            animatedGrowth = true;
          }
        }
        if (/\.whole_rows\s*\(\s*\)/.test(text)) hasWhole = true;
      };
      inspectText(stmt.text);
      // If `virtual_rows` is called on a previously assigned variable (`stack = stack...virtual_rows(...)`), check its declaration window.
      if (!animatedGrowth) {
        const prefix = clean.slice(Math.max(0, stmt.start - 1800), stmt.start);
        const target = stmt.text.trim().match(/^(?:let\s+(?:mut\s+)?\w+\s*=\s*)?(?:(\w+)\s*=\s*)?(\w+)\s*\./);
        const varName = target?.[2];
        if (varName && varName !== "col" && varName !== "el" && varName !== "row") {
          const declRe = new RegExp(`\\blet\\s+(?:mut\\s+)?${varName}\\b[\\s\\S]*?;`, "g");
          let dm;
          while ((dm = declRe.exec(prefix)) !== null) {
            inspectText(dm[0]);
          }
        }
      }
      if (animatedGrowth && !hasWhole) {
        violations.push(
          `${rel}:${lineNum}: animated \`.growth(...)\` with \`.virtual_rows(\` must call \`.whole_rows()\``
        );
      }
    }
  }

  // Rule 3: `Drum::new(` in `reasoning_in_row` must set `.pad_y(TRIGGER_INSET)` (or `.pad_y(6.0)`),
  // and disclosure header bindings (`head` / `trigger`) must not use negative `.mt(-...)`.
  if (rel === "crates/session-view/src/style.rs") {
    const fnInfo = extractFnBody(clean, "reasoning_in_row");
    if (fnInfo) {
      const drumRe = /\bDrum::new\s*\(/g;
      let m;
      while ((m = drumRe.exec(fnInfo.body)) !== null) {
        const absIdx = fnInfo.start + m.index;
        const lineNum = lineAt(absIdx);
        if (escapeOk(rawLines, lineNum)) continue;
        const stmt = extractStmt(clean, absIdx);
        if (!/\.pad_y\s*\(\s*(?:(?:crate::style::)?TRIGGER_INSET|6(?:\.0*)?(?:_?f32)?)\s*\)/.test(stmt.text)) {
          violations.push(
            `${rel}:${lineNum}: \`Drum\` inside \`reasoning_in_row\` must set \`.pad_y(TRIGGER_INSET)\` so it sits flush inside the 28 pt trigger`
          );
        }
      }
    }
  }
  {
    const negMtRe = /\b(head|trigger)\s*(?:=\s*\1)?[\s\S]{0,80}?\.mt\s*\(\s*-/g;
    let m;
    while ((m = negMtRe.exec(clean)) !== null) {
      const lineNum = lineAt(m.index);
      if (escapeOk(rawLines, lineNum)) continue;
      violations.push(
        `${rel}:${lineNum}: disclosure header \`${m[1]}\` uses negative \`.mt(-...)\` (leaks outside header box)`
      );
    }
  }

  // Rule 4: `.sticky_top(` in `crates/session-view/src/` must have an opaque `.fill(`.
  {
    const stickyRe = /\.sticky_top\s*\(/g;
    let m;
    while ((m = stickyRe.exec(clean)) !== null) {
      const lineNum = lineAt(m.index);
      if (escapeOk(rawLines, lineNum, "// motion-check: spacer")) continue;
      const stmt = extractStmt(clean, m.index);
      let hasFill = /\.fill\s*\(/.test(stmt.text);
      if (!hasFill) {
        const assignMatch = stmt.text.trim().match(/^([a-z_][a-z0-9_]*)\s*=\s*\1\b/);
        if (assignMatch) {
          const varName = assignMatch[1];
          const lookback = clean.slice(Math.max(0, stmt.start - 500), stmt.start);
          const declIdx = lookback.lastIndexOf(`let mut ${varName}`);
          const scope = declIdx >= 0 ? lookback.slice(declIdx) : lookback;
          hasFill = new RegExp(`\\b${varName}\\b[\\s\\S]*?\\.fill\\s*\\(`).test(scope)
            || new RegExp(`let\\s+mut\\s+${varName}\\s*=[^;]*\\.fill\\s*\\(`).test(scope);
        }
      }
      if (!hasFill) {
        violations.push(
          `${rel}:${lineNum}: \`.sticky_top(\` without an opaque \`.fill(\` (add \`.fill(p.bg_base)\` or \`// motion-check: spacer\`)`
        );
      }
    }
  }
}

if (violations.length > 0) {
  console.error("motion-check: structural motion/disclosure violations found:");
  for (const v of violations) console.error(`  ${v}`);
  process.exit(1);
}

console.log(`motion-check: ok (${files.length} files scanned)`);
