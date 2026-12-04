//! Deterministic per-frame work counters for timeline projection, row memoization, region reuse,
//! and subagent capsule scans (`OPENCODE_PERF_FRAMES` / `--perf-frames`), plus debug-only runtime
//! invariant warnings (`RUNE_PERF_WARN`).

use std::cell::Cell;
#[cfg(all(debug_assertions, not(target_arch = "wasm32")))]
use std::sync::atomic::{AtomicBool, Ordering};

/// Per-frame work counts captured between frames with zero heap allocations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TimelineWork {
    pub row_builds: u64,
    pub projected_msgs: u64,
    pub hashed_msgs: u64,
    pub cloned_rows: u64,
    pub full_turn_folds: u64,
    pub capsule_scans: u64,
    pub timeline_misses: u64,
    pub sidebar_misses: u64,
}

thread_local! {
    pub static ROW_BUILDS: Cell<usize> = const { Cell::new(0) };
    pub static EAGER_ROWS: Cell<bool> = const { Cell::new(false) };
    static FRAME_ROW_BUILDS: Cell<u64> = const { Cell::new(0) };
    static PROJECTED_MSGS: Cell<u64> = const { Cell::new(0) };
    static HASHED_MSGS: Cell<u64> = const { Cell::new(0) };
    static CLONED_ROWS: Cell<u64> = const { Cell::new(0) };
    static FULL_TURN_FOLDS: Cell<u64> = const { Cell::new(0) };
    static CAPSULE_SCANS: Cell<u64> = const { Cell::new(0) };
    static TIMELINE_MISSES: Cell<u64> = const { Cell::new(0) };
    static SIDEBAR_MISSES: Cell<u64> = const { Cell::new(0) };
    static STEADY_FRAMES: Cell<u64> = const { Cell::new(0) };
}

#[cfg(all(debug_assertions, not(target_arch = "wasm32")))]
fn perf_warn_enabled() -> bool {
    std::env::var_os("RUNE_PERF_WARN").is_none_or(|v| v != "0")
}

#[cfg(all(debug_assertions, not(target_arch = "wasm32")))]
fn warn_once(flag: &AtomicBool, msg: &str) {
    if !flag.swap(true, Ordering::Relaxed) && perf_warn_enabled() {
        eprintln!("rune-perf-warn: {msg}");
    }
}

pub fn timeline_reset_row_builds() {
    ROW_BUILDS.set(0);
}

pub fn timeline_row_builds() -> usize {
    ROW_BUILDS.get()
}

#[inline]
pub fn note_row_build() {
    ROW_BUILDS.set(ROW_BUILDS.get() + 1);
    FRAME_ROW_BUILDS.set(FRAME_ROW_BUILDS.get() + 1);
}

#[inline]
pub fn note_projected(msgs: u64) {
    PROJECTED_MSGS.set(PROJECTED_MSGS.get() + msgs);
}

#[inline]
pub fn note_hashed(msgs: u64) {
    #[cfg(all(debug_assertions, not(target_arch = "wasm32")))]
    if msgs > 256 && STEADY_FRAMES.get() > 8 {
        static WARNED: AtomicBool = AtomicBool::new(false);
        warn_once(&WARNED, "group_hash hashed > 256 messages in a steady frame (dirty-span fallback)");
    }
    HASHED_MSGS.set(HASHED_MSGS.get() + msgs);
}

#[inline]
pub fn note_cloned_rows(rows: u64) {
    CLONED_ROWS.set(CLONED_ROWS.get() + rows);
}

#[inline]
pub fn note_full_turn_fold() {
    #[cfg(all(debug_assertions, not(target_arch = "wasm32")))]
    {
        static WARNED: AtomicBool = AtomicBool::new(false);
        warn_once(&WARNED, "RowSpec::build fell back to whole-turn fold_with_flags (missing TurnRowKind Loc)");
    }
    FULL_TURN_FOLDS.set(FULL_TURN_FOLDS.get() + 1);
}

#[inline]
pub fn note_capsule_scan() {
    CAPSULE_SCANS.set(CAPSULE_SCANS.get() + 1);
}

#[inline]
pub fn note_timeline_region_miss() {
    TIMELINE_MISSES.set(TIMELINE_MISSES.get() + 1);
}

#[inline]
pub fn note_sidebar_region_miss() {
    SIDEBAR_MISSES.set(SIDEBAR_MISSES.get() + 1);
}

/// Reads and resets all per-frame counters.
pub fn take() -> TimelineWork {
    STEADY_FRAMES.set(STEADY_FRAMES.get().saturating_add(1));
    TimelineWork {
        row_builds: FRAME_ROW_BUILDS.replace(0),
        projected_msgs: PROJECTED_MSGS.replace(0),
        hashed_msgs: HASHED_MSGS.replace(0),
        cloned_rows: CLONED_ROWS.replace(0),
        full_turn_folds: FULL_TURN_FOLDS.replace(0),
        capsule_scans: CAPSULE_SCANS.replace(0),
        timeline_misses: TIMELINE_MISSES.replace(0),
        sidebar_misses: SIDEBAR_MISSES.replace(0),
    }
}