//! One event stream for several windows of one app: each window has its own serial fetch and
//! write queues (borrowing shared task-pool workers only when active, `connect_workers`), while
//! `/api/event` is read once per server
//! and every event, reconnect and stream error reaches whoever subscribed to its hub.

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use rune_core::Waker;
use rune_core::task::Queue;
use rune_core::time::Instant;

#[cfg(target_arch = "wasm32")]
use super::worker::read_events;
#[cfg(not(target_arch = "wasm32"))]
use super::worker::start_events;
use super::worker::spawn_workers;
use super::{Incoming, Request, Server, Write};

/// Capacity above which a drained subscriber queue shrinks back down to [`SUB_QUEUE_SHRINK_FLOOR`].
const SUB_QUEUE_SHRINK_TRIGGER: usize = 64;
/// Retained capacity floor after shrinking an oversized subscriber queue.
const SUB_QUEUE_SHRINK_FLOOR: usize = 16;

/// The shared event stream of one server. Natively, its stream multiplexes onto the process-wide
/// `opencode-events-rune` poller and deregisters/closes its socket FD immediately when dropped
/// (SSE heartbeats are filtered before sending; stream errors and reconnects also deliver through
/// the channel), fanning out directly on delivery with no intermediate fan-out thread.
pub struct EventHub {
    base: String,
    fan: Arc<Mutex<Fan>>,
    #[cfg(not(target_arch = "wasm32"))]
    stream: Option<Arc<super::streams::Stream>>,
}

/// Where a hub's stream goes.
enum Fan {
    /// To these subscribers, each woken once per batch. On native targets `inbox` is stored here
    /// so `EventHub::drop` disconnects the sender immediately and stream delivery drains it
    /// in-order under the mutex without a dedicated `opencode-events-fan` thread.
    Open {
        subs: Vec<Sub>,
        #[cfg(not(target_arch = "wasm32"))]
        inbox: Receiver<Incoming>,
    },
    /// Nowhere: the hub dropped, its inbox closed, and its socket closes on the shared poller.
    Closed,
}

/// Outcome of pushing a message or batch into one subscriber's coalescing queue.
enum SendOutcome {
    Sent,
    Quiet,
    Closed,
}

/// Wakers collected under the `fan` mutex and invoked after releasing it (inline for 0 or 1
/// subscriber so the common single-window path allocates nothing).
enum Wakes {
    None,
    One(Waker),
    Many(Vec<Waker>),
}

impl Wakes {
    fn push(&mut self, wake: Waker) {
        match std::mem::replace(self, Self::None) {
            Self::None => *self = Self::One(wake),
            Self::One(first) => *self = Self::Many(vec![first, wake]),
            Self::Many(mut list) => {
                list.push(wake);
                *self = Self::Many(list);
            }
        }
    }

    fn wake_all(self) {
        match self {
            Self::None => {}
            Self::One(w) => w(),
            Self::Many(list) => {
                for w in list {
                    w();
                }
            }
        }
    }
}

struct SubQueue {
    items: VecDeque<Incoming>,
    closed: bool,
}

/// Coalescing subscriber queue returned by [`EventHub::subscribe`] and [`EventHub::subscribe_to`].
///
/// Consecutive same-key text/reasoning deltas and `session.tool.progress` snapshots coalesce in
/// place even while the consumer window is busy, minimized, or parked on another server, dropping
/// superseded payloads outside the queue lock.
pub struct EventReceiver {
    queue: Arc<Mutex<SubQueue>>,
    non_empty: Arc<AtomicBool>,
}

/// Non-blocking draining iterator over queued items in an [`EventReceiver`].
pub struct EventTryIter<'a> {
    rx: &'a EventReceiver,
}

impl Iterator for EventTryIter<'_> {
    type Item = Incoming;

    fn next(&mut self) -> Option<Self::Item> {
        self.rx.try_recv().ok()
    }
}

impl EventReceiver {
    /// Lock-free O(1) readiness probe.
    #[inline]
    pub fn has_pending(&self) -> bool {
        self.non_empty.load(Ordering::Acquire)
    }

