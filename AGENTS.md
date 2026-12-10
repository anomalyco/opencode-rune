# OpenCode (Rune) (`opencode-rune`)

`anomalyco/opencode-rune` houses **OpenCode (Rune)** (`apps/desktop`, `apps/web`, `apps/installer`) and the shared Rust crates (`crates/*`) that any Rune app can embed by git dependency.

## Layout (Progressive Disclosure)

Start at the top and go deeper only when a feature needs lower-level control. See [`ARCHITECTURE.md`](ARCHITECTURE.md) for the complete crate inventory, dependency graph, and "Which file do I touch?" wiring guide.

- **`plugins/`** (Tier 1 — default): Psychoscript JS plugins (`plugins/*.js`, CommonJS, typed via `plugins/opencode.d.ts`) targeting `opencode-plugin-spec`, hot-reloaded in place with zero Rust edits.
- **`features/`** (Tier 2): decoupled Rust feature crates (`opencode-feature-*`) with zero cross-feature dependencies and non-generic `&mut dyn *Host` boundaries. Scaffold new plugins or features with `scripts/new-feature.sh` (or `pwsh scripts/new-feature.ps1`).
- **`crates/`** (Tier 3): shell kernel (`opencode-kernel`), bottom-layer UI design-system foundation (`opencode-ui`, zero `session-view` dependency), headless runtime (`opencode-runtime`), platform/storage/search/i18n/plugin-runtime libraries, and embeddable crates (`session-view` built on `opencode-ui`, `opencode-code-view`, `opencode-kit`, `rune-parts`, `terminal`, `browser-pane`, `office-preview`, `project-icon`, `hex-client`, `otlp-lite`). Keep `session-view` free of `opencode-desktop`-only window/tab/sidebar assumptions and `opencode-kit` free of app-specific concepts so other Rune apps can embed them directly.
- **`apps/`** (Tier 4):
  - `apps/desktop` (`opencode-desktop`): shared desktop library (`opencode_desktop`) plus thin native binary (`main.rs`), organized into root entry/wiring files and domain folders (`shell/`, `session/`, `workspace/`, `surfaces/`, `dialogs/`, `plugin_host/`, `stories/`). Legacy `App` fields are clustered in `shell/app_state.rs`; new feature state goes in `opencode_kernel::StateSlots` and modal dialogs, Escape layers, commands, and per-frame polls register in `Feature::register`.
  - `apps/web` (`opencode-web`): thin `wasm32`/WebGPU browser entrypoint depending directly on `opencode-desktop` with zero duplicated `features/*` dependencies.
  - `apps/installer` (`opencode-rune-setup`): Windows per-user setup bootstrapper.
  - `apps/desktop-thin` + `apps/desktop-library`: a packaged Windows build is a thin `opencode-desktop.exe` that loads the app from `opencode-desktop.dll` beside it (`apps/installer/scripts/package.ps1`); `cargo run` and the other platforms build the one-file exe of `apps/desktop`.
  - `apps/browser-engine` (`opencode-browser-engine`): standalone out-of-process CEF sidecar bundle, excluded from the Cargo workspace in root `Cargo.toml`.
  - `apps/office-engine` (`opencode-office-engine`): standalone lazy-downloaded BetterOffice + Vello sidecar binary (using `crates/office-preview` and `crates/office-protocol`), excluded from the Cargo workspace in root `Cargo.toml`.

Rune comes from `anomalyco/rune` as a git dependency pinned in the root `Cargo.toml`. Keep every `anomalyco/rune` dependency and patch on the same rev (enforced by `scripts/arch-check.sh`); pin only revs on Rune's `dev` branch and land upstream fixes in `anomalyco/rune` first (convention).

## No tests

Application code only. This repo has no automated tests of any kind, and none get added back (Hona and Kit, Nov 10: "Application code is truth, tests are a poor replica"):

- No unit tests, `#[test]` or `#[cfg(test)]` code, `tests.rs` / `*_tests.rs` files, mocks, fuzzers, golden or snapshot files, motion audits, test benchmarks or CI test steps.
- Don't spend time writing, fixing or running tests. Verify a change by building and running the app (`--fixture`, a story, or live).
- Stories and `--fixture` are app features for looking at the app, not tests: don't turn them into assertions.

## Working here

