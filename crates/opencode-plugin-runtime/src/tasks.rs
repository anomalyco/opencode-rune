//! The worker threads the host's plugin work runs on off the app's thread: health checks,
//! server reads, log lines.
//!
//! The workers start with the first job and live as long as the app. On Windows a thread's start
//! and exit run every loaded library's thread-attach and -detach code under the loader lock,
//! which the app's thread then waits on while it draws: a thread started for a press stalled
//! the window for over 100 ms in a debug build. Long-lived workers pay that once. A browser has no
//! threads: there the work runs on `rune::task`'s fibers.

#[cfg(not(target_arch = "wasm32"))]
use std::collections::VecDeque;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};

/// Four: a long job (the SSH plugin's sign-in listener) leaves the others free.
#[cfg(not(target_arch = "wasm32"))]
const WORKERS: usize = 4;

/// Shrink the job queue buffer once empty if a transient burst grew it past this many slots.
#[cfg(not(target_arch = "wasm32"))]
const QUEUE_SHRINK_THRESHOLD: usize = 64;

#[cfg(not(target_arch = "wasm32"))]
const QUEUE_SHRINK_TARGET: usize = 16;

#[cfg(not(target_arch = "wasm32"))]
type Job = Box<dyn FnOnce() + Send>;

#[cfg(not(target_arch = "wasm32"))]
type SharedQueue = Arc<(Mutex<VecDeque<Job>>, Condvar)>;

/// Optional host callback invoked on a worker thread after it drains queued work and right before
/// parking idle (for example `mi_collect(true)` so temporary HTTP/JSON buffers do not stay pinned
/// in parked worker thread heaps).
#[cfg(not(target_arch = "wasm32"))]
static ON_IDLE: OnceLock<fn()> = OnceLock::new();

/// Registers the once-per-process worker-idle callback (idempotent; first caller wins).
#[cfg(not(target_arch = "wasm32"))]
pub fn configure_on_idle(on_idle: fn()) {
    let _ = ON_IDLE.set(on_idle);
}

/// Explicit state machine tracking whether a worker thread completed work since its last idle
/// heap collection.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkerState {
    /// Fresh or already collected since completing the last job; safe to park on the condvar.
    Clean,
    /// Ran at least one job since the last idle collection; collect once the queue drains.
    Dirty,
}

#[cfg(not(target_arch = "wasm32"))]
enum WorkerPoll {
    Job(Job),
    Empty,
}

#[cfg(not(target_arch = "wasm32"))]
enum WorkerEffect {
    Run(Job),
    CollectIdle,
    Park,
}

#[cfg(not(target_arch = "wasm32"))]
fn step_worker(state: &mut WorkerState, poll: WorkerPoll) -> WorkerEffect {
    match (*state, poll) {
        (_, WorkerPoll::Job(job)) => {
            *state = WorkerState::Dirty;
            WorkerEffect::Run(job)
        }
        (WorkerState::Dirty, WorkerPoll::Empty) => {
            *state = WorkerState::Clean;
            WorkerEffect::CollectIdle
        }
        (WorkerState::Clean, WorkerPoll::Empty) => WorkerEffect::Park,
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn queue() -> &'static SharedQueue {
    static QUEUE: OnceLock<SharedQueue> = OnceLock::new();
    QUEUE.get_or_init(|| {
        let shared: SharedQueue = Arc::new((Mutex::new(VecDeque::new()), Condvar::new()));
        for i in 0..WORKERS {
            let shared = Arc::clone(&shared);
            let spawned = std::thread::Builder::new()
                .name(format!("plugin-worker-{i}"))
                .spawn(move || work(&shared));
            if let Err(e) = spawned {
                eprintln!("plugin worker {i} didn't start: {e}");
            }
        }
        shared
    })
}

#[cfg(not(target_arch = "wasm32"))]
fn work(shared: &SharedQueue) {
    let (lock, cvar) = &**shared;
    let mut state = WorkerState::Clean;
    loop {
        let effect = {
            let mut jobs = lock.lock().unwrap_or_else(PoisonError::into_inner);
            loop {
                let poll = match jobs.pop_front() {
                    Some(job) => WorkerPoll::Job(job),
                    None => {
                        if jobs.capacity() > QUEUE_SHRINK_THRESHOLD {
                            jobs.shrink_to(QUEUE_SHRINK_TARGET);
                        }
                        WorkerPoll::Empty
                    }
                };
                match step_worker(&mut state, poll) {
                    WorkerEffect::Park => {
                        jobs = cvar.wait(jobs).unwrap_or_else(PoisonError::into_inner);
                    }
                    other => break other,
                }
            }
        };
        match effect {
            WorkerEffect::Run(job) => job(),
            WorkerEffect::CollectIdle => {
                // Mutex is released above so sibling workers keep draining while we purge.
                if let Some(on_idle) = ON_IDLE.get() {
                    on_idle();
                }
            }
            WorkerEffect::Park => unreachable!("park handled while holding queue mutex"),
        }
    }
}

/// Writes a plugin host log line from a worker: stderr can block (redirected to a file, it
/// held the app's thread for hundreds of milliseconds), so the app's thread never writes it.
pub fn log(line: String) {
    run(move || eprintln!("{line}"));
}

/// Runs host work `job` on a worker: in a browser, which has no threads, on `rune::task`'s
/// fibers, where its requests wait without holding the page.
pub fn run(job: impl FnOnce() + Send + 'static) {
    #[cfg(target_arch = "wasm32")]
    if rune::task::spawn("plugin-job", job).is_err() {
        eprintln!("plugin job dropped: no worker");
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let (lock, cvar) = &**queue();
        lock.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(Box::new(job));
        cvar.notify_one();
    }
}