    /// Pops the oldest queued item without blocking.
    pub fn try_recv(&self) -> Result<Incoming, TryRecvError> {
        if !self.non_empty.load(Ordering::Acquire) {
            return Err(TryRecvError::Empty);
        }
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let item = q.items.pop_front();
        let empty = q.items.is_empty();
        if empty && q.items.capacity() > SUB_QUEUE_SHRINK_TRIGGER {
            q.items.shrink_to(SUB_QUEUE_SHRINK_FLOOR);
        }
        self.non_empty.store(!empty, Ordering::Release);
        item.ok_or(TryRecvError::Empty)
    }

    /// Non-blocking iterator draining currently queued items in FIFO order.
    pub fn try_iter(&self) -> EventTryIter<'_> {
        EventTryIter { rx: self }
    }

    /// Drains up to `limit` queued items into `dst`, coalescing with already-buffered entries in
    /// `dst` via [`try_coalesce_stream_event`]. Superseded items are pushed onto `dropped` instead
    /// of being freed under the queue lock. Returns `(drained_count, has_more)`.
    pub fn drain_coalesced_into(
        &self,
        dst: &mut VecDeque<Incoming>,
        limit: usize,
        dropped: &mut Vec<Incoming>,
    ) -> (usize, bool) {
        if limit == 0 || !self.non_empty.load(Ordering::Acquire) {
            return (0, self.non_empty.load(Ordering::Acquire));
        }
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let mut drained = 0usize;
        while drained < limit
            && let Some(m) = q.items.pop_front()
        {
            drained += 1;
            match try_coalesce_stream_event(dst, m) {
                CoalesceOutcome::Coalesced(old) => dropped.push(old),
                CoalesceOutcome::Unchanged(m) => dst.push_back(m),
            }
        }
        let more = !q.items.is_empty();
        if !more && q.items.capacity() > SUB_QUEUE_SHRINK_TRIGGER {
            q.items.shrink_to(SUB_QUEUE_SHRINK_FLOOR);
        }
        self.non_empty.store(more, Ordering::Release);
        (drained, more)
    }

    /// Non-blocking approximate heap bytes retained by queued items (for export-time attribution).
    pub fn estimated_bytes_dedup(&self, seen: &mut HashSet<usize>) -> usize {
        let Ok(q) = self.queue.try_lock() else {
            return 0;
        };
        q.items
            .capacity()
            .saturating_mul(std::mem::size_of::<Incoming>())
            .saturating_add(q.items.iter().fold(0usize, |acc, m| acc.saturating_add(m.heap_bytes_dedup(seen))))
    }
}

impl Drop for EventReceiver {
    fn drop(&mut self) {
        let drained = {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.closed = true;
            self.non_empty.store(false, Ordering::Release);
            std::mem::take(&mut q.items)
        };
        drop(drained);
    }
}

/// One subscriber: its coalescing queue, its waker, and the one event type it takes, if it takes
/// only one.
struct Sub {
    queue: Arc<Mutex<SubQueue>>,
    non_empty: Arc<AtomicBool>,
    wake: Waker,
    only: Option<&'static str>,
}

impl Sub {
    fn wants(&self, m: &Incoming) -> bool {
        self.only.is_none_or(|ty| {
            matches!(m, Incoming::Event { ty: t, .. } if t == ty)
                || (ty == "session.tool.progress" && matches!(m, Incoming::ToolProgress { .. }))
        })
    }

    fn push_locked(q: &mut SubQueue, non_empty: &AtomicBool, m: Incoming, retired: &mut Vec<Incoming>) {
        match try_coalesce_stream_event(&mut q.items, m) {
            CoalesceOutcome::Coalesced(old) => retired.push(old),
            CoalesceOutcome::Unchanged(m) => q.items.push_back(m),
        }
        non_empty.store(!q.items.is_empty(), Ordering::Release);
    }