- **Before pushing (cheap guardrails):** run `scripts/guardrails.sh` (macOS/Linux/Git Bash) or `pwsh scripts/guardrails.ps1` (Windows PowerShell). Requires Bun or Node.js 18+ (no Python) and exits non-zero on any failure. Full rule list and conventions live in [`ARCHITECTURE.md`](ARCHITECTURE.md):
  - `scripts/arch-check.sh`: enforces resolved transitive downward crate layers and zero cycles (`cargo metadata`), zero cross-feature deps, core-crate isolation (temporary exceptions in `scripts/arch-check-exceptions.txt`), core/feature `#![forbid(unsafe_code)]` (including `opencode-platform` and `opencode-plugin-spec`), `<= 10` root `.rs` files in `apps/desktop/src/`, `struct App` `<= 94` effective fields (counting through `shell/app_state.rs` and any `Tracked` wrappers), `apps/web` depending directly on `opencode-desktop` with zero duplicated `features/*` deps, zero automated tests (`#[test]`, `#[cfg(...test...)]`, `tests.rs`, `*_tests.rs`, `*_test.rs`, `tests/`), hard `<= 800`-line cap in `apps/desktop/`, `features/`, and hand-written workspace `crates/`, zero `use crate::*;` wildcards in `apps/desktop/src/`, `opencode-feature-*` naming, workspace manifest completeness, a single `anomalyco/rune` rev pin, and CommonJS built-in Psychoscript JS plugins (no ESM `import`/`export`).
  - `scripts/file-size.sh`: repo-wide line-count monitor and 1,500-line ratchet across every tracked `.rs` file under `apps/`, `crates/`, and `features/` (including `apps/web/`, `apps/installer/`, `apps/browser-engine/`, `crates/browser-pane/`, and generated files outside `arch-check.sh` Rule 8); warns `> 800`, errors `> 1500` unless ratcheted in `scripts/file-size-exceptions.txt`.
  - `scripts/folder-shape.sh`: enforces prefix-family subfolders and folder breadth (`> 40` warn, `> 60` error).
  - `scripts/dialog-size.sh`: every dialog takes an `opencode_ui::dialog::DialogSize` preset (re-exported as `session_view::dialog::DialogSize`; `Normal` 480 × 368, `Large` 680 × 600, `XLarge` 880 × 680; `opencode_ui::widgets::{sized, sized_modal}`, re-exported as `crate::widgets` in `apps/desktop`), never its own width or height.
  - `scripts/tables-check.sh`: checks `apps/desktop/src/stories/order.rs` against `STORY_LIST`, `apps/desktop/src/shell/commands/order.rs` against registered built-in commands, `crates/opencode-i18n/locales/rune/*.json` coverage and unknown keys against `en.json`, and `cargo run -q -p opencode-plugin-spec -- --check` against `contract.json`.
  - `scripts/guardrails/net-trust.mjs`: checks that every HTTPS request and `wss://` socket trusts the OS root store via `crates/net-trust`, and that every `net_trust::agent_config*()` pairs with `net_trust::build_agent(...)` or `connector_for(...)` so clients share one `Arc<rustls::ClientConfig>`.
  - `scripts/guardrails/cursor-allow.mjs`: the pointer's cursor follows the official app element by element (the arrow on controls; another cursor only where official's source gives one). Every `.cursor(...)` call, text link (`.link`) and selectable text (`.selectable`) under `apps/`, `crates/` and `features/` is listed in `scripts/cursor-allow.txt` (`path | kind | count | the official line that justifies it`); a call that is not listed, a count that differs and a stale line all fail.
- **Slow / compile checks (run separately):**
  - `scripts/clippy.sh`: zero clippy diagnostics (`-D warnings`) across the workspace and each feature set that compiles different code.
  - `cargo check -p session-view --examples`: keep `session-view`'s standalone examples building.
  - `pwsh scripts/web.ps1 -Check`: checks the `wasm32` browser build (`opencode-web`) and runs `scripts/web-clock.ts` to keep `std::time::Instant` and `SystemTime::now` out of the browser build.
- Fast local loop & profiles: `scripts/dev-fast.sh` / `pwsh scripts/dev-fast.ps1` with Psychoscript JS `--plugin-hot` (see [`docs/fast-builds.md`](docs/fast-builds.md)); macOS `.app` install via `apps/desktop/scripts/dev.sh` (`apps/desktop/scripts/bundle.sh` / `scripts/mac-app`).
- Convention: keep personal paths (`/Users/<real-name>`), tailnet hostnames (`*.ts.net`, except `*.example.ts.net`), real session IDs, and credentials out of code, scripts, and commits.

## Official app

