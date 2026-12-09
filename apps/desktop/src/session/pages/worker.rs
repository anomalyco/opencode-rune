//! Page-fetch worker lanes: shares one process-wide 3-thread pool (`session-open-1`,
//! `session-open-2`, `session-prefetch`) across all connected servers, frees the raw JSON tree
//! before decoding scaled thumbnails, and collects the worker's mimalloc heap before parking.

use std::sync::{Arc, PoisonError, mpsc::Sender};
use std::time::Duration;

use opencode_kit::model::WireMessagePage;
use rune::Waker;
use rune::time::Instant;

use super::{ENTRIES, Fetch, FetchOpts, Job, Lane, LaneHealthEvent, MEMORY_BYTES, Page, PageResult, QueueEvent, QueueState, Shared, bridge, now};

#[cfg(not(target_arch = "wasm32"))]
use super::WorkerIo;

/// Selects the next job for `foreground`'s lane at priority `tier`:
/// - Foreground (`tier 0` -> `tier 1`): active routed session's newest page first (`P0`), then
///   most-recent explicit foreground open (`P1`).
/// - Background (`tier 0`..`tier 4`): active session's history/bridge reads first, then other
///   explicit history/bridge and resident refreshes (`P2`), then speculative prefetches (`P3`).
fn pick_job_tier(q: &super::Queue, foreground: bool, tier: u8) -> Option<usize> {
    let active = q.active_session.as_deref();
    let jobs = &q.jobs;
    if foreground {
        match tier {
            0 => jobs.iter().rposition(|j| j.lane == Lane::Foreground && j.cursor.is_none() && active == Some(j.key.id.as_str())),
            1 => jobs.iter().rposition(|j| j.lane == Lane::Foreground),
            _ => None,
        }
    } else {
        match tier {
            0 => jobs.iter().position(|j| j.lane != Lane::Foreground && j.cursor.is_some() && !j.one && active == Some(j.key.id.as_str())),
            1 => jobs.iter().position(|j| j.lane != Lane::Foreground && j.cursor.is_some() && active == Some(j.key.id.as_str())),
            2 => jobs.iter().position(|j| j.lane != Lane::Foreground && j.cursor.is_some() && !j.one),
            3 => jobs.iter().position(|j| j.lane != Lane::Foreground && (j.cursor.is_some() || j.lane == Lane::Resident)),
            4 => jobs.iter().rposition(|j| j.lane != Lane::Foreground),
            _ => None,
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod pool {
    use std::sync::{Condvar, Mutex, OnceLock, PoisonError, Weak};

    use super::{Job, QueueState, Shared, WorkerIo, pick_job_tier, read};

    /// Stack reservation for each shared `session-pages` worker thread.
    /// `1 MiB` in release halves per-thread virtual address space while keeping headroom for
    /// `ureq` + `rustls`, `serde_json`, and image thumbnail decoding; debug keeps `2 MiB` for
    /// unoptimized (`opt-level = 0`) frames.
    #[cfg(debug_assertions)]
    const WORKER_STACK_BYTES: usize = 2 * 1024 * 1024;
    #[cfg(not(debug_assertions))]
    const WORKER_STACK_BYTES: usize = 1024 * 1024;

    struct PoolEntry {
        id: u64,
        shared: Weak<Mutex<QueueState>>,
        io: WorkerIo,
        in_flight_fg: usize,
    }

    #[derive(Default)]
    struct PoolState {
        next_id: u64,
        entries: Vec<PoolEntry>,
        cursor_fg: usize,
        cursor_bg: usize,
    }

    struct SharedPool {
        state: Mutex<PoolState>,
        cv: Condvar,
    }

    static SHARED_POOL: OnceLock<SharedPool> = OnceLock::new();

    fn global() -> &'static SharedPool {
        SHARED_POOL.get_or_init(|| {
            let pool = SharedPool {
                state: Mutex::new(PoolState::default()),
                cv: Condvar::new(),
            };
            for (name, foreground) in [("session-open-1", true), ("session-open-2", true), ("session-prefetch", false)] {
                if let Err(e) = std::thread::Builder::new()
                    .name(name.into())
                    .stack_size(WORKER_STACK_BYTES)
                    .spawn(move || worker_loop(foreground))
                {
                    eprintln!("opencode-rune: couldn't spawn {name} thread: {e}");
                }
            }
            pool
        })
    }

    /// Registers a `Pages` instance with the process-wide shared worker pool.
    pub(super) fn register(shared: Weak<Mutex<QueueState>>, io: WorkerIo) -> u64 {
        let pool = global();
        let mut state = pool.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.next_id = state.next_id.wrapping_add(1).max(1);
        let id = state.next_id;
        state.entries.push(PoolEntry { id, shared, io, in_flight_fg: 0 });
        id
    }

    /// Removes a dropped `Pages` instance from the pool immediately so its `Fetch`, `Sender`,
    /// `Waker`, and `ImageCache` handles release without waiting for the next worker wake.
    pub(super) fn unregister(id: u64) {
        let Some(pool) = SHARED_POOL.get() else { return };
        let mut state = pool.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.entries.retain(|e| e.id != id);
    }

    /// Wakes idle workers after a `Pages` queue mutates (caller must not hold `QueueState`'s lock).
    pub(super) fn notify() {
        let Some(pool) = SHARED_POOL.get() else { return };
        let _guard = pool.state.lock().unwrap_or_else(PoisonError::into_inner);
        pool.cv.notify_all();
    }

    struct FgFlightGuard {
        id: u64,
    }

    impl Drop for FgFlightGuard {
        fn drop(&mut self) {
            let Some(pool) = SHARED_POOL.get() else { return };
            let mut state = pool.state.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = state.entries.iter_mut().find(|e| e.id == self.id) {
                entry.in_flight_fg = entry.in_flight_fg.saturating_sub(1);
            }
        }
    }

    struct Picked {
        shared: Shared,
        io: WorkerIo,
        job: Job,
        _fg_guard: Option<FgFlightGuard>,
    }

    fn take_from_entry(entry: &PoolEntry, foreground: bool, tier: u8) -> Result<Option<(Shared, Job)>, ()> {
        let Some(shared) = entry.shared.upgrade() else { return Err(()) };
        let mut guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
        let QueueState::Running(inner) = &mut *guard else { return Err(()) };
        let Some(i) = pick_job_tier(inner, foreground, tier) else { return Ok(None) };
        let Some(job) = inner.jobs.remove(i) else { return Ok(None) };
        inner.active.insert((job.epoch, job.key.clone(), job.cursor.clone(), job.explicit_open()));
        drop(guard);
        Ok(Some((shared, job)))
    }

    /// Picks the highest-priority pending job across all live `Pages` instances with round-robin
    /// fairness. For foreground workers, prefers servers with no in-flight foreground fetch inside
    /// each priority tier so a slow remote server cannot monopolize both foreground workers.
    fn take_next(state: &mut PoolState, foreground: bool) -> Option<Picked> {
        state.entries.retain(|e| e.shared.strong_count() > 0);
        let len = state.entries.len();
        if len == 0 {
            return None;
        }
        let start = if foreground { state.cursor_fg } else { state.cursor_bg } % len;
        let tiers: u8 = if foreground { 2 } else { 5 };
        let idle_passes: &[bool] = if foreground { &[true, false] } else { &[false] };
        let mut saw_dead = false;
        for tier in 0..tiers {
            for &idle_only in idle_passes {
                for offset in 0..len {
                    let idx = (start + offset) % len;
                    if idle_only && state.entries[idx].in_flight_fg > 0 {
                        continue;
                    }
                    match take_from_entry(&state.entries[idx], foreground, tier) {
                        Ok(Some((shared, job))) => {
                            let id = state.entries[idx].id;
                            let io = state.entries[idx].io.clone();
                            let fg_guard = if foreground {
                                state.entries[idx].in_flight_fg = state.entries[idx].in_flight_fg.saturating_add(1);
                                Some(FgFlightGuard { id })
                            } else {
                                None
                            };
                            let next_cursor = (idx + 1) % len;
                            if foreground { state.cursor_fg = next_cursor; } else { state.cursor_bg = next_cursor; }
                            return Some(Picked { shared, io, job, _fg_guard: fg_guard });
                        }
                        Ok(None) => {}
                        Err(()) => saw_dead = true,
                    }
                }
            }
        }
        if saw_dead {
            state.entries.retain(|e| {
                e.shared
                    .upgrade()
                    .is_some_and(|s| matches!(&*s.lock().unwrap_or_else(PoisonError::into_inner), QueueState::Running(_)))
            });
        }
        None
    }

    fn worker_loop(foreground: bool) {
        let pool = global();
        let mut worked = false;
        loop {
            let picked = {
                let mut state = pool.state.lock().unwrap_or_else(PoisonError::into_inner);
                loop {
                    if let Some(picked) = take_next(&mut state, foreground) {
                        break picked;
                    }
                    if worked {
                        // Return cross-thread freed blocks & retired pages before parking idle.
                        drop(state);
                        crate::collect_thread_heap();
                        worked = false;
                        state = pool.state.lock().unwrap_or_else(PoisonError::into_inner);
                        continue;
                    }
                    state = pool.cv.wait(state).unwrap_or_else(PoisonError::into_inner);
                }
            };
            let (fetch, out, wake, images) = picked.io;
            // A `false` return means that single `Pages` instance stopped; keep the shared thread
            // alive for other connected servers.
            let _ = read(&picked.shared, &fetch, &out, &wake, &images, foreground, picked.job);
            drop(picked._fg_guard);
            worked = true;
        }
    }
}

/// Membership handle in the process-wide shared worker pool (no-op on `wasm32`).
pub(super) struct PoolHandle(#[cfg(not(target_arch = "wasm32"))] Option<u64>);

impl PoolHandle {
    pub(super) fn none() -> Self {
        Self(#[cfg(not(target_arch = "wasm32"))] None)
    }

    pub(super) fn register(shared: &Shared, io: &super::WorkerIo) -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        {
            Self(Some(pool::register(Arc::downgrade(shared), io.clone())))
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (shared, io);
            Self()
        }
    }

    pub(super) fn notify(&self) {
        #[cfg(not(target_arch = "wasm32"))]
        if self.0.is_some() {
            pool::notify();
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for PoolHandle {
    fn drop(&mut self) {
        if let Some(id) = self.0.take() {
            pool::unregister(id);
        }
    }
}

/// The next job for the lane, if one waits: the web's lanes take what's queued and stop.
#[cfg(target_arch = "wasm32")]
pub(super) fn take_now(q: &Shared, foreground: bool) -> Option<Job> {
    let mut state = q.lock().unwrap_or_else(PoisonError::into_inner);
    let QueueState::Running(inner) = &mut *state else { return None };
    let tiers: u8 = if foreground { 2 } else { 5 };
    let i = (0..tiers).find_map(|tier| pick_job_tier(inner, foreground, tier))?;
    let job = inner.jobs.remove(i)?;
    inner.active.insert((job.epoch, job.key.clone(), job.cursor.clone(), job.explicit_open()));
    Some(job)
}

fn stopped(q: &Shared) -> bool {
    matches!(&*q.lock().unwrap_or_else(PoisonError::into_inner), QueueState::Stopped)
}

/// Reads `job` from the server and hands each page to `out`; false when the pool stopped.
#[allow(clippy::too_many_arguments)]
pub(super) fn read(q: &Shared, fetch: &Fetch, out: &Sender<PageResult>, wake: &Waker, images: &rune::ImageCache, foreground: bool, mut job: Job) -> bool {
    if stopped(q) {
        return false;
    }
    {
        let explicit_open = job.explicit_open();
        let publish = |wire: WireMessagePage, mut read: crate::telemetry::Read, asked: usize| {
            if stopped(q) {
                return;
            }
            let parsing = Instant::now();
            let stubs = if job.one { Vec::new() } else { wire.stubs };
            let cursor = wire.next_cursor;
            let messages = wire.messages;
            let preparing = Instant::now();
            // Decode thumbnails eagerly only on explicit foreground opens, never on speculative
            // prefetches (`WARM` / hover) whose sessions may never be mounted.
            let prepared = if foreground && job.cursor.is_none() { crate::attachments::prepare_images(&messages, images) } else { vec![] };
            let done = Instant::now();
            (read.parse, read.images, read.messages) = (Some((parsing, preparing)), Some((preparing, done)), messages.len());
            (read.inline_images, read.inline_image_bytes) = crate::attachments::inline_images(&messages);
            read.prepared = prepared.iter().map(|p| p.handle()).collect();
            read.thread = std::thread::current().name().unwrap_or("").to_owned();
            let wire = if read.bytes > 0 { read.bytes } else { read.inline_image_bytes + messages.len() * 1024 };
            let page = Arc::new(Page {
                epoch: job.epoch,
                explicit_open,
                key: job.key.clone(), messages, stubs, asked,
                cursor, history: job.cursor.is_some(), read_of: bridge::ReadOf::of(job.cursor.as_deref(), job.one),
                bytes: wire + prepared.iter().map(|p| p.weight()).sum::<usize>(),
                images: prepared,
                read,
            });
            {
                let mut state = q.lock().unwrap_or_else(PoisonError::into_inner);
                if let QueueState::Running(inner) = &mut *state {
                    if job.epoch == inner.epoch
                        && !page.history
                        && super::ready::should_store(&inner.ready, &page)
                    {
                        super::ready::insert_loaded(&mut inner.ready, page.clone(), ENTRIES, MEMORY_BYTES);
                    }
                    // Clear active before waking the UI thread so an immediate re-enqueue cannot race.
                    inner.active.remove(&(job.epoch, job.key.clone(), job.cursor.clone(), explicit_open));
                }
            }
            if out.send((job.epoch, Ok(page))).is_ok() { wake(); }
        };
        let mut effective_limit = job.limit.max(1);
        let first = foreground && job.cursor.is_none();
        if let Some((value, asked, ended)) = job.preloaded.take() {
            let mut state = q.lock().unwrap_or_else(PoisonError::into_inner);
            if matches!(&*state, QueueState::Running(inner) if inner.epoch == job.epoch) {
                state.step(QueueEvent::Health(LaneHealthEvent::Answered));
            }
            drop(state);
            if first {
                rune::marks::mark("session.read.received");
            }
            let read = crate::telemetry::Read { source: "server", fetch: Some((asked, ended)), ..Default::default() };
            publish(value, read, effective_limit);
            return true;
        }
        let mut single_large = false;
        if first { rune::marks::mark("session.read.sent"); }
        let mut start;
        let mut attempt = 0u32;
        let answer = loop {
            if stopped(q) {
                return false;
            }
            let path = match &job.cursor {
                Some(message) if job.one => format!("/api/session/{}/message/{message}", job.key.id),
                Some(cursor) => format!("/api/session/{}/message?limit={effective_limit}&cursor={}", job.key.id, crate::switcher::encode(cursor)),
                None => format!("/api/session/{}/message?limit={effective_limit}&order=desc", job.key.id),
            };
            start = Instant::now();
            crate::telemetry::take_read();
            match fetch(&path, FetchOpts { explicit_open, single_message: single_large }) {
                Ok(value) => break Ok(value),
                Err(error) => {
                    if let opencode_kit::wire_error::WireKind::TooLarge { limit: cap, length } = error.kind {
                        if !job.one && effective_limit > 1 {
                            effective_limit = shrink_limit(effective_limit, cap, length);
                            continue;
                        }
                        if explicit_open && !single_large {
                            single_large = true;
                            continue;
                        }
                    }
                    if !foreground || !error.transient() || epoch_changed(q, job.epoch) {
                        break Err(error);
                    }
                    eprintln!("opencode-rune: session read failed, retrying: {error}");
                    q.lock().unwrap_or_else(PoisonError::into_inner).step(QueueEvent::Health(LaneHealthEvent::TransientFailure(now())));
                    wake();
                    match pause(q, backoff(attempt), job.epoch) {
                        Pause::Waited => {}
                        Pause::Obsolete => break Err(error),
                        Pause::Stopped => return false,
                    }
                    attempt = attempt.saturating_add(1);
                }
            }
        };
        if answer.is_ok() {
            let mut state = q.lock().unwrap_or_else(PoisonError::into_inner);
            if matches!(&*state, QueueState::Running(inner) if inner.epoch == job.epoch) {
                state.step(QueueEvent::Health(LaneHealthEvent::Answered));
            }
        }
        match answer {
            Ok(value) => {
                if first { rune::marks::mark("session.read.received"); }
                let end = Instant::now();
                let mut read = crate::telemetry::Read { source: "server", fetch: Some((start, end)), ..Default::default() };
                if let Some((first_byte, bytes, parsing)) = crate::telemetry::take_read() {
                    (read.first_byte, read.bytes, read.json) = (Some(first_byte), bytes, Some((parsing, end)));
                    read.fetch = Some((start, parsing));
                }
                publish(value, read, effective_limit);
            }
            Err(error) => {
                {
                    let mut state = q.lock().unwrap_or_else(PoisonError::into_inner);
                    if let QueueState::Running(inner) = &mut *state {
                        if job.epoch == inner.epoch && job.cursor.is_none() {
                            inner.failed.insert(job.key.clone(), Instant::now() + Duration::from_secs(30));
                        }
                        inner.active.remove(&(job.epoch, job.key.clone(), job.cursor.clone(), explicit_open));
                    }
                }
                let read_of = bridge::ReadOf::of(job.cursor.as_deref(), job.one);
                if out.send((job.epoch, Err((job.key.clone(), read_of, explicit_open, error)))).is_ok() { wake(); }
            }
        }
    }
    true
}

/// Shrinks a message page limit after `TooLarge` so screenshot-heavy pages split under the 32 MiB
/// inline budget instead of failing the session load.
fn shrink_limit(current: usize, cap: u64, length: Option<u64>) -> usize {
    let half = (current / 2).max(1);
    match length {
        Some(len) if len > cap && cap > 0 => {
            let scaled = (u128::from(current as u64) * u128::from(cap)) / (u128::from(len) * 2);
            (scaled as usize).clamp(1, half)
        }
        _ => half,
    }
}

/// 250 ms, 500 ms, 1 s, 2 s, then 4 s between transient foreground read retries.
fn backoff(attempt: u32) -> Duration {
    Duration::from_millis(250u64 << attempt.min(4))
}

enum Pause { Waited, Obsolete, Stopped }

fn epoch_changed(q: &Shared, epoch: u64) -> bool {
    !matches!(&*q.lock().unwrap_or_else(PoisonError::into_inner), QueueState::Running(inner) if inner.epoch == epoch)
}

/// Sleeps `total`, returning early if the pool stopped or `epoch` was superseded.
fn pause(q: &Shared, total: Duration, epoch: u64) -> Pause {
    let until = Instant::now() + total;
    while Instant::now() < until {
        match &*q.lock().unwrap_or_else(PoisonError::into_inner) {
            QueueState::Stopped => return Pause::Stopped,
            QueueState::Running(inner) if inner.epoch != epoch => return Pause::Obsolete,
            QueueState::Running(_) => {}
        }
        rune::task::sleep(Duration::from_millis(10).min(until - Instant::now()));
    }
    match &*q.lock().unwrap_or_else(PoisonError::into_inner) {
        QueueState::Stopped => Pause::Stopped,
        QueueState::Running(inner) if inner.epoch != epoch => Pause::Obsolete,
        QueueState::Running(_) => Pause::Waited,
    }
}