    fn send_one_cloned(&self, m: &Incoming, retired: &mut Vec<Incoming>) -> SendOutcome {
        if !self.wants(m) {
            return SendOutcome::Quiet;
        }
        let cloned = m.clone();
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.closed {
            drop(q);
            retired.push(cloned);
            return SendOutcome::Closed;
        }
        Self::push_locked(&mut q, &self.non_empty, cloned, retired);
        SendOutcome::Sent
    }

    fn send_one_owned(&self, m: Incoming, retired: &mut Vec<Incoming>) -> SendOutcome {
        if !self.wants(&m) {
            retired.push(m);
            return SendOutcome::Quiet;
        }
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.closed {
            drop(q);
            retired.push(m);
            return SendOutcome::Closed;
        }
        Self::push_locked(&mut q, &self.non_empty, m, retired);
        SendOutcome::Sent
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn send_cloned(&self, batch: &VecDeque<Incoming>, retired: &mut Vec<Incoming>) -> SendOutcome {
        if !batch.iter().any(|m| self.wants(m)) {
            return SendOutcome::Quiet;
        }
        let cloned: Vec<Incoming> = batch.iter().filter(|m| self.wants(m)).cloned().collect();
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.closed {
            drop(q);
            retired.extend(cloned);
            return SendOutcome::Closed;
        }
        for m in cloned {
            Self::push_locked(&mut q, &self.non_empty, m, retired);
        }
        SendOutcome::Sent
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn send_owned(&self, batch: VecDeque<Incoming>, retired: &mut Vec<Incoming>) -> SendOutcome {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.closed {
            drop(q);
            retired.extend(batch);
            return SendOutcome::Closed;
        }
        let mut sent = false;
        for m in batch {
            if self.wants(&m) {
                Self::push_locked(&mut q, &self.non_empty, m, retired);
                sent = true;
            } else {
                retired.push(m);
            }
        }
        if sent { SendOutcome::Sent } else { SendOutcome::Quiet }
    }
}

fn close_fan(fan: &Mutex<Fan>) {
    // Drop the previous `Fan` (`inbox` and any subscriber wakers) outside the lock so no `Drop`
    // implementation can re-enter `fan`.
    let old = {
        let mut guard = fan.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::replace(&mut *guard, Fan::Closed)
    };
    drop(old);
}

impl EventHub {
    /// Opens `server`'s event stream, dropped and reopened after `idle` of silence.
    pub fn start(server: Server, idle: Duration) -> EventHub {
        let (events, inbox) = channel();
        let base = server.base.clone();
        // The page has no threads: the stream is a task on its event loop, and Rune drains what
        // it heard to the subscribers.
        #[cfg(target_arch = "wasm32")]
        let fan = {
            let fan = Arc::new(Mutex::new(Fan::Open { subs: Vec::new() }));
            let to = fan.clone();
            let wake: Waker = Arc::new(|| {});
            if let Err(e) = rune_core::task::serve("opencode-events-fan", inbox, move |m| fan_one(m, &to)) {
                eprintln!("opencode-kit: couldn't start opencode-events-fan task: {e}");
                close_fan(&fan);
            } else {
                read_events(&server, idle, &events, &wake);
            }
            fan
        };
        #[cfg(not(target_arch = "wasm32"))]
        let (fan, stream) = {
            let fan = Arc::new(Mutex::new(Fan::Open { subs: Vec::new(), inbox }));
            let to = fan.clone();
            let wake: Waker = Arc::new(move || drain_fan(&to));
            match start_events(&server, idle, &events, &wake) {
                Ok(stream) => (fan, Some(stream)),
                Err(e) => {
                    eprintln!("opencode-kit: couldn't start opencode-events task: {e}");
                    close_fan(&fan);
                    (fan, None)
                }
            }
        };
        EventHub {
            base,
            fan,
            #[cfg(not(target_arch = "wasm32"))]
            stream,
        }
    }

    /// The server whose stream this is.
    pub fn base(&self) -> &str {
        &self.base
    }

    /// Everything the stream says from now on, with `wake` called once per batch.
    pub fn subscribe(&self, wake: Waker) -> EventReceiver {
        self.add(wake, None)
    }

    /// Only the stream's events of type `ty` from now on, with `wake` called once per batch that
    /// has one: for a reader that answers them sooner than a window's next frame. Its main
    /// subscription still gets them too.
    pub fn subscribe_to(&self, ty: &'static str, wake: Waker) -> EventReceiver {
        self.add(wake, Some(ty))
    }

    fn add(&self, wake: Waker, only: Option<&'static str>) -> EventReceiver {
        let queue = Arc::new(Mutex::new(SubQueue { items: VecDeque::new(), closed: false }));
        let non_empty = Arc::new(AtomicBool::new(false));
        let sub = Sub { queue: Arc::clone(&queue), non_empty: Arc::clone(&non_empty), wake, only };
        #[cfg(not(target_arch = "wasm32"))]
        let (wakes, dead, retired) = {
            let mut guard = self.fan.lock().unwrap_or_else(|e| e.into_inner());
            match &mut *guard {
                Fan::Open { subs, inbox } => {
                    let out = flush_inbox(subs, inbox);
                    subs.push(sub);
                    out
                }
                Fan::Closed => (Wakes::None, Vec::new(), Vec::new()),
            }
        };
        #[cfg(not(target_arch = "wasm32"))]
        {
            drop(retired);
            drop(dead);
            wakes.wake_all();
        }
        #[cfg(target_arch = "wasm32")]
        if let Fan::Open { subs } = &mut *self.fan.lock().unwrap_or_else(|e| e.into_inner()) {
            subs.push(sub);
        }
        EventReceiver { queue, non_empty }
    }
}

impl Drop for EventHub {
    fn drop(&mut self) {
        close_fan(&self.fan);
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(stream) = self.stream.take() {
            stream.close();
            super::sse_reactor::on_stream_closed();
        }
    }
}

/// The key a stream event's data carries the time the hub heard it under, in microseconds from
/// the process's first hub (`heard_at` reads it back), for timing an event to the frame that
/// shows it.
pub const HUB_AT: &str = "hubAt";

static EPOCH: OnceLock<Instant> = OnceLock::new();

/// When the hub heard stream event `data`.
pub fn heard_at(data: &serde_json::Value) -> Option<Instant> {
    Some(*EPOCH.get()? + Duration::from_micros(data[HUB_AT].as_u64()?))
}

fn can_coalesce_delta(prev: &Incoming, next: &Incoming) -> bool {
    let (
        Incoming::Event { ty: prev_ty, data: prev_data },
        Incoming::Event { ty: next_ty, data: next_data },
    ) = (prev, next) else {
        return false;
    };
    if prev_ty != next_ty || !matches!(prev_ty.as_str(), "session.text.delta" | "session.reasoning.delta") {
        return false;
    }
    let (Some(pm), Some(nm)) = (prev_data.as_object(), next_data.as_object()) else {
        return false;
    };
    let same_id = |k: &str| {
        pm.get(k).and_then(serde_json::Value::as_str).is_some_and(|s| !s.is_empty())
            && pm.get(k) == nm.get(k)
    };
    same_id("sessionID")
        && same_id("assistantMessageID")
        && pm.get("ordinal") == nm.get("ordinal")
        && pm.get("partID") == nm.get("partID")
        && pm.get("delta").is_some_and(serde_json::Value::is_string)
        && nm.get("delta").is_some_and(serde_json::Value::is_string)
}

/// Non-empty `(sessionID, assistantMessageID, id)` key for a coalescable `session.tool.progress`
/// event carrying an object `metadata` payload.
fn tool_progress_key(m: &Incoming) -> Option<(&str, &str, &str)> {
    match m {
        Incoming::ToolProgress { session_id, assistant_message_id, id, .. }
            if !session_id.is_empty() && !assistant_message_id.is_empty() && !id.is_empty() =>
        {
            Some((session_id, assistant_message_id, id))
        }
        Incoming::Event { ty, data } if ty == "session.tool.progress" => {
            let obj = data.as_object()?;
            if !obj.get("metadata").is_some_and(serde_json::Value::is_object) {
                return None;
            }
            let sid = obj.get("sessionID").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty())?;
            let mid = obj.get("assistantMessageID").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty())?;
            let id = obj.get("id").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty())?;
            Some((sid, mid, id))
        }
        _ => None,
    }
}

