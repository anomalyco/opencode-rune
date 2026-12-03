#!/usr/bin/env node
// 5-second zero-dependency scaffolder for OpenCode (Rune) PsychoScript plugins.
// Runs on Bun or Node.js >= 18.
//
// Usage:
//   bun scripts/new-plugin.mjs <name> [--ts|--js] [--dir <parent-dir>] [--force]

import { copyFileSync, existsSync, mkdirSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const DTS_SOURCE = join(REPO_ROOT, "plugins", "opencode.d.ts");
const CONTRACT_VERSION = "1.15";

function usage() {
  return [
    "Usage:",
    "  bun scripts/new-plugin.mjs <name> [--ts|--js] [--dir <parent-dir>] [--force]",
    "",
    "Options:",
    "  --ts                 Generate a TypeScript plugin (init.ts, default)",
    "  --js                 Generate a JavaScript plugin (init.js)",
    "  --dir <parent-dir>   Parent directory to create <name>/ in (default: ./local-plugins)",
    "  --force              Overwrite an existing plugin directory",
    "  -h, --help           Show this help message",
    "",
    "Examples:",
    "  bun scripts/new-plugin.mjs hello-demo",
    "  bun scripts/new-plugin.mjs hello-demo --ts --dir ./my-plugins",
    "  bun scripts/new-plugin.mjs quick-note --js",
  ].join("\n");
}

function parseArgs(argv) {
  let name = null;
  let lang = "ts";
  let dir = resolve(process.cwd(), "local-plugins");
  let force = false;
  let help = false;

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === "-h" || arg === "--help") {
      help = true;
    } else if (arg === "--ts") {
      lang = "ts";
    } else if (arg === "--js") {
      lang = "js";
    } else if (arg === "--force") {
      force = true;
    } else if (arg === "--dir") {
      const next = argv[++i];
      if (!next) {
        throw new Error("missing value for --dir");
      }
      dir = resolve(next);
    } else if (arg.startsWith("--dir=")) {
      const val = arg.slice("--dir=".length);
      if (!val) {
        throw new Error("missing value for --dir");
      }
      dir = resolve(val);
    } else if (arg.startsWith("-")) {
      throw new Error(`unknown option: ${arg}`);
    } else if (name === null) {
      name = arg;
    } else {
      throw new Error(`unexpected argument: ${arg}`);
    }
  }

  return { name, lang, dir, force, help };
}

function validateId(id) {
  if (!id) {
    throw new Error("missing plugin <name>");
  }
  if (id.length > 64) {
    throw new Error(`plugin id "${id}" exceeds 64 characters`);
  }
  if (!/^[a-z][a-z0-9-]*$/.test(id) || id.endsWith("-") || id.includes("--")) {
    throw new Error(
      `plugin id "${id}" must be lowercase kebab-case (^[a-z][a-z0-9-]*$, no trailing or repeated hyphens)`,
    );
  }
}

function toTitle(id) {
  return id
    .split("-")
    .map((part) => part[0].toUpperCase() + part.slice(1))
    .join(" ");
}

function writeUtf8Lf(filePath, content) {
  const normalized = content.replace(/\r\n/g, "\n");
  writeFileSync(filePath, normalized.endsWith("\n") ? normalized : `${normalized}\n`, "utf8");
}

function makeManifest(id, title, entry) {
  return [
    `id = ${JSON.stringify(id)}`,
    `name = ${JSON.stringify(title)}`,
    `version = "0.1.0"`,
    `description = ${JSON.stringify(`${title} plugin for OpenCode (Rune)`)}`,
    `contract = ${JSON.stringify(CONTRACT_VERSION)}`,
    `entry = ${JSON.stringify(entry)}`,
  ].join("\n");
}