The official OpenCode desktop app (`https://github.com/anomalyco/opencode`, mostly `packages/app`, `packages/ui`, and `packages/desktop`) is the reference for behaviour.

- **Match it:** when behaviour here differs from it, or a change here would alter what a user sees, read the official source, match it, and cite the file in a comment (e.g. `packages/app/...`).
- **Don't copy bugs:** keep a difference only where the official behaviour is plainly a bug; use judgement and say so in a comment at the site.

## Explicit state machines

No implicit state machines. Any behaviour with modes or phases is an explicit state machine. Examples: lifecycle, connection and reconnect, streaming, send/queue/steer, drag, popovers and menus, focus, dialogs, quit, update, animation, and request/retry.

- **No encoded state:** don't encode state in combinations of `bool`s, `Option`s, timestamps, counters, `dismissed`/`pending`/`loading` flags or high-water marks.
- **Shape:**
  - One `enum State` whose variants carry only the data valid in that state, so illegal states can't be represented.
  - One transition function, `step(&mut State, Event) -> Effects`. Effects (I/O, timers, redraws, focus moves) are returned for the caller to run, not performed inside the transition.
  - Timers and async completions arrive as events.
- **Official machines:** when the official app has a `*-machine.ts` for the same behaviour, match its states and transitions following the rule above.
- **Touched code:** if you touch code that contains an implicit state machine, convert it in the same change.

## Memory & performance guardrails

Keep real OS private memory `<= 200 MB` active (`~100 MB` idle) across Windows `Private WS`, Linux `RssAnon`, and macOS `phys_footprint`. Never fake numbers with `EmptyWorkingSet`, throttle interactive spinners/scroll/drag, evict open sidebar tabs into loading spinners (`0 ms` switch — pack and deduplicate instead), or detach live `workspace_panes.browser` panes before tab close.

- **OS allocators & Metal:**
  - **Windows (`std::alloc::System` / `SegmentHeap`):** run `HeapOptimizeResources` off the UI thread (`optimize_windows_heaps_bg`, `AtomicBool`-guarded, 85 s shared cooldown across active & maintenance sweeps); run `HeapCompact` strictly on all-windows-idle `App::on_rest`.
  - **macOS (`std::alloc::System` / `libmalloc`):** keep allocator choice aligned across `apps/desktop/src/main.rs`, `apps/desktop/layers/base.rs`, `apps/desktop/layers/layers.txt`, and `apps/desktop/scripts/layers.py` (`code_layers`); cap auxiliary windows to 2 Metal drawables; never add persistent `.backdrop_blur()` (breaks `framebufferOnly = true` / AFBC and pins ~42–135 MiB AGX blit slabs — transient overlays only).
  - **Linux (patched `mimalloc` v3.3):** keep patched `mimalloc` (`MADV_DONTNEED`, `250 ms` purge, `16 KiB` commit, `MADV_NOHUGEPAGE`); measure `RssAnon` (`anonymous_resident`, never `VmRSS`); run glibc `malloc_trim(0)` only off the UI thread (`PeriodicPurgeGate`).
- **Hot struct packing & compile-time `size_of` locks:**
  - Preserve 64-bit `const _: () = assert!(size_of::<T>() ...)` locks: `SessionInfo == 160`, `SessionCold == 32`, `SessionMetadata == 8`, `Assistant <= 160`, `Message <= 168`, `Notice <= 136`, `Part <= 40` (`Part::Tool(Box<ToolPart>)`), `ToolPart == 56`, `ToolPayloadInner <= 192`, `ToolSummary <= 112`, `InputScanResult <= 56`, `Model <= 128`, `TextAppendTracker == 8`, `RowSpec <= 64`, `RowContent <= 32`, `TurnRow <= 64`, `FlatCall <= 48`, `TurnDiffFile <= 56`, `RenderedCell == 16`, `Grapheme == 4`, `NetworkHop == 136`, `PackedSpan == 12`.
  - Box cold fields (`Option<Box<*Cold>>`), intern repeated strings (`InternedStr`, `InternedDir`, `InternedToolName`), share `Arc` metadata/catalogs/`Arc<PackedPaths>` (`link_tip::Scope` holds `Weak<PackedPaths>` so closed catalogs release), pack cold off-viewport messages into zstd chunks, bound every cache/collection with active + rest sweeps (`App::on_rest` rarely fires while streaming/animating) plus `shrink_to` hysteresis, and update `retained_bytes()` + `apps/desktop/src/shell/perf/breakdown.rs` when fields change.
