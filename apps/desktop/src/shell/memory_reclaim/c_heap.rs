//! Linux/glibc C-library arena bounding and off-UI-thread active `malloc_trim(0)`.
//!
//! Rust allocations use `mimalloc` on Linux, while linked C libraries (Mesa/Vulkan shader
//! compilers, GLib/GIO, fontconfig) allocate in glibc's own arenas. Rune's
//! `App::trim_c_heap_at_rest(true)` trims those arenas once per idle rest; this module bounds
//! arena count at startup and triggers an off-UI-thread `malloc_trim(0)` during periodic active
//! forced purges when animations or streaming keep `App::on_rest` from firing.

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use rune::time::Instant;

/// Minimum cooldown between completed active `malloc_trim(0)` runs (or after a full rest trim)
/// across all windows in this process, matching Rune's rest-trim cooldown.
const TRIM_COOLDOWN: Duration = Duration::from_secs(30);

/// Explicit state machine coalescing background glibc `malloc_trim(0)` calls across windows and
/// enforcing [`TRIM_COOLDOWN`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrimState {
    Idle { last_done: Option<Instant> },
    Running { prev_done: Option<Instant> },
}

#[derive(Clone, Copy, Debug)]
enum TrimEvent {
    /// A periodic active sweep executed a forced `mi_collect(true)` purge at `now`.
    Request { now: Instant },
    /// Background `malloc_trim(0)` completed at `now`.
    Finished { now: Instant },
    /// Spawning the background worker failed before `malloc_trim(0)` started.
    SpawnFailed,
    /// `App::on_rest` ran (Rune's `trim_c_heap_at_rest(true)` handles trimming at rest).
    Rested { now: Instant },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrimEffect {
    None,
    Spawn,
}

fn step(state: &mut TrimState, event: TrimEvent) -> TrimEffect {
    match (*state, event) {
        (TrimState::Idle { last_done: None }, TrimEvent::Request { .. }) => {
            *state = TrimState::Running { prev_done: None };
            TrimEffect::Spawn
        }
        (TrimState::Idle { last_done: Some(prev) }, TrimEvent::Request { now })
            if now.saturating_duration_since(prev) >= TRIM_COOLDOWN =>
        {
            *state = TrimState::Running { prev_done: Some(prev) };
            TrimEffect::Spawn
        }
        (TrimState::Running { .. }, TrimEvent::Finished { now }) => {
            *state = TrimState::Idle { last_done: Some(now) };
            TrimEffect::None
        }
        (TrimState::Running { prev_done }, TrimEvent::SpawnFailed) => {
            *state = TrimState::Idle { last_done: prev_done };
            TrimEffect::None
        }
        (TrimState::Idle { .. }, TrimEvent::Rested { now }) => {
            *state = TrimState::Idle { last_done: Some(now) };
            TrimEffect::None
        }
        (
            TrimState::Idle { .. },
            TrimEvent::Request { .. } | TrimEvent::Finished { .. } | TrimEvent::SpawnFailed,
        )
        | (TrimState::Running { .. }, TrimEvent::Request { .. } | TrimEvent::Rested { .. }) => {
            TrimEffect::None
        }
    }
}

static TRIM_STATE: Mutex<TrimState> = Mutex::new(TrimState::Idle { last_done: None });

/// Honors Rune's `RUNE_MALLOC_TRIM` opt-out (`"0"`, `"false"`, `"off"`, `"no"`, case-insensitive).
fn env_allows_trim() -> bool {
    let Some(raw) = std::env::var_os("RUNE_MALLOC_TRIM") else {
        return true;
    };
    let lossy = raw.to_string_lossy();
    let trimmed = lossy.trim();
    !(trimmed == "0"
        || trimmed.eq_ignore_ascii_case("false")
        || trimmed.eq_ignore_ascii_case("off")
        || trimmed.eq_ignore_ascii_case("no"))
}

#[allow(unsafe_code)]
fn trim_glibc_now() {
    // SAFETY: `libc::malloc_trim(0)` is glibc's `<malloc.h>` arena-trim call (`target_env =
    // "gnu"`). It takes no pointers, releases free C-library arena pages back to the OS without
    // invalidating live allocations, and is safe to run on a background worker thread.
    unsafe {
        let _ = libc::malloc_trim(0);
    }
}

/// Requests a background glibc `malloc_trim(0)` on Rune's shared task pool if allowed by
/// `RUNE_MALLOC_TRIM`, no trim is currently in flight, and [`TRIM_COOLDOWN`] has elapsed.
pub(super) fn maybe_trim_active() {
    if !env_allows_trim() {
        return;
    }
    let effect = {
        let mut guard = TRIM_STATE.lock().unwrap_or_else(PoisonError::into_inner);
        step(&mut guard, TrimEvent::Request { now: rune::time::now() })
    };
    if effect != TrimEffect::Spawn {
        return;
    }
    let spawned = rune::task::spawn("c-heap-trim", || {
        trim_glibc_now();
        let mut guard = TRIM_STATE.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = step(&mut guard, TrimEvent::Finished { now: rune::time::now() });
    });
    if spawned.is_err() {
        let mut guard = TRIM_STATE.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = step(&mut guard, TrimEvent::SpawnFailed);
    }
}

/// Records that `App::on_rest` ran so an active sweep right after waking honors [`TRIM_COOLDOWN`]
/// behind Rune's own `trim_c_heap_at_rest(true)` call.
pub(super) fn note_rest() {
    let mut guard = TRIM_STATE.lock().unwrap_or_else(PoisonError::into_inner);
    let _ = step(&mut guard, TrimEvent::Rested { now: rune::time::now() });
}

/// Bounds glibc's per-thread C-library arenas at startup on Linux/glibc before worker threads
/// spawn, unless the caller explicitly configured `MALLOC_ARENA_MAX` or `GLIBC_TUNABLES`.
/// Four arenas accommodate concurrent Mesa/Vulkan shader-compile, GLib/GIO, and fontconfig
/// threads without letting 30+ app threads allocate unbounded 64 MiB glibc arenas.
#[allow(unsafe_code)]
pub(crate) fn bound_glibc_arenas() {
    const MAX_ARENAS: libc::c_int = 4;
    if std::env::var_os("MALLOC_ARENA_MAX").is_some() {
        return;
    }
    if std::env::var_os("GLIBC_TUNABLES")
        .is_some_and(|v| v.to_string_lossy().contains("glibc.malloc.arena_max"))
    {
        return;
    }
    // SAFETY: `mallopt(M_ARENA_MAX, 4)` is a standard glibc tuning call invoked once at startup
    // before worker threads spawn; failure is harmless and ignored.
    unsafe {
        let _ = libc::mallopt(libc::M_ARENA_MAX, MAX_ARENAS);
    }
}