/// Merges adjacent `session.text.delta`, `session.reasoning.delta`, or matching
/// `Incoming::ToolProgress` events in place, keeping `prev`'s `hubAt` timestamp so `stream.paint`
/// latency reflects the oldest unshown delta.
pub fn try_coalesce_delta(prev: &mut Incoming, next: &Incoming) -> bool {
    if let (
        Incoming::ToolProgress {
            session_id: psid,
            assistant_message_id: pmid,
            id: pid,
            directory: pdir,
            raw_metadata: pmeta,
        },
        Incoming::ToolProgress {
            session_id: nsid,
            assistant_message_id: nmid,
            id: nid,
            directory: ndir,
            raw_metadata: nmeta,
        },
    ) = (&mut *prev, next)
    {
        if !psid.is_empty() && !pmid.is_empty() && !pid.is_empty() && psid == nsid && pmid == nmid && pid == nid {
            *pmeta = Arc::clone(nmeta);
            *pdir = ndir.clone();
            return true;
        }
        return false;
    }
    if !can_coalesce_delta(prev, next) {
        return false;
    }
    if let (
        Incoming::Event { data: prev_data, .. },
        Incoming::Event { data: next_data, .. },
    ) = (prev, next)
        && let (Some(pm), Some(nm)) = (prev_data.as_object_mut(), next_data.as_object())
        && let (Some(serde_json::Value::String(dst)), Some(serde_json::Value::String(src))) =
            (pm.get_mut("delta"), nm.get("delta"))
    {
        dst.push_str(src);
        return true;
    }
    false
}

enum CoalesceMatch {
    Replace(usize),
    MergeDelta(usize),
}

fn find_coalesce_target(queue: &VecDeque<Incoming>, next: &Incoming) -> Option<CoalesceMatch> {
    if let Some((sid, mid, id)) = tool_progress_key(next) {
        for (idx, prev) in queue.iter().enumerate().rev() {
            match prev {
                Incoming::ToolProgress { session_id: psid, assistant_message_id: pmid, id: pid, .. } => {
                    if psid == sid && pmid == mid && pid == id {
                        return Some(CoalesceMatch::Replace(idx));
                    }
                }
                Incoming::Event { ty: pty, data: pdata } => {
                    if pty == "session.deleted" {
                        return None;
                    }
                    if pdata.get("sessionID").and_then(serde_json::Value::as_str) == Some(sid) {
                        match pty.as_str() {
                            "session.tool.progress" => {
                                if pdata.get("assistantMessageID").and_then(serde_json::Value::as_str) == Some(mid)
                                    && pdata.get("id").and_then(serde_json::Value::as_str) == Some(id)
                                {
                                    return Some(CoalesceMatch::Replace(idx));
                                }
                            }
                            "session.text.delta" | "session.reasoning.delta" => {}
                            // Any other event for the same session (tool.called/success/failed,
                            // step.*, execution.*, revert.*, compaction.*, etc.) is a hard barrier.
                            _ => return None,
                        }
                    }
                }
                // Non-event stream lifecycle / status messages act as hard barriers.
                _ => return None,
            }
        }
        return None;
    }

    let Incoming::Event { ty, data } = next else {
        return None;
    };
    if !matches!(ty.as_str(), "session.text.delta" | "session.reasoning.delta") {
        return None;
    }
    let sid = data.get("sessionID").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty())?;
    for (idx, prev) in queue.iter().enumerate().rev() {
        match prev {
            Incoming::ToolProgress { .. } => {}
            Incoming::Event { ty: pty, data: pdata } => {
                if pty == "session.deleted" {
                    return None;
                }
                if pdata.get("sessionID").and_then(serde_json::Value::as_str) == Some(sid) {
                    if pty == "session.tool.progress" {
                        continue;
                    }
                    return can_coalesce_delta(prev, next).then_some(CoalesceMatch::MergeDelta(idx));
                }
            }
            _ => return None,
        }
    }
    None
}

/// Outcome of [`try_coalesce_stream_event`].
pub enum CoalesceOutcome {
    /// `next` merged into or replaced an earlier queued entry; carries the superseded payload so
    /// callers can drop it outside locks or off the UI thread.
    Coalesced(Incoming),
    /// No eligible earlier entry existed (or a barrier stopped the scan); carries `next` back so
    /// the caller can stamp and push it.
    Unchanged(Incoming),
}

/// Attempts to coalesce `next` into an earlier queued event in `queue` without crossing any
/// ordering barrier (same-session lifecycle/completion/step/revert/delete or non-event messages).
pub fn try_coalesce_stream_event(queue: &mut VecDeque<Incoming>, mut next: Incoming) -> CoalesceOutcome {
    match find_coalesce_target(queue, &next) {
        Some(CoalesceMatch::Replace(idx)) => {
            if let (
                Incoming::Event { data: prev_data, .. },
                Incoming::Event { data: next_data, .. },
            ) = (&queue[idx], &mut next)
                && let Some(hub_at) = prev_data.get(HUB_AT).cloned()
                && let Some(nm) = next_data.as_object_mut()
                && !nm.contains_key(HUB_AT)
            {
                nm.insert(HUB_AT.to_owned(), hub_at);
            }
            CoalesceOutcome::Coalesced(std::mem::replace(&mut queue[idx], next))
        }
        Some(CoalesceMatch::MergeDelta(idx)) => {
            if try_coalesce_delta(&mut queue[idx], &next) {
                CoalesceOutcome::Coalesced(next)
            } else {
                CoalesceOutcome::Unchanged(next)
            }
        }
        None => CoalesceOutcome::Unchanged(next),
    }
}

fn stamp_heard(m: &mut Incoming, heard: u64) {
    if let Incoming::Event { data, .. } = m
        && let Some(map) = data.as_object_mut()
    {
        map.insert(HUB_AT.into(), heard.into());
    }
}

/// Non-blocking fan-out of one message across `subs`, moving ownership into the last subscriber
/// that wants `m` (so filtered tail subscribers like `express` do not force the main subscriber to clone).
fn deliver_one(subs: &mut Vec<Sub>, m: Incoming) -> (Wakes, Vec<Sub>, Vec<Incoming>) {
    let mut retired = Vec::new();
    let Some(mut last_want) = subs.iter().rposition(|s| s.wants(&m)) else {
        retired.push(m);
        return (Wakes::None, Vec::new(), retired);
    };
    let mut wakes = Wakes::None;
    let mut dead = Vec::new();
    let mut i = 0;
    while i < last_want {
        match subs[i].send_one_cloned(&m, &mut retired) {
            SendOutcome::Sent => {
                wakes.push(subs[i].wake.clone());
                i += 1;
            }
            SendOutcome::Quiet => i += 1,
            SendOutcome::Closed => {
                dead.push(subs.remove(i));
                last_want -= 1;
            }
        }
    }
    match subs[last_want].send_one_owned(m, &mut retired) {
        SendOutcome::Sent => wakes.push(subs[last_want].wake.clone()),
        SendOutcome::Quiet => {}
        SendOutcome::Closed => dead.push(subs.remove(last_want)),
    }
    (wakes, dead, retired)
}

/// Non-blocking fan-out of a batch across `subs`, moving ownership into the last subscriber that
/// matches at least one message in `batch`.
#[cfg(not(target_arch = "wasm32"))]
fn deliver_batch(subs: &mut Vec<Sub>, batch: VecDeque<Incoming>, mut retired: Vec<Incoming>) -> (Wakes, Vec<Sub>, Vec<Incoming>) {
    let Some(mut last_want) = subs.iter().rposition(|s| batch.iter().any(|m| s.wants(m))) else {
        retired.extend(batch);
        return (Wakes::None, Vec::new(), retired);
    };
    let mut wakes = Wakes::None;
    let mut dead = Vec::new();
    let mut i = 0;
    while i < last_want {
        match subs[i].send_cloned(&batch, &mut retired) {
            SendOutcome::Sent => {
                wakes.push(subs[i].wake.clone());
                i += 1;
            }
            SendOutcome::Quiet => i += 1,
            SendOutcome::Closed => {
                dead.push(subs.remove(i));
                last_want -= 1;
            }
        }
    }
    match subs[last_want].send_owned(batch, &mut retired) {
        SendOutcome::Sent => wakes.push(subs[last_want].wake.clone()),
        SendOutcome::Quiet => {}
        SendOutcome::Closed => dead.push(subs.remove(last_want)),
    }
    (wakes, dead, retired)
}

/// Drains `inbox` into `subs` under the `fan` mutex; every subscriber uses an in-memory coalescing
/// queue, so sending never blocks the SSE reader. Returned wakers, removed subscribers, and
/// superseded payloads are run and dropped only after the caller releases the lock.
#[cfg(not(target_arch = "wasm32"))]
fn flush_inbox(subs: &mut Vec<Sub>, inbox: &Receiver<Incoming>) -> (Wakes, Vec<Sub>, Vec<Incoming>) {
    let Ok(mut first) = inbox.try_recv() else {
        return (Wakes::None, Vec::new(), Vec::new());
    };
    if subs.is_empty() {
        let mut retired = Vec::new();
        retired.push(first);
        retired.extend(inbox.try_iter());
        return (Wakes::None, Vec::new(), retired);
    }
    let epoch = *EPOCH.get_or_init(Instant::now);
    let heard = epoch.elapsed().as_micros() as u64;
    stamp_heard(&mut first, heard);
    match inbox.try_recv() {
        Err(_) => deliver_one(subs, first),
        Ok(second) => {
            let mut batch = VecDeque::with_capacity(4);
            let mut retired = Vec::new();
            batch.push_back(first);
            for m in std::iter::once(second).chain(inbox.try_iter()) {
                match try_coalesce_stream_event(&mut batch, m) {
                    CoalesceOutcome::Coalesced(dropped) => retired.push(dropped),
                    CoalesceOutcome::Unchanged(mut m) => {
                        stamp_heard(&mut m, heard);
                        batch.push_back(m);
                    }
                }
            }
            deliver_batch(subs, batch, retired)
        }
    }
}

/// Direct delivery hook invoked by `opencode-events` (and `opencode-verify`) after pushing onto
/// the hub's channel.
#[cfg(not(target_arch = "wasm32"))]
fn drain_fan(fan: &Mutex<Fan>) {
    let (wakes, dead, retired) = {
        let mut guard = fan.lock().unwrap_or_else(|e| e.into_inner());
        let Fan::Open { subs, inbox } = &mut *guard else { return };
        flush_inbox(subs, inbox)
    };
    drop(retired);
    drop(dead);
    wakes.wake_all();
}

/// [`drain_fan`] for one message, on the web, where Rune drains the stream's channel.
#[cfg(target_arch = "wasm32")]
fn fan_one(mut m: Incoming, fan: &Mutex<Fan>) -> std::ops::ControlFlow<()> {
    let epoch = *EPOCH.get_or_init(Instant::now);
    stamp_heard(&mut m, epoch.elapsed().as_micros() as u64);
    let (wakes, dead, retired) = {
        let mut guard = fan.lock().unwrap_or_else(|e| e.into_inner());
        let Fan::Open { subs } = &mut *guard else { return std::ops::ControlFlow::Break(()) };
        deliver_one(subs, m)
    };
    drop(retired);
    drop(dead);
    wakes.wake_all();
    std::ops::ControlFlow::Continue(())
}

/// [`super::connect_with_idle`] for one window of several: its own serial fetch and write queues
/// (zero dedicated idle threads), answering into the receiver; the event stream comes from its
/// server's [`EventHub`].
pub fn connect_workers(server: Server, wake: Waker) -> (Queue<Request>, Queue<Write>, Receiver<Incoming>) {
    let (inbox_tx, inbox) = channel();
    let (req_tx, write_tx) = spawn_workers(&server, &inbox_tx, &wake);
    (req_tx, write_tx, inbox)
}