- **Plugin VMs, dormancy & native triggers:**
  - Render persistent chrome natively (`context`/`details` `session.header` triggers interleaved via `slot_with_orders`, native `PerfPanel`) waking JS VMs on click (narrow/mobile drawer triggers wake on narrow entry / `MoreEvent::Open`).
  - Boot remembered `ServerSource` plugins (`ssh`, `wsl`) and `pairing` (`keepScreenActive`) `app_half`-only when a cached dormant record exists and frame 0 needs no UI; run legacy setting migrations before `app_half::ensure`; don't let long-lived `Process.Spawn` tunnels pin window VMs (`app_half_busy` stays intact); gate `server_cover` wakes strictly on sources declaring `"cover"`.
  - Keep Command Palette & `/` zero-wake for bundled plugins via `apps/desktop/src/plugin_host/bridge/command_flags.rs` (`NativeFlag`), lazy-load cold plugin sub-modules via cached `require()`, sleep at most 1 VM per sweep (`20 s` cadence, `45 s` cold), evict unused `Precompiler` `State::Ready` bytecode (keeping `Wait::Next`), pin drawn plugin images for maintenance dehydration, call `Script::close_completions()` on teardown, and never call full-panel `handle.Refresh()` on hover.
  - Per-plugin invariants: keep `plugins/updater/app.js` alive on macOS zero-window (`ensure_menubar_halves`, `MENUBAR_EPOCH` + dormant `menubar_sig`, `InstalledNoticeState` dedup); keep `usage` `model_badges`/`go_usage` across `Sleep` with `(server_id, composer_directory)` scoping, authoritative clear on wake, and cleanup on `dormant::forget`/`StartFailed`/reload; guard `goal` (`GoalDormancy`) with `composer_pill_fresh`, `reconnect::down` gate, 10 min TTL, and pre-reconnect `goal.changed` discard; keep `has_native_browser_tabs` pinning `browser` while live browser tabs exist.
- **Tab switching (`Alt+Down`), `Pages`, hover & reconnect:**
  - Never debounce visible tab switching (`0 ms` on single tap and held repeats). On `OpenMode::RapidRepeat`, coalesce only invisible background HTTP/RPC side effects (`PendingRouteSideEffects`, `100 ms` keyed wake) while keeping `window_opened(id)` synchronous before `open_page`, restoring on Escape (`cancel_open`), and gating `session_status.poll` while armed.
  - In `Pages::set_active`, cancel unstarted abandoned `Lane::Foreground` jobs (preserving `had_resident` as `Lane::Resident`), drop abandoned transient retries (native & `wasm32`), clear stale `LaneHealth::Stalled`, clear `Pages::set_active(None)` on server switch, and re-check `active_session` before `prepare_images` on workers.
  - Route hover prefetches through `HoverPrefetch` (`120 ms` untracked debounce) + `tx.live_only()` scroll-hover suppression; reconnect active tab first and stagger background tabs via `BgPacer`.
- **`MediaStore`, `MdStore` & animated media:**
  - Run pixels-only active maintenance (`trim_pixels_maintenance`, keeping `ref_bytes`/`md_bytes` intact for Copy/Save/drag/lightbox; reserve active-server byte eviction for `full_rest`).
  - Never squeeze the incoming tab in `on_tab_switch()` (`protect_frame = true`, `PeerScope::ParkedOnly`); trim after `pages.forget`/`transcript_edits.remove` on tab close; guarantee `>= 1` prepared image on 2×/3× DPI; preserve `last_frame` on `RefSlot::Held`; use `enum ViewingPin` and pin composer `AttachQueue` hashes in `prune_orphaned_ready`.
  - Bump `MdStore::version` on `rest()` demotions/drops, `trim_rest()` drops, cancelled in-flight decodes, and `Slot::Failed` clears so `.link_favicon_key` never pins stale globes; stream animated images `> 4 MiB` via `StreamMotion` on native.
