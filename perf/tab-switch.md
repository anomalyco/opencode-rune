# Numbered-tab CPU profile

Generate the deterministic workload, then run the real desktop keyboard handler and frame loop:

```sh
bun perf/tab-switch.mjs /tmp/tab-switch.json
cargo run --profile perf --features frame-profile --bin opencode-desktop -- \
  --profile-tabs --snap --fixture /tmp/tab-switch.json --tab-layout horizontal
```

Use the same machine, build profile and fixture for both revisions. The profile opens no window and contacts no server. It starts with three hydrated, cached transcripts of 480 messages each: 40 user turns, completed Code Mode calls with large outputs, edits and Markdown.

JSON lines report the first frame, an initial 1→2→3 pass, and two warm 1→2→3 passes. `update_ms` measures shortcut dispatch through the completed CPU frame; `layout_ms` and `text_ms` are Rune's wall-clock phase counters. `allocs` and `alloc_mb` are thread-local allocator deltas. `time_to_visible_ms` means CPU-ready-to-paint, not compositor presentation; the benchmark verifies the selected session is visible after that frame. The in-process page lane counts requested message reads without network latency.

Offline-copy lines separately measure the serialization normally done by the persistence poll on the first visit to a settled session. Fixture mode disables persistence, so these costs are **not** included in frame timings.

## Path traced

- Numbered shortcut → navigation order → `select_tab` → `open` → `begin_open`/`open_now`.
- A cold open commits the destination immediately, holds the previous page up to 150 ms, then paints the result or loading state. An already-received transcript previously cleared that hold immediately unless its thumbnails weren't ready.
- `open_now` restores the composer, settles scroll, wakes required plugins and queues metadata requests. The memory-reclaim switch hook only trims decoded images; it does not discard open-tab transcripts.
- The page pool holds 12 entries / 64 MiB. Previously every foreground tab selection requested a page even if the same page was cached.
- The view rebuilds its session region for the selected route. Timeline projections and group hashes keep four sessions, enough for this three-tab workload. Rune's mounted row memos are commit-scoped, so unmounted rows are not a retained tab page.
- The persistence poll saves up to 200 messages / 2 MiB for offline reading. Its previous encoder first serialized all 200, then repeatedly serialized shorter suffixes until they fitted.