//! Explicit per-connection FIFO outbound queue for `experimental.browser` v4 (`state` and
//! `result` HTTP POSTs), backed by Rune's shared task pool (`rune::task::spawn` /
//! `rune::task::spawn_after`) so idle attachments hold zero `browser-rpc-out` OS threads and
//! transient state-publish retries never sleep on a worker thread.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use opencode_kit::browser_rpc::{BrowserState, LocationRef, Outcome, RpcCallError, failure_code};
use opencode_kit::client::Server;

const STATE_RETRY_MIN_MS: u64 = 250;
const STATE_RETRY_MAX_MS: u64 = 10_000;
const MAX_OUTBOUND_QUEUE: usize = 128;
const MAX_CANCELLED_IDS: usize = 256;

/// Messages sent from the UI thread to one attachment's ordered FIFO HTTP queue.
pub(in super::super) enum OutboundMsg {
    State(BrowserState),
    Result { request_id: String, outcome: Outcome },
}

/// Explicit lifecycle state of one connection's serial outbound drain.
enum DrainState {
    /// No task running or scheduled; holds zero OS threads while idle.
    Idle,
    /// One shared task-pool worker owns the serial drain loop.
    Draining,
    /// A transient `browser_rpc_state` error is waiting on `rune::task::spawn_after` before
    /// retrying `state` (zero worker threads parked during backoff).
    RetryScheduled { state: BrowserState, delay_ms: u64 },
    /// Connection ended or disposed; queued work discarded and future sends ignored.
    Stopped,
}

enum DrainEvent {
    Enqueue(OutboundMsg),
    NextItem,
    StateRetry { state: BrowserState, failed_delay_ms: Option<u64> },
    RetryDue,
    SpawnFailed,
    Stop,
}

enum DrainEffect {
    None,
    SpawnDrain,
    ScheduleRetry(Duration),
    RunItem { msg: OutboundMsg, retry_delay_ms: Option<u64> },
}

struct QueueInner {
    state: DrainState,
    pending: VecDeque<OutboundMsg>,
    cancelled: VecDeque<String>,
}

impl QueueInner {
    fn coalesce_front_state(&mut self, mut state: BrowserState) -> BrowserState {
        while matches!(self.pending.front(), Some(OutboundMsg::State(_))) {
            if let Some(OutboundMsg::State(newer)) = self.pending.pop_front() {
                state = newer;
            }
        }
        state
    }

    fn push_bounded(&mut self, msg: OutboundMsg) {
        if let OutboundMsg::State(newer) = msg {
            if let Some(OutboundMsg::State(slot)) = self.pending.back_mut() {
                *slot = newer;
                return;
            }
            if self.pending.len() < MAX_OUTBOUND_QUEUE {
                self.pending.push_back(OutboundMsg::State(newer));
            }
            return;
        }
        if self.pending.len() < MAX_OUTBOUND_QUEUE {
            self.pending.push_back(msg);
        }
    }