function makeInitTs(id, title) {
  return `import plugin from "@opencode/plugin";
import ui from "@opencode/ui";

interface PluginState {
  clicks: number;
  status: string;
}

export default plugin.defineWindow((ctx) => {
  const { Layout, Toast } = ctx.services;
  const changed = ctx.CreateSignal();
  const state: PluginState = {
    clicks: 0,
    status: "Ready",
  };

  let resetTimer: number | null = null;

  // Clean up pending timers automatically on hot reload or teardown.
  task.signal.addEventListener(
    "abort",
    () => {
      if (resetTimer !== null) {
        clearTimeout(resetTimer);
        resetTimer = null;
      }
    },
    { once: true },
  );

  function triggerPing(): void {
    state.clicks += 1;
    state.status = "Working…";
    changed.Fire();

    if (resetTimer !== null) {
      clearTimeout(resetTimer);
    }
    resetTimer = setTimeout(() => {
      resetTimer = null;
      if (task.signal.aborted) {
        return;
      }
      state.status = "Ready";
      changed.Fire();
      Toast.Success(${JSON.stringify(title)}, \`Completed ping #\${state.clicks}\`);
    }, 350);
  }

  ctx.AddCommand({
    id: "open",
    title: ${JSON.stringify(`Open ${title}`)},
    description: ${JSON.stringify(`Opens the ${title} panel and shows a toast`)},
    group: ${JSON.stringify(title)},
    run: () => {
      Layout.OpenPanel("main");
      Toast.Info(${JSON.stringify(title)}, "Panel opened");
    },
  });

  ctx.AddPanel({
    id: "main",
    title: ${JSON.stringify(title)},
    description: ${JSON.stringify(`Starter panel for ${id}`)},
    icon: "sparkles",
    render: (view) => {
      return view.Memo(
        "panel-body",
        \`\${state.clicks}:\${state.status}\`,
        () =>
          ui.col({ w: "full", h: "full", pad: 16, gap: 12 }, [
            ui.text(${JSON.stringify(title)}, {
              size: 16,
              weight: "semibold",
              color: "text-strong",
            }),
            ui.rich(
              [
                "Plugin ",
                { text: ${JSON.stringify(id)}, mono: true, color: "text-interactive" },
                " is running on contract ",
                { text: ctx.contract, bold: true, mono: true },
                ". Status: ",
                {
                  text: state.status,
                  bold: true,
                  color: state.status === "Ready" ? "status-success" : "status-warning",
                },
                ".",
              ],
              { size: 13, lineHeight: 20, color: "text-base", wrap: true },
            ),
            ui.row({ gap: 8, align: "center" }, [
              ui.button({
                key: "${id}-ping",
                text: \`Run ping (\${state.clicks})\`,
                variant: "contrast",
                onPress: () => {
                  triggerPing();
                },
              }),
              ui.button({
                key: "${id}-log",
                text: "Log status",
                variant: "ghost",
                onPress: () => {
                  console.log(\`[${id}] clicks=\${state.clicks} status=\${state.status}\`);
                  Toast.Info(${JSON.stringify(title)}, "Logged status to Plugin Inspector");
                },
              }),
            ]),
          ]),
      );
    },
  });

  console.log(\`[${id}] loaded on contract \${ctx.contract}\`);
});
`;
}

function makeInitJs(id, title) {
  return `import plugin from "@opencode/plugin";
import ui from "@opencode/ui";

export default plugin.defineWindow((ctx) => {
  const { Layout, Toast } = ctx.services;
  const changed = ctx.CreateSignal();
  const state = {
    clicks: 0,
    status: "Ready",
  };

  /** @type {number | null} */
  let resetTimer = null;

  // Clean up pending timers automatically on hot reload or teardown.
  task.signal.addEventListener(
    "abort",
    () => {
      if (resetTimer !== null) {
        clearTimeout(resetTimer);
        resetTimer = null;
      }
    },
    { once: true },
  );

  function triggerPing() {
    state.clicks += 1;
    state.status = "Working…";
    changed.Fire();

    if (resetTimer !== null) {
      clearTimeout(resetTimer);
    }
    resetTimer = setTimeout(() => {
      resetTimer = null;
      if (task.signal.aborted) {
        return;
      }
      state.status = "Ready";
      changed.Fire();
      Toast.Success(${JSON.stringify(title)}, \`Completed ping #\${state.clicks}\`);
    }, 350);
  }

  ctx.AddCommand({
    id: "open",
    title: ${JSON.stringify(`Open ${title}`)},
    description: ${JSON.stringify(`Opens the ${title} panel and shows a toast`)},
    group: ${JSON.stringify(title)},
    run: () => {
      Layout.OpenPanel("main");
      Toast.Info(${JSON.stringify(title)}, "Panel opened");
    },
  });

  ctx.AddPanel({
    id: "main",
    title: ${JSON.stringify(title)},
    description: ${JSON.stringify(`Starter panel for ${id}`)},
    icon: "sparkles",
    render: (view) => {
      return view.Memo(
        "panel-body",
        \`\${state.clicks}:\${state.status}\`,
        () =>
          ui.col({ w: "full", h: "full", pad: 16, gap: 12 }, [
            ui.text(${JSON.stringify(title)}, {
              size: 16,
              weight: "semibold",
              color: "text-strong",
            }),
            ui.rich(
              [
                "Plugin ",
                { text: ${JSON.stringify(id)}, mono: true, color: "text-interactive" },
                " is running on contract ",
                { text: ctx.contract, bold: true, mono: true },
                ". Status: ",
                {
                  text: state.status,
                  bold: true,
                  color: state.status === "Ready" ? "status-success" : "status-warning",
                },
                ".",
              ],
              { size: 13, lineHeight: 20, color: "text-base", wrap: true },
            ),
            ui.row({ gap: 8, align: "center" }, [
              ui.button({
                key: "${id}-ping",
                text: \`Run ping (\${state.clicks})\`,
                variant: "contrast",
                onPress: () => {
                  triggerPing();
                },
              }),
              ui.button({
                key: "${id}-log",
                text: "Log status",
                variant: "ghost",
                onPress: () => {
                  console.log(\`[${id}] clicks=\${state.clicks} status=\${state.status}\`);
                  Toast.Info(${JSON.stringify(title)}, "Logged status to Plugin Inspector");
                },
              }),
            ]),
          ]),
      );
    },
  });

  console.log(\`[${id}] loaded on contract \${ctx.contract}\`);
});
`;
}

