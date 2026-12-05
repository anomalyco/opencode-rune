# Profile held session navigation

The frame profiler separates a session switch from a burst of queued repeat keys.
It measures CPU work and allocation on the real application path, without a window
or GPU presentation. It does not measure AppKit's native menu dispatch.

## Generate enough sessions to cross the projection cache

```sh
bun perf/tab-switch.mjs perf/heavy-local.json 2400 300 20 12 1
cargo run --profile perf --features frame-profile --bin opencode-desktop -- \
  --profile-tabs --profile-adjacent --profile-hold --profile-burst 8 \
  --profile-plugins --profile-events --snap unused.png \
  --fixture perf/heavy-local.json --tab-layout horizontal
```

Generator arguments are output path, messages per tab, worktree count, tab count,
Markdown repetition, and tool-output repetition. Generation streams one message
at a time. The app still loads the whole fixture; keep its payload bounded.

Twenty tabs exceed the 16-session projection and group-hash caches. Long-turn
cache pressure is separate: ordinary 11-assistant-message turns do not reach its
64-message chunk threshold.

## Compare the same input modes

- `cold`: first visit to each session after the initial screen.
- `warm`: eight further complete cycles, including cache eviction.
- `hold`: one genuine repeat key per frame, without the settling frames.
- `burst`: eight genuine repeat keys queued before one frame.

Use `--profile-up` for Option-Up, `--profile-rounds N` to change the cycle count,
and `--profile-burst N` for 1–64 queued keys. Every sample checks the final session.

Fixture settings default to the app's defaults. Add `--profile-readable`,
`--profile-flat-calls`, and `--profile-smooth` to exercise their enabled paths.

## Read scopes as overlapping measurements

Each scope reports milliseconds, allocation count, and allocated bytes.
Projection, Markdown construction, page opening, page polling, and existing
desktop scopes share one collector. Scopes and frame phases overlap; do not sum
them. Allocated bytes measure allocation traffic, not retained memory.

The page lane is already hydrated. Zero message reads does not establish live
network or storage performance. The harness does not yet reproduce or explain
the reported 179 MB / 255 ms live frame, and adds no production CPU optimization.