    fn step(&mut self, event: DrainEvent) -> DrainEffect {
        match event {
            DrainEvent::Enqueue(msg) => {
                if matches!(self.state, DrainState::Stopped) {
                    return DrainEffect::None;
                }
                let msg = match (&mut self.state, msg) {
                    (DrainState::RetryScheduled { state: retrying, .. }, OutboundMsg::State(newer))
                        if self.pending.is_empty() =>
                    {
                        *retrying = newer;
                        return DrainEffect::None;
                    }
                    (_, msg) => msg,
                };
                self.push_bounded(msg);
                if matches!(self.state, DrainState::Idle) {
                    self.state = DrainState::Draining;
                    return DrainEffect::SpawnDrain;
                }
                DrainEffect::None
            }
            DrainEvent::NextItem => {
                if !matches!(self.state, DrainState::Draining) {
                    return DrainEffect::None;
                }
                match self.pending.pop_front() {
                    None => {
                        self.state = DrainState::Idle;
                        DrainEffect::None
                    }
                    Some(OutboundMsg::State(state)) => {
                        let latest = self.coalesce_front_state(state);
                        DrainEffect::RunItem {
                            msg: OutboundMsg::State(latest),
                            retry_delay_ms: None,
                        }
                    }
                    Some(res @ OutboundMsg::Result { .. }) => {
                        DrainEffect::RunItem { msg: res, retry_delay_ms: None }
                    }
                }
            }
            DrainEvent::StateRetry { state, failed_delay_ms } => {
                if !matches!(self.state, DrainState::Draining) {
                    return DrainEffect::None;
                }
                let latest = self.coalesce_front_state(state);
                let wait_ms = failed_delay_ms
                    .map_or(STATE_RETRY_MIN_MS, |prev| prev.saturating_mul(2).min(STATE_RETRY_MAX_MS));
                self.state = DrainState::RetryScheduled { state: latest, delay_ms: wait_ms };
                DrainEffect::ScheduleRetry(Duration::from_millis(wait_ms))
            }
            DrainEvent::RetryDue => {
                let prev = std::mem::replace(&mut self.state, DrainState::Idle);
                match prev {
                    DrainState::RetryScheduled { state, delay_ms } => {
                        let latest = self.coalesce_front_state(state);
                        self.state = DrainState::Draining;
                        DrainEffect::RunItem {
                            msg: OutboundMsg::State(latest),
                            retry_delay_ms: Some(delay_ms),
                        }
                    }
                    other => {
                        self.state = other;
                        DrainEffect::None
                    }
                }
            }
            DrainEvent::SpawnFailed => {
                if matches!(self.state, DrainState::Draining | DrainState::RetryScheduled { .. }) {
                    self.state = DrainState::Idle;
                }
                DrainEffect::None
            }
            DrainEvent::Stop => {
                self.state = DrainState::Stopped;
                self.pending.clear();
                DrainEffect::None
            }
        }
    }
}

struct Shared {
    server: Server,
    location: LocationRef,
    session_id: String,
    connection_id: String,
    stopped: AtomicBool,
    inner: Mutex<QueueInner>,
}

impl Shared {
    fn lock_inner(&self) -> std::sync::MutexGuard<'_, QueueInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    fn is_cancelled(&self, req_id: &str) -> bool {
        self.lock_inner().cancelled.iter().any(|r| r == req_id)
    }
}

/// Disarms on normal loop exit; stops the queue if a task unwinds unexpectedly so `Draining`
/// can never remain wedged.
struct PanicStop<'a> {
    shared: &'a Shared,
    armed: bool,
}

impl Drop for PanicStop<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.shared.lock_inner().step(DrainEvent::Stop);
        }
    }
}

/// Ordered, bounded FIFO outbound HTTP dispatcher scoped to one `connection_id`.
pub(in super::super) struct OutboundWorker {
    connection_id: String,
    shared: Arc<Shared>,
}

impl OutboundWorker {
    pub(super) fn new(
        server: Server,
        location: LocationRef,
        session_id: String,
        connection_id: String,
    ) -> Self {
        let shared = Arc::new(Shared {
            server,
            location,
            session_id,
            connection_id: connection_id.clone(),
            stopped: AtomicBool::new(false),
            inner: Mutex::new(QueueInner {
                state: DrainState::Idle,
                pending: VecDeque::new(),
                cancelled: VecDeque::new(),
            }),
        });
        Self { connection_id, shared }
    }

    pub(super) fn connection_id(&self) -> &str {
        &self.connection_id
    }

    pub(super) fn enqueue(&self, msg: OutboundMsg) {
        let eff = self.shared.lock_inner().step(DrainEvent::Enqueue(msg));
        if matches!(eff, DrainEffect::SpawnDrain) {
            spawn_drain(Arc::clone(&self.shared));
        }
    }

    /// FIFO-evicting cancellation tracker so a 256th cancel never clears the 255th entry.
    pub(super) fn mark_cancelled(&self, request_id: &str) {
        let mut inner = self.shared.lock_inner();
        if !inner.cancelled.iter().any(|r| r == request_id) {
            if inner.cancelled.len() >= MAX_CANCELLED_IDS {
                inner.cancelled.pop_front();
            }
            inner.cancelled.push_back(request_id.to_owned());
        }
    }