function makeTsconfig(lang) {
  const isJs = lang === "js";
  const cfg = {
    compilerOptions: {
      target: "ES2022",
      module: "Preserve",
      moduleResolution: "Bundler",
      strict: true,
      noEmit: true,
      esModuleInterop: true,
      allowJs: isJs,
      checkJs: isJs,
      lib: ["ES2022"],
      types: [],
    },
    include: ["./opencode.d.ts", isJs ? "./init.js" : "./init.ts", isJs ? "./**/*.js" : "./**/*.ts"],
  };
  return JSON.stringify(cfg, null, 2);
}

function quoteShellPath(p) {
  return /\s/.test(p) ? `"${p}"` : p;
}

function main() {
  let opts;
  try {
    opts = parseArgs(process.argv.slice(2));
  } catch (err) {
    console.error(`error: ${err.message}\n`);
    console.error(usage());
    process.exit(1);
  }

  if (opts.help) {
    console.log(usage());
    process.exit(0);
  }

  try {
    validateId(opts.name);
  } catch (err) {
    console.error(`error: ${err.message}\n`);
    console.error(usage());
    process.exit(1);
  }

  if (!existsSync(DTS_SOURCE)) {
    console.error(`error: missing ambient types at ${DTS_SOURCE}`);
    process.exit(1);
  }

  const targetDir = join(opts.dir, opts.name);
  if (existsSync(targetDir) && !opts.force) {
    console.error(`error: directory already exists: ${targetDir}`);
    console.error("Pass --force to overwrite it.");
    process.exit(1);
  }

  const entry = opts.lang === "ts" ? "init.ts" : "init.js";
  const title = toTitle(opts.name);

  mkdirSync(targetDir, { recursive: true });
  writeUtf8Lf(join(targetDir, "plugin.toml"), makeManifest(opts.name, title, entry));
  writeUtf8Lf(
    join(targetDir, entry),
    opts.lang === "ts" ? makeInitTs(opts.name, title) : makeInitJs(opts.name, title),
  );
  writeUtf8Lf(join(targetDir, "tsconfig.json"), makeTsconfig(opts.lang));
  copyFileSync(DTS_SOURCE, join(targetDir, "opencode.d.ts"));

  console.log(`Created OpenCode plugin "${opts.name}" (${opts.lang.toUpperCase()}) in ${targetDir}`);
  console.log("");
  console.log("Files:");
  console.log(`  - ${join(targetDir, "plugin.toml")}`);
  console.log(`  - ${join(targetDir, entry)}`);
  console.log(`  - ${join(targetDir, "tsconfig.json")}`);
  console.log(`  - ${join(targetDir, "opencode.d.ts")}`);
  console.log("");
  console.log("Next:");
  console.log(`  opencode-desktop --plugin-dir ${quoteShellPath(targetDir)} --plugin-hot`);
}

main();