- **Timeline, `Tracked` isolation, Markdown & `RetainedRegion`:**
  - Read cross-session state via `Tracked::untracked` (`TimelineHost::more_above`), skip no-op `Tracked` mutations, and key both row stamps (`stamp_cache`, `KEPT = 8`) and all media/video/gallery/audio/code-link resolvers on the displayed session (`&t.session`), never `active_session_id()`.
  - Never probe `code_block_lang("ui")` in shared stamps (wakes dormant `rune-ui`); scope `shell_output_version` to `Calls`/open `Group` and `now_minute_ms` to `TurnFooter`; thread `TextAppendProof` into `text_scan` and `StreamSourceKey`; enforce `validated_through` + `TRIM_EPOCH` in `table_fmt::stream_cache`; wire all four `rune-kit` Markdown link `*_key` callbacks (`on_link_key`, `link_help_key`, `on_link_secondary_key`, `link_favicon_key`).
  - Use `RetainedRegion` only for isolated high-frequency leaf islands (`PerfPanel`, live terminal grid with `Weak<TerminalSnapshot>` ABA guard and a11y fallback) — never wrap `session`, `timeline-area`, `timeline-fade`, or `composer-dock` (`scroll`/`virtual_rows`/`sticky`/`input` disable `keeps_windows`). Cap ambient decorative timeline loops at 30 fps.
- **`browser-rpc`, `net-trust`, `terminal`, `review`, `office`, `storage` & quiet polls:**
  - Keep `browser-rpc-attach` release stacks at `1 MiB` (init OS trust store on `net-trust-init`), idle-prune only text-only offscreen attachments with `GrantOnDispose::PreserveServerHeld` (never clearing another desktop's `Held` grant), keep `CdpEventBarrier` ordering, and pair every `net_trust::agent_config*()` with `net_trust::build_agent()` / `connector_for()` (single shared `Arc<rustls::ClientConfig>`, enforced by `scripts/guardrails/net-trust.mjs`).
  - `PersistentPty`: keep active + 4 MRU workspaces mounted, idle-detach older hidden server-backed PTYs (`300 s`), and keep `persist::CACHE` hash-only (`BatchRow::Keep`).
  - `ReviewPane`: on maintenance/rest, drop heavy diffs off the UI thread (`bg-drop`) while pinning active `full_texts`, snapshots, and pending fetches, and preserving open-tab navigation state (`active_path`, tree expansion, narrow open files).
  - `office-preview`: lazy `16 MiB` media LRU, `WeakBlob` shared fonts, `32 MiB` global host bitmap cap, keep `Doc::bytes` for sidecar crash recovery, and gate `office.rest` on `!office::is_open()`.
  - `opencode-storage`: SQLite `CACHE_SIZE_KIB = -512` + idle `PRAGMA shrink_memory`; run `trim_cold` strictly on clean `DocGuard`-protected docs.
  - Quiet polls (`apps/desktop/src/shell/tick_cadence.rs`): gate background polls (`PollCadence`, `SettingsGate`, `BgServerCadence`) without starving `App::on_rest` or delaying interactive pickers, `browser_rpc`, `rune_mcp`, `egg`, or `message_nav`; gate `NOW_SECOND` via `SecondClockState` and window placement via `App::on_placement` (never poll synchronous `placement()` at 2 Hz on stationary windows).
- **Telemetry & pre-merge verification checklist:**
  - **Telemetry (`apps/desktop/src/shell/perf/breakdown.rs`):** keep export-time only, `Tracked::untracked`, `&'static str` keys, deduplicated across shared `Arc`/`Rc` & `Script::allocated_bytes_dedup()`, using lock-free per-`TabSurface` atomics for CPU browser frames, and strictly separating off-allocator rows (`native.storage.sqlite`, `app.office.shared_surfaces`) and `memory.residency` (`TrackingState` off by default) from `heapLive` and OS RSS. Never call `ReadProcessMemory` on untouched non-heap/GPU spans during live Windows scans (faults demand-zero WDDM pages into `Private WS`).
  - **Pre-merge checklist** (for changes touching models, transcripts, caches, polls, GPU/surfaces, or plugins):
    1. Run `scripts/guardrails.sh` (or `pwsh scripts/guardrails.ps1`), keeping `struct App <= 94` effective fields (`StateSlots`) and every `.rs` file `<= 800` lines.
    2. Confirm all 64-bit `size_of` locks hold, no hot struct gained unboxed cold fields, and every new/edited cache has a byte cap, active + rest eviction, and a `breakdown.rs` entry.
    3. Confirm zero unwanted `Tracked` invalidations or dormant VM wakes on hot paths, no persistent `.backdrop_blur()`, and no `RetainedRegion` wrapping scroll/sticky/input containers.
    4. Compare OS-native private memory (`Private WS` / `RssAnon` / `phys_footprint`), `heapLive`, and `memory.breakdown` in `opencode-perf-*.json`, and verify rapid `Alt+Down` tab switching stays instant (`0 ms`) with zero stuck lanes or spinners.