    pub(super) fn stop(&self) {
        self.shared.stopped.store(true, Ordering::Release);
        let _ = self.shared.lock_inner().step(DrainEvent::Stop);
    }
}

impl Drop for OutboundWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

fn spawn_drain(shared: Arc<Shared>) {
    let task_shared = Arc::clone(&shared);
    if rune::task::spawn("browser-rpc-out", move || run_drain(task_shared, None)).is_err() {
        let _ = shared.lock_inner().step(DrainEvent::SpawnFailed);
    }
}

fn schedule_retry(shared: Arc<Shared>, delay: Duration) {
    let task_shared = Arc::clone(&shared);
    if rune::task::spawn_after("browser-rpc-out", delay, move || {
        if task_shared.is_stopped() {
            return;
        }
        let eff = task_shared.lock_inner().step(DrainEvent::RetryDue);
        if let DrainEffect::RunItem { msg, retry_delay_ms } = eff {
            run_drain(task_shared, Some((msg, retry_delay_ms)));
        }
    })
    .is_err()
    {
        let _ = shared.lock_inner().step(DrainEvent::SpawnFailed);
    }
}

fn run_drain(shared: Arc<Shared>, mut first: Option<(OutboundMsg, Option<u64>)>) {
    let mut guard = PanicStop { shared: &shared, armed: true };
    loop {
        if shared.is_stopped() {
            let _ = shared.lock_inner().step(DrainEvent::Stop);
            guard.armed = false;
            return;
        }
        let (msg, retry_delay_ms) = match first.take() {
            Some(pair) => pair,
            None => match shared.lock_inner().step(DrainEvent::NextItem) {
                DrainEffect::RunItem { msg, retry_delay_ms } => (msg, retry_delay_ms),
                DrainEffect::None | DrainEffect::SpawnDrain | DrainEffect::ScheduleRetry(_) => {
                    guard.armed = false;
                    return;
                }
            },
        };
        match msg {
            OutboundMsg::State(state) => {
                match shared.server.browser_rpc_state(
                    &shared.location,
                    &shared.session_id,
                    &shared.connection_id,
                    &state,
                ) {
                    Ok(())
                    | Err(
                        RpcCallError::Unavailable(_)
                        | RpcCallError::Unsupported(_)
                        | RpcCallError::InvalidInput(_)
                        | RpcCallError::Aborted,
                    ) => {}
                    Err(_) => {
                        if shared.is_stopped() {
                            let _ = shared.lock_inner().step(DrainEvent::Stop);
                            guard.armed = false;
                            return;
                        }
                        let eff = shared.lock_inner().step(DrainEvent::StateRetry {
                            state,
                            failed_delay_ms: retry_delay_ms,
                        });
                        guard.armed = false;
                        if let DrainEffect::ScheduleRetry(delay) = eff {
                            schedule_retry(Arc::clone(&shared), delay);
                        }
                        return;
                    }
                }
            }
            OutboundMsg::Result { request_id, outcome } => {
                if !shared.is_stopped() && !shared.is_cancelled(&request_id) {
                    send_result(
                        &shared.server,
                        &shared.location,
                        &shared.session_id,
                        &shared.connection_id,
                        &request_id,
                        &outcome,
                    );
                }
            }
        }
    }
}

fn send_result(
    server: &Server,
    location: &LocationRef,
    session_id: &str,
    connection_id: &str,
    request_id: &str,
    outcome: &Outcome,
) {
    let outcome = match server.browser_rpc_result(location, session_id, connection_id, request_id, outcome) {
        Ok(()) => return,
        Err(RpcCallError::InvalidInput(msg)) => Outcome::fail(failure_code::OPERATION_FAILED, msg),
        Err(_) => return,
    };
    drop(server.browser_rpc_result(location, session_id, connection_id, request_id, &outcome));
}
