# Numbered-tab CPU profile

Generate the deterministic workload, then run the real desktop keyboard handler and frame loop:

```sh
bun perf/tab-switch.mjs /tmp/tab-switch.json
cargo run --profile perf --features frame-profile --bin opencode-desktop -- \
  --profile-tabs --snap unused.png --fixture /tmp/tab-switch.json --tab-layout horizontal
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

## Measured result

Same Mac, `perf` profile, 1280 × 820 points at 2× scale; baseline `338bfbea5` against this change. All three tabs contain 480 messages. Raw per-switch measurements, in execution order: [before](tab-switch-before.jsonl) and [after](tab-switch-after.jsonl).

All six warm switches finish below the 8 ms target: 3.61–4.06 ms, versus 41.53–43.32 ms before. The mean is 3.77 ms versus 42.46 ms. Warm layout falls from 10.00–10.66 ms to 0.79–1.05 ms; warm text shaping is zero in both runs. Allocation counts fall from roughly 192,000 to 18,250 per switch, and allocated bytes from roughly 50 MiB to 4.9 MiB. Requested message reads fall from one to zero.

The first visit to each hydrated transcript takes 17.99–24.35 ms, versus 46.57–51.46 ms. These are cold **view** mounts, not network loads or process-start-to-window measurements. The initial `first` sample is Home and is not a transcript-load measurement.

Offline-copy encoding allocates 8.51 MiB instead of 111.97 MiB. The suffix encoder retains slightly more history inside the same 2 MiB budget: 2,092,437 encoded bytes instead of 1,969,304. It takes 0.21–0.25 ms here versus 1.93–2.95 ms before, measured separately from frames.

The largest change is preserving measured row heights when reopening a bottom-pinned tab, and using a half-viewport overscan instead of the generic minimum of 32 mounted rows. A large reply can span several screens: rebuilding 32 such rows on each switch was expensive. The bounded recall cache now seeds the remounted list. Heights are reused only with a transcript version and matching content, layout, disclosure and setting inputs; changed shapes start with an empty measurement handle until drawn.

Resident transcripts bypass the thumbnail-dependent opening hold. Matching cached pages avoid a new message read; newer keys and explicit reloads still read. Reconnection clears cached pages, and incoming pages also update resident inactive transcripts so a later visit does not skip an unapplied response.

This CPU profile does not measure GPU presentation, image-heavy tabs, live-server reconnect races or scrolled-up tab restoration. Those remain manual app checks.