//! Bounded per-frame stream drain (`poll`, `poll_background`) with explicit [`DrainPhase`] and
//! frame-shared [`StreamSliceState`] machines so bursts of inbox replies and peer stream events
//! share one tight `800 µs` budget across the active server and all parked servers without
//! starving either lane or multiplying budgets per server.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::time::Duration;

use opencode_kit::servers::ServerKey;
use rune::Tx;

use super::{react_heard, reply};
use crate::{App, windows};

const MAX_REPLIES: usize = 12;
const MAX_HEARD: usize = 16;
const STREAM_SLICE: Duration = Duration::from_micros(800);

/// Explicit frame-shared stream-drain slice state across the active server (`tick.stream`) and
/// all parked `.per_server(...)` drains within a single `tick::poll` pass.
#[derive(Clone, Copy, Default)]
enum StreamSliceState {
    /// Outside `tick::poll` or before any server has drained in this frame.
    #[default]
    Idle,
    /// Active within the current frame, tracking cumulative stream-drain time (`spent`, excluding
    /// unrelated stages between `INGEST_SERVERS` and `INGEST_STREAM`) and total items applied
    /// (`items_applied`) so the window guarantees `>= 1` item of forward progress per frame while
    /// bounding total multi-server drain time to one `STREAM_SLICE`.
    Active {
        spent: Duration,
        items_applied: usize,
    },
}

enum StreamSliceEvent {
    Reset,
    Enter { now: rune::time::Instant },
    Leave { elapsed: Duration, items_applied: usize },
}

enum StreamSliceEffect {
    None,
    Budget {
        deadline: rune::time::Instant,
        items_applied: usize,
    },
}

fn step_stream_slice(state: &mut StreamSliceState, event: StreamSliceEvent) -> StreamSliceEffect {
    match event {
        StreamSliceEvent::Reset => {
            *state = StreamSliceState::Idle;
            StreamSliceEffect::None
        }
        StreamSliceEvent::Enter { now } => {
            let (spent, items_applied) = match *state {
                StreamSliceState::Idle => (Duration::ZERO, 0),
                StreamSliceState::Active { spent, items_applied } => (spent, items_applied),
            };
            *state = StreamSliceState::Active { spent, items_applied };
            let remaining = STREAM_SLICE.saturating_sub(spent);
            StreamSliceEffect::Budget {
                deadline: now + remaining,
                items_applied,
            }
        }
        StreamSliceEvent::Leave {
            elapsed,
            items_applied,
        } => {
            let prev_spent = match *state {
                StreamSliceState::Idle => Duration::ZERO,
                StreamSliceState::Active { spent, .. } => spent,
            };
            *state = StreamSliceState::Active {
                spent: prev_spent.saturating_add(elapsed),
                items_applied,
            };
            StreamSliceEffect::None
        }
    }
}

/// Explicit per-server stream-drain phase so bursts of replies and SSE events share one tight
/// frame budget without starving either lane or mixing items across server/peer switches.
#[derive(Default)]
enum DrainPhase {
    #[default]
    Idle,
    /// Replies hit the slice budget before checking `peer::heard`; pull `heard` first next frame.
    HeardFirst,
    /// `peer::heard` yielded more events than fit in one frame; drain `queued` FIFO first.
    DrainingHeard {
        token: u64,
        queued: VecDeque<Rc<crate::events::Heard>>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DrainStop {
    Empty,
    Budget,
    Switched,
}

enum DrainEvent {
    HeardSettled {
        token: u64,
        remaining: VecDeque<Rc<crate::events::Heard>>,
        stop: DrainStop,
        more_in_peer: bool,
    },
    RepliesDeferred,
    RepliesDone {
        more_in_peer: bool,
    },
}

impl DrainPhase {
    /// Transitions to the next drain phase and returns whether to wake the next frame immediately.
    fn step(&mut self, event: DrainEvent) -> bool {
        match event {
            DrainEvent::HeardSettled {
                token,
                remaining,
                stop,
                more_in_peer,
            } => {
                if !remaining.is_empty() {
                    *self = Self::DrainingHeard {
                        token,
                        queued: remaining,
                    };
                    true
                } else {
                    *self = Self::Idle;
                    more_in_peer || stop != DrainStop::Empty
                }
            }
            DrainEvent::RepliesDeferred => {
                *self = Self::HeardFirst;
                true
            }
            DrainEvent::RepliesDone { more_in_peer } => {
                *self = Self::Idle;
                more_in_peer
            }
        }
    }
}

#[derive(Default)]
struct StreamBacklog {
    phases: RefCell<HashMap<ServerKey, DrainPhase>>,
    slice: Cell<StreamSliceState>,
}

static STREAM_BACKLOG: opencode_kernel::Slot<StreamBacklog> = opencode_kernel::Slot::new();

/// Resets the frame-shared [`StreamSliceState`] at `tick::poll` entry and exit so every frame
/// starts with a fresh `800 µs` budget shared across the active server and all parked servers.
pub(crate) fn reset_stream_slice(s: &mut App) {
    if let Some(slot) = s.kernel.slots.try_untracked(&STREAM_BACKLOG) {
        let mut state = slot.slice.get();
        let _ = step_stream_slice(&mut state, StreamSliceEvent::Reset);
        slot.slice.set(state);
    }
}

pub(crate) fn has_backlog(s: &App, key: &ServerKey) -> bool {
    s.kernel
        .slots
        .try_untracked(&STREAM_BACKLOG)
        .is_some_and(|slot| slot.phases.borrow().contains_key(key))
}

/// Approximate heap bytes retained by queued `DrainPhase::DrainingHeard` backlogs across active
/// and parked servers, deduplicating `Rc<Heard>` against `seen`.
pub(crate) fn backlog_bytes(s: &App, seen: &mut HashSet<usize>) -> usize {
    let Some(slot) = s.kernel.slots.try_untracked(&STREAM_BACKLOG) else {
        return 0;
    };
    let Ok(map) = slot.phases.try_borrow() else {
        return 0;
    };
    let mut total = map
        .capacity()
        .saturating_mul(std::mem::size_of::<ServerKey>() + std::mem::size_of::<DrainPhase>() + 1);
    for phase in map.values() {
        if let DrainPhase::DrainingHeard { queued, .. } = phase {
            total = total.saturating_add(
                queued
                    .capacity()
                    .saturating_mul(std::mem::size_of::<Rc<crate::events::Heard>>()),
            );
            for h in queued {
                total = total.saturating_add(crate::events::rc_heard_bytes(h, seen));
            }
        }
    }
    total
}

struct DrainBudget {
    bounded: bool,
    motion_wanted: bool,
    deadline: rune::time::Instant,
    server_key: ServerKey,
    peer_token: u64,
    touched: bool,
    changed: bool,
    reacted: usize,
    items_applied: usize,
}

impl DrainBudget {
    fn over_slice(&self) -> bool {
        self.bounded && rune::time::Instant::now() >= self.deadline
    }

    fn slice_exhausted(&self) -> bool {
        self.items_applied >= 1 && self.over_slice()
    }

    fn heard_exhausted(&self) -> bool {
        self.bounded && (self.reacted >= MAX_HEARD || self.slice_exhausted())
    }

    fn switched(&self, s: &App) -> bool {
        *crate::servers::runtime::active(s) != self.server_key
            || windows::peer::token(s) != self.peer_token
    }

    fn drain_replies(&mut self, s: &mut App, tx: &mut Tx) -> DrainStop {
        let mut replied = 0usize;
        loop {
            if self.bounded && (replied >= MAX_REPLIES || self.slice_exhausted()) {
                return DrainStop::Budget;
            }
            let Some(m) = s
                .inbox
                .as_ref()
                .and_then(crate::servers::runtime::InboxRx::try_recv)
            else {
                return DrainStop::Empty;
            };
            if !self.touched {
                windows::peer::touch(s);
                self.touched = true;
            }
            self.changed |= reply(s, m, tx);
            replied += 1;
            self.items_applied += 1;
            if self.switched(s) {
                return DrainStop::Switched;
            }
        }
    }

    fn drain_heard(
        &mut self,
        s: &mut App,
        tx: &mut Tx,
        queued: &mut VecDeque<Rc<crate::events::Heard>>,
    ) -> DrainStop {
        let mut need_heard_check = true;
        while !queued.is_empty() {
            if self.heard_exhausted() {
                return DrainStop::Budget;
            }
            let Some(h) = queued.pop_front() else {
                break;
            };
            self.changed |= react_heard(s, &h, self.motion_wanted, &mut need_heard_check, tx);
            self.reacted += 1;
            self.items_applied += 1;
            if self.switched(s) {
                return DrainStop::Switched;
            }
        }
        DrainStop::Empty
    }

    fn pull_and_drain_heard(
        &mut self,
        s: &mut App,
        tx: &mut Tx,
        phase: &mut DrainPhase,
    ) -> (DrainStop, bool) {
        if self.heard_exhausted() {
            let wake = phase.step(DrainEvent::RepliesDeferred);
            return (DrainStop::Budget, wake);
        }
        let (heard, more_in_peer) = windows::peer::heard(
            s,
            self.deadline,
            MAX_HEARD.saturating_sub(self.reacted),
            self.items_applied,
        );
        let mut queued: VecDeque<Rc<crate::events::Heard>> = heard.into();
        let stop = self.drain_heard(s, tx, &mut queued);
        let wake = phase.step(DrainEvent::HeardSettled {
            token: self.peer_token,
            remaining: queued,
            stop,
            more_in_peer,
        });
        (stop, wake)
    }

    fn replies_then_heard(&mut self, s: &mut App, tx: &mut Tx, phase: &mut DrainPhase) -> bool {
        match self.drain_replies(s, tx) {
            DrainStop::Budget | DrainStop::Switched => phase.step(DrainEvent::RepliesDeferred),
            DrainStop::Empty if self.heard_exhausted() => phase.step(DrainEvent::RepliesDeferred),
            DrainStop::Empty => self.pull_and_drain_heard(s, tx, phase).1,
        }
    }
}

/// Takes what came in on the active server since the last poll within the frame-shared slice
/// budget, waking the next frame immediately when more replies or stream events remain.
pub(crate) fn poll(s: &mut App, tx: &mut Tx) -> bool {
    poll_with_mode(s, tx, false)
}

/// Takes what came in on a parked `.per_server(...)` server within the same frame-shared slice
/// budget, yielding immediately to `BG_SRV_WAKE_KEY` / `STREAM_BACKLOG` once the slice is spent.
pub(crate) fn poll_background(s: &mut App, tx: &mut Tx) -> bool {
    poll_with_mode(s, tx, true)
}

fn poll_with_mode(s: &mut App, tx: &mut Tx, background: bool) -> bool {
    let entered_at = rune::time::Instant::now();
    let bounded = !crate::headless() || crate::harness_writes();
    let server_key = crate::servers::runtime::active(s).clone();
    let peer_token = windows::peer::token(s);
    let prev = s
        .kernel
        .slots
        .try_untracked(&STREAM_BACKLOG)
        .and_then(|slot| slot.phases.borrow_mut().remove(&server_key))
        .unwrap_or_default();

    let (deadline, items_applied) = {
        let slot = s.kernel.slots.get_or_default_untracked(&STREAM_BACKLOG);
        let mut state = slot.slice.get();
        let StreamSliceEffect::Budget {
            deadline,
            items_applied,
        } = step_stream_slice(&mut state, StreamSliceEvent::Enter { now: entered_at })
        else {
            unreachable!("StreamSliceEvent::Enter always yields Budget")
        };
        slot.slice.set(state);
        (deadline, items_applied)
    };

    if bounded && items_applied >= 1 && entered_at >= deadline {
        let has_work = !matches!(prev, DrainPhase::Idle)
            || s.inbox
                .as_ref()
                .is_some_and(crate::servers::runtime::InboxRx::has_pending)
            || windows::peer::has_pending_events(rune::Tracked::untracked(&s.store));
        if !matches!(prev, DrainPhase::Idle) {
            s.kernel
                .slots
                .get_or_default_untracked(&STREAM_BACKLOG)
                .phases
                .borrow_mut()
                .insert(server_key, prev);
        }
        if has_work {
            if background {
                crate::tick::note_bg_server_stream_backlog(s, tx);
            } else {
                tx.wake_after(Duration::ZERO);
            }
        }
        s.poll_recent_reload(tx);
        return s.settle_picks();
    }

    let mut b = DrainBudget {
        bounded,
        motion_wanted: crate::motion_log::wanted(),
        deadline,
        server_key,
        peer_token,
        touched: false,
        changed: false,
        reacted: 0,
        items_applied,
    };
    let mut phase = DrainPhase::Idle;

    let wake_now = match prev {
        DrainPhase::DrainingHeard { token, mut queued } if token == b.peer_token => {
            let stop = b.drain_heard(s, tx, &mut queued);
            if !queued.is_empty() || stop != DrainStop::Empty {
                phase.step(DrainEvent::HeardSettled {
                    token,
                    remaining: queued,
                    stop,
                    more_in_peer: false,
                })
            } else {
                b.replies_then_heard(s, tx, &mut phase)
            }
        }
        DrainPhase::HeardFirst => {
            let (stop, heard_wake) = b.pull_and_drain_heard(s, tx, &mut phase);
            if !matches!(phase, DrainPhase::Idle)
                || stop != DrainStop::Empty
                || b.slice_exhausted()
            {
                heard_wake || stop != DrainStop::Empty || b.slice_exhausted()
            } else {
                match b.drain_replies(s, tx) {
                    DrainStop::Budget | DrainStop::Switched => {
                        phase.step(DrainEvent::RepliesDeferred)
                    }
                    DrainStop::Empty => phase.step(DrainEvent::RepliesDone {
                        more_in_peer: heard_wake,
                    }),
                }
            }
        }
        DrainPhase::Idle | DrainPhase::DrainingHeard { .. } => {
            b.replies_then_heard(s, tx, &mut phase)
        }
    };

    {
        let elapsed = rune::time::Instant::now().saturating_duration_since(entered_at);
        let slot = s.kernel.slots.get_or_default_untracked(&STREAM_BACKLOG);
        let mut state = slot.slice.get();
        let _ = step_stream_slice(
            &mut state,
            StreamSliceEvent::Leave {
                elapsed,
                items_applied: b.items_applied,
            },
        );
        slot.slice.set(state);
        if !matches!(phase, DrainPhase::Idle) {
            slot.phases.borrow_mut().insert(b.server_key, phase);
        }
    }
    if wake_now {
        if background {
            crate::tick::note_bg_server_stream_backlog(s, tx);
        } else {
            tx.wake_after(Duration::ZERO);
        }
    }
    s.poll_recent_reload(tx);
    b.changed | s.settle_picks()
}