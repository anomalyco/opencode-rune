//! Server requests that run off the main thread and land back on it: a job reads or writes
//! through the live server and hands back what to do with the answer, which the next poll
//! applies. A headless run asks inline, so a snapshot sees the answer on its first frame; it
//! never writes (see [`App::can_write`]) and skips delayed jobs (polls of a sign-in). The
//! harness's realtime probes (`--harness-writes`) ask as a window does.

use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use opencode_kit::client::Server;
use rune::Tx;
use rune::time::Instant;

use crate::{App, Source};

/// Per-frame live job-drain caps (always runs at least 1 job per non-empty queue, waking with
/// `Duration::ZERO` whenever queued items carry over to the next frame).
const MAX_JOBS_PER_FRAME: usize = 32;
const JOB_SLICE_BUDGET: Duration = Duration::from_millis(4);

/// What a finished job does to the app.
pub type Apply = Box<dyn FnOnce(&mut App, &mut Tx) + Send>;

pub struct Jobs {
    /// Picker reads belong to this server checkout; a new connection supersedes old replies.
    pub(crate) picker_reads: crate::connect::PickerReads,
    tx: Sender<Apply>,
    rx: Receiver<Apply>,
    /// FIFO overflow for server jobs snapshotted before execution so slice budgets preserve order.
    server_pending: VecDeque<Apply>,
    /// Window-scoped deferred work (`later`, `deliverer`: plugin stores, server probes, dialogs),
    /// kept on the window rather than swapped or dropped with a server `Half`.
    window_tx: Sender<Apply>,
    window_rx: Receiver<Apply>,
    /// FIFO overflow for window jobs snapshotted before execution so `later()` still lands next poll.
    window_pending: VecDeque<Apply>,
}

impl Default for Jobs {
    fn default() -> Self {
        let (tx, rx) = channel();
        let (window_tx, window_rx) = channel();
        Jobs {
            tx,
            rx,
            server_pending: VecDeque::new(),
            window_tx,
            window_rx,
            window_pending: VecDeque::new(),
            picker_reads: Default::default(),
        }
    }
}

impl Jobs {
    /// Trades only the server-scoped half (`picker_reads` and `job` replies), keeping `window_*` on
    /// the window across server checkouts and `401` `refit` drops.
    pub(crate) fn swap_server(&mut self, other: &mut Self) {
        std::mem::swap(&mut self.picker_reads, &mut other.picker_reads);
        std::mem::swap(&mut self.tx, &mut other.tx);
        std::mem::swap(&mut self.rx, &mut other.rx);
        std::mem::swap(&mut self.server_pending, &mut other.server_pending);
    }
}

impl App {
    /// Runs `work` against the live server; nothing in a fixture run.
    pub(crate) fn job(&self, work: impl FnOnce(&Server) -> Apply + Send + 'static) {
        self.job_after(Duration::ZERO, work);
    }

    /// [`App::job`] after `delay`, as a sign-in's next status poll.
    pub(crate) fn job_after(&self, delay: Duration, work: impl FnOnce(&Server) -> Apply + Send + 'static) {
        let Source::Live { server, .. } = &*self.source else { return };
        // The harness's realtime probes stand in for a window, so they ask off the main thread as
        // one does: an answer asked inline holds the frame clock while the server moves on.
        if crate::headless() && !crate::harness_writes() {
            if delay.is_zero() {
                self.jobs.tx.send(work(server)).ok();
            }
            return;
        }
        let (server, out, wake) = (server.clone(), self.jobs.tx.clone(), (*self.waker).clone());
        rune::task::spawn_after("opencode-job", delay, move || {
            out.send(work(&server)).ok();
            if let Some(w) = wake {
                w();
            }
        })
        .ok();
    }

    /// Applies `apply` on the next poll rather than now, so an answer known at once still lands
    /// after the transition that asked for it.
    pub(crate) fn later(&self, apply: Apply) {
        self.jobs.window_tx.send(apply).ok();
        if let Some(w) = &*self.waker {
            w();
        }
    }

    /// Hands what a worker thread finished back to the app's thread: the next poll applies it.
    pub(crate) fn deliverer(&self) -> impl Fn(Apply) + Send + 'static {
        let (out, wake) = (self.jobs.window_tx.clone(), (*self.waker).clone());
        move |apply| {
            out.send(apply).ok();
            if let Some(w) = &wake {
                w();
            }
        }
    }

    /// Whether this window may change the server: live, with a person at it, not read-only.
    pub(crate) fn can_write(&self) -> bool {
        matches!(*self.source, Source::Live { allow_send: true, .. }) && self.fixture_run.stage.is_none()
    }

    fn drain_server_jobs(&mut self, tx: &mut Tx, bounded: bool, started: Instant) -> bool {
        // Snapshot channel before executing so newly enqueued work preserves strict next-poll FIFO.
        self.jobs.server_pending.extend(self.jobs.rx.try_iter());
        let mut ran = 0usize;
        while let Some(apply) = self.jobs.server_pending.pop_front() {
            apply(self, tx);
            ran += 1;
            if bounded && (ran >= MAX_JOBS_PER_FRAME || started.elapsed() >= JOB_SLICE_BUDGET) {
                break;
            }
        }
        if !self.jobs.server_pending.is_empty() {
            tx.wake_after(Duration::ZERO);
        }
        ran > 0
    }

    /// Lands finished server jobs on the checked-out server half (`servers::runtime::background`).
    pub(crate) fn poll_server_jobs(&mut self, tx: &mut Tx) -> bool {
        let bounded = !crate::headless() || crate::harness_writes();
        let any = self.drain_server_jobs(tx, bounded, Instant::now());
        let now = *self.clock;
        crate::connect::picker_reads::poll(self, now, tx);
        any
    }

    /// Lands finished window and active-server jobs, bounded by a per-frame slice in live mode.
    pub(crate) fn poll_jobs(&mut self, tx: &mut Tx) -> bool {
        let bounded = !crate::headless() || crate::harness_writes();
        let started = Instant::now();
        // Snapshot before executing so callbacks invoking `self.later(...)` always land next poll.
        self.jobs.window_pending.extend(self.jobs.window_rx.try_iter());
        let mut win_ran = 0usize;
        while let Some(apply) = self.jobs.window_pending.pop_front() {
            apply(self, tx);
            win_ran += 1;
            if bounded && (win_ran >= MAX_JOBS_PER_FRAME || started.elapsed() >= JOB_SLICE_BUDGET) {
                break;
            }
        }
        if !self.jobs.window_pending.is_empty() {
            tx.wake_after(Duration::ZERO);
        }
        let mut any = win_ran > 0;
        any |= self.drain_server_jobs(tx, bounded, started);
        let now = *self.clock;
        crate::connect::picker_reads::poll(self, now, tx);
        any |= crate::connect::picker_reads::sync_active(self, tx);
        // In headless mode (`!harness_writes()`), `job_after(Duration::ZERO, ...)` runs inline
        // and pushes its reply straight into `self.jobs.rx`. Drain it once so the active
        // directory's agents land in the same tick.
        if !bounded {
            let inline: Vec<Apply> = self.jobs.rx.try_iter().collect();
            if !inline.is_empty() {
                any = true;
                for apply in inline {
                    apply(self, tx);
                }
            }
        }
        any
    }
}
