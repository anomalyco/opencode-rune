//! Shared LRU [`SyntaxSessionPool`] wrapper, explicit worker queue state machine, background
//! stepping loop, active/rest eviction sweeps, and disjoint memory accounting.

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, TryLockError};

use rune_kit::syntax::{SessionPhase, StepBudget, SyntaxSession, SyntaxSessionPool};

use super::{HighlightChunk, SessionKey, SessionLease, diff_byte_range, sanitize_bare_cr};
use crate::CHUNK_LINES;

/// Maximum live [`SyntaxSession`] instances retained simultaneously in the shared LRU pool.
pub const SYNTAX_POOL_MAX_SESSIONS: usize = 8;
/// Maximum aggregate heap bytes across active pooled [`SyntaxSession`]s (12 MiB).
pub const SYNTAX_POOL_MAX_BYTES: usize = 12 * 1024 * 1024;
/// Target aggregate byte ceiling enforced during periodic 30 s active sweeps (4 MiB).
pub const SYNTAX_POOL_ACTIVE_SWEEP_BYTES: usize = 4 * 1024 * 1024;
/// Largest source opened synchronously on the UI thread before delegating staging to the worker.
const UI_SYNC_OPEN_MAX_BYTES: usize = 512 * 1024;
/// Bounded UI-thread incremental step per uncached chunk (`256` lines / `64 KiB`, `< 0.1 ms`).
const UI_STEP_BUDGET: StepBudget = StepBudget::DEFAULT;
/// Worker prewarm budget used by `Prepared::new` and `DiffDocState::prewarm_visible_chunks`.
const PREWARM_STEP_BUDGET: StepBudget = StepBudget::new(8_192, 2 * 1024 * 1024);
/// Worker step slice per pool lock acquisition so UI `try_lock` calls never stall.
#[cfg(not(target_arch = "wasm32"))]
const WORKER_STEP_BUDGET: StepBudget = StepBudget::new(512, 256 * 1024);
/// Maximum coalesced background settle requests queued simultaneously.
const MAX_PENDING_JOBS: usize = 8;
/// Maximum registered window wakers notified when background highlighting settles lines.
#[cfg(not(target_arch = "wasm32"))]
const MAX_WAKERS: usize = 16;

static SETTLED_EPOCH: AtomicU64 = AtomicU64::new(0);
static POOL: OnceLock<Mutex<PoolState>> = OnceLock::new();
static QUEUE: OnceLock<Mutex<JobQueue>> = OnceLock::new();
#[cfg(not(target_arch = "wasm32"))]
static WAKERS: OnceLock<Mutex<Vec<rune::Waker>>> = OnceLock::new();

thread_local! {
    static REST_HOOK_REGISTERED: Cell<bool> = const { Cell::new(false) };
}

pub(crate) fn settled_epoch() -> u64 { SETTLED_EPOCH.load(Ordering::Acquire) }

struct SessionMeta {
    lang: &'static str,
    content_id: u64,
    base_line: u32,
    last_touch: u64,
}

struct PoolState {
    pool: SyntaxSessionPool<SessionKey>,
    /// Exact LRU (`0`) -> MRU (`len - 1`) mirror of `pool`'s internal order for O(1) metadata sync.
    order: Vec<SessionKey>,
    meta: HashMap<SessionKey, SessionMeta>,
    touch_seq: u64,
    last_sweep_touch: u64,
}

impl PoolState {
    fn new() -> Self {
        Self {
            pool: SyntaxSessionPool::new(SYNTAX_POOL_MAX_SESSIONS, SYNTAX_POOL_MAX_BYTES),
            order: Vec::new(),
            meta: HashMap::new(),
            touch_seq: 0,
            last_sweep_touch: 0,
        }
    }

    fn bump_touch(&mut self) -> u64 {
        self.touch_seq = self.touch_seq.saturating_add(1);
        self.touch_seq
    }

    fn promote_order(&mut self, key: SessionKey) {
        if let Some(pos) = self.order.iter().position(|k| *k == key) {
            let back = self.order.len() - 1;
            if pos != back {
                self.order[pos..].rotate_left(1);
            }
        } else {
            self.order.push(key);
        }
    }

    fn sync_evicted_lru(&mut self) {
        let drop_n = self.order.len().saturating_sub(self.pool.len());
        if drop_n > 0 {
            for evicted in self.order.drain(..drop_n) {
                self.meta.remove(&evicted);
            }
            crate::shrink_map_slack(&mut self.meta, 8);
        }
    }

    fn open(&mut self, key: SessionKey, lang: &'static str, content_id: u64, base_line: u32, src: &str) {
        let clean = sanitize_bare_cr(src);
        self.open_clean(key, lang, content_id, base_line, &clean);
    }

    fn open_clean(&mut self, key: SessionKey, lang: &'static str, content_id: u64, base_line: u32, clean: &str) {
        let touch = self.bump_touch();
        self.promote_order(key);
        self.meta.insert(key, SessionMeta { lang, content_id, base_line, last_touch: touch });
        let _session = self.pool.open(key, Some(lang), clean);
        self.sync_evicted_lru();
    }

    fn matches(&self, key: SessionKey, lang: &'static str, content_id: u64, base_line: u32) -> bool {
        self.meta
            .get(&key)
            .is_some_and(|m| m.lang == lang && m.content_id == content_id && m.base_line == base_line)
    }

    fn with_session<R>(&mut self, key: SessionKey, f: impl FnOnce(&mut SyntaxSession) -> R) -> Option<R> {
        let touch = self.bump_touch();
        let out = self.pool.with_session(&key, f)?;
        self.promote_order(key);
        if let Some(m) = self.meta.get_mut(&key) {
            m.last_touch = touch;
        }
        self.sync_evicted_lru();
        Some(out)
    }

    fn with_session_no_touch<R>(&mut self, key: SessionKey, f: impl FnOnce(&mut SyntaxSession) -> R) -> Option<R> {
        let out = self.pool.with_session(&key, f)?;
        self.promote_order(key);
        self.sync_evicted_lru();
        Some(out)
    }

    fn remove(&mut self, key: SessionKey) {
        if self.pool.remove(&key).is_some() {
            self.order.retain(|k| *k != key);
            self.meta.remove(&key);
            crate::shrink_map_slack(&mut self.meta, 8);
        }
    }

    fn remove_diff_doc(&mut self, doc: u64) {
        let keys: Vec<SessionKey> = self
            .order
            .iter()
            .copied()
            .filter(|k| matches!(k, SessionKey::Diff { doc: d, .. } if *d == doc))
            .collect();
        for key in keys {
            self.remove(key);
        }
    }

    fn sweep(&mut self, full_rest: bool) {
        if full_rest {
            self.pool.clear();
            self.order.clear();
            self.order.shrink_to_fit();
            crate::clear_shrink_map(&mut self.meta, 0);
            self.last_sweep_touch = self.touch_seq;
            return;
        }
        // Evict over the hard 12 MiB cap before rotating LRU->MRU for compaction so visiting
        // older sessions never causes a fresher session to be dropped.
        drop(self.pool.evict_over_budget());
        self.sync_evicted_lru();
        let keys: Vec<SessionKey> = self.order.clone();
        for key in keys {
            drop(self.with_session_no_touch(key, |s| {
                s.shrink_scratch();
                drop(s.compact_if_bloated());
            }));
        }
        drop(self.pool.evict_over_budget());
        self.sync_evicted_lru();
        while self.pool.total_bytes() > SYNTAX_POOL_ACTIVE_SWEEP_BYTES {
            let can_drop = match self.order.first() {
                None => false,
                Some(_) if self.pool.len() > 1 => true,
                Some(lone) => self.meta.get(lone).is_none_or(|m| m.last_touch <= self.last_sweep_touch),
            };
            if !can_drop {
                break;
            }
            let Some(evicted) = self.pool.evict_oldest() else { break };
            self.order.retain(|k| *k != evicted);
            self.meta.remove(&evicted);
        }
        crate::shrink_map_slack(&mut self.meta, 8);
        crate::shrink_vec_slack(&mut self.order, 8);
        self.last_sweep_touch = self.touch_seq;
    }

    fn overhead_bytes(&self) -> usize {
        self.order.capacity().saturating_mul(std::mem::size_of::<SessionKey>())
            .saturating_add(self.meta.capacity().saturating_mul(std::mem::size_of::<(SessionKey, SessionMeta)>()))
            .saturating_add(self.pool.len().saturating_mul(std::mem::size_of::<(SessionKey, SyntaxSession)>()))
    }
}

fn pool() -> &'static Mutex<PoolState> { POOL.get_or_init(|| Mutex::new(PoolState::new())) }
fn lock_unpoison<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(PoisonError::into_inner) }

fn try_lock_unpoison<T>(m: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    match m.try_lock() {
        Ok(g) => Some(g),
        Err(TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

fn ensure_thread_rest_hook() {
    REST_HOOK_REGISTERED.with(|flag| {
        if !flag.replace(true) {
            rune::register_thread_rest_hook(clear_pool_on_rest);
        }
    });
}

fn clear_pool_on_rest() { sweep_syntax_pool(true); }

/// Explicit lifecycle state of the background syntax-stepping queue.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum WorkerPhase { #[default] Idle, Running }

struct StepRequest {
    key: SessionKey,
    lang: &'static str,
    content_id: u64,
    base_line: u32,
    /// Dropped as soon as `PoolState::open` stages the source into the session's linear memory.
    source: Option<Arc<String>>,
    /// Exclusive 0-based line index inside the session needed for the requested viewport chunk.
    target_end: usize,
    /// Monotonic enqueue sequence: preserved on `Requeue` so one document finishes settling
    /// instead of alternating with an older peer, while a newer scroll still preempts it.
    seq: u64,
}

enum CancelFilter { File(u64), DiffDoc(u64), Exact(SessionKey, u64), All }
enum QueueEvent { Enqueue(StepRequest), Requeue(StepRequest), Cancel(CancelFilter), PopNext }
enum QueueEffect { None, KickWorker, Job(Option<StepRequest>) }

#[derive(Default)]
struct JobQueue {
    phase: WorkerPhase,
    next_seq: u64,
    /// Ordered ascending by `seq` (highest `seq` sits at the back and pops next).
    jobs: Vec<StepRequest>,
}

fn step_queue(state: &mut JobQueue, event: QueueEvent) -> QueueEffect {
    match event {
        QueueEvent::Enqueue(mut req) => {
            state.next_seq = state.next_seq.saturating_add(1);
            req.seq = state.next_seq;
            upsert_job(&mut state.jobs, req);
            if state.phase == WorkerPhase::Idle {
                state.phase = WorkerPhase::Running;
                QueueEffect::KickWorker
            } else {
                QueueEffect::None
            }
        }
        QueueEvent::Requeue(req) => {
            upsert_job(&mut state.jobs, req);
            QueueEffect::None
        }
        QueueEvent::Cancel(filter) => {
            match filter {
                CancelFilter::File(id) => state.jobs.retain(|j| j.key != SessionKey::File(id)),
                CancelFilter::DiffDoc(doc) => {
                    state.jobs.retain(|j| !matches!(j.key, SessionKey::Diff { doc: d, .. } if d == doc));
                }
                CancelFilter::Exact(key, content_id) => {
                    state.jobs.retain(|j| !(j.key == key && j.content_id == content_id));
                }
                CancelFilter::All => { state.jobs.clear(); state.jobs.shrink_to_fit(); }
            }
            if state.jobs.is_empty() && state.jobs.capacity() > MAX_PENDING_JOBS {
                state.jobs.shrink_to_fit();
            }
            QueueEffect::None
        }
        QueueEvent::PopNext => match state.jobs.pop() {
            Some(job) => QueueEffect::Job(Some(job)),
            None => { state.phase = WorkerPhase::Idle; QueueEffect::Job(None) }
        },
    }
}

fn upsert_job(jobs: &mut Vec<StepRequest>, req: StepRequest) {
    if let Some(pos) = jobs.iter().position(|j| j.key == req.key) {
        let same = jobs[pos].content_id == req.content_id
            && jobs[pos].lang == req.lang
            && jobs[pos].base_line == req.base_line;
        if same {
            jobs[pos].target_end = jobs[pos].target_end.max(req.target_end);
            jobs[pos].seq = jobs[pos].seq.max(req.seq);
            if jobs[pos].source.is_none() {
                jobs[pos].source = req.source;
            }
        } else if req.content_id >= jobs[pos].content_id {
            jobs[pos] = req;
        } else {
            return;
        }
        jobs.sort_by_key(|j| j.seq);
        return;
    }
    while jobs.len() >= MAX_PENDING_JOBS {
        jobs.remove(0);
    }
    jobs.push(req);
    jobs.sort_by_key(|j| j.seq);
}

fn queue() -> &'static Mutex<JobQueue> { QUEUE.get_or_init(|| Mutex::new(JobQueue::default())) }

fn enqueue_step(req: StepRequest) {
    match step_queue(&mut lock_unpoison(queue()), QueueEvent::Enqueue(req)) {
        QueueEffect::KickWorker => {
            #[cfg(not(target_arch = "wasm32"))]
            kick_worker();
        }
        QueueEffect::None | QueueEffect::Job(_) => {}
    }
}

fn pop_next_job() -> Option<StepRequest> {
    match step_queue(&mut lock_unpoison(queue()), QueueEvent::PopNext) {
        QueueEffect::Job(job) => job,
        QueueEffect::None | QueueEffect::KickWorker => None,
    }
}

fn cancel_jobs(filter: CancelFilter) {
    drop(step_queue(&mut lock_unpoison(queue()), QueueEvent::Cancel(filter)));
}

#[cfg(not(target_arch = "wasm32"))]
fn wakers() -> &'static Mutex<Vec<rune::Waker>> { WAKERS.get_or_init(|| Mutex::new(Vec::new())) }

#[cfg(not(target_arch = "wasm32"))]
fn wake_all() {
    let snapshot = lock_unpoison(wakers()).clone();
    for wake in snapshot {
        wake();
    }
}

/// Registers a UI window waker invoked when the background syntax worker settles viewport lines.
/// Identical `Arc` wakers are deduplicated and capped at `MAX_WAKERS`.
pub fn register_syntax_waker(#[cfg_attr(target_arch = "wasm32", allow(unused_variables))] waker: rune::Waker) {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut list = lock_unpoison(wakers());
        if list.iter().any(|existing| Arc::ptr_eq(existing, &waker)) {
            return;
        }
        if list.len() >= MAX_WAKERS {
            list.remove(0);
        }
        list.push(waker);
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn kick_worker() {
    static WORKER_TX: OnceLock<Option<std::sync::mpsc::SyncSender<()>>> = OnceLock::new();
    let tx = WORKER_TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<()>(1);
        rune::task::serve("syntax-step", rx, |()| {
            while let Some(job) = pop_next_job() {
                if step_one_job(job, WORKER_STEP_BUDGET) {
                    SETTLED_EPOCH.fetch_add(1, Ordering::Release);
                    wake_all();
                }
            }
            std::ops::ControlFlow::Continue(())
        })
        .ok()?;
        Some(tx)
    });
    if let Some(tx) = tx {
        drop(tx.try_send(()));
    }
}

fn step_one_job(mut job: StepRequest, budget: StepBudget) -> bool {
    let outcome = {
        let mut state = lock_unpoison(pool());
        let valid = state.matches(job.key, job.lang, job.content_id, job.base_line)
            && state.with_session_no_touch(job.key, |s| !s.is_evicted()).unwrap_or(false);
        if !valid {
            // Session was LRU-evicted after its queued source was released; signal UI so
            // visible pending chunks can re-supply their `Arc<String>` without stranding.
            let Some(src) = job.source.take() else { return true };
            state.open(job.key, job.lang, job.content_id, job.base_line, &src);
        } else {
            job.source = None;
        }
        state.with_session(job.key, |s| {
            let target = job.target_end.min(s.line_count());
            s.step(0..target, budget)
        })
    };
    let Some(res) = outcome else { return false };
    let chunk_lo = job.target_end.saturating_sub(CHUNK_LINES as usize);
    let touched_viewport = res.viewport_ready
        || !res.pending
        || res.settled_lines.as_ref().is_some_and(|r| r.end > chunk_lo);
    let made_progress = res.lines_processed > 0 || res.bytes_processed > 0;
    if !res.viewport_ready && res.pending && made_progress {
        drop(step_queue(&mut lock_unpoison(queue()), QueueEvent::Requeue(job)));
    }
    touched_viewport
}

/// Runs one incremental `SyntaxSession::step()` slice on `wasm32` (where no worker thread exists).
/// Returns `true` when additional slices remain queued or lines settled for another surface to pick up.
#[cfg(target_arch = "wasm32")]
pub fn step_wasm_slice() -> bool {
    let Some(job) = pop_next_job() else { return false };
    let settled = step_one_job(job, UI_STEP_BUDGET);
    if settled {
        SETTLED_EPOCH.fetch_add(1, Ordering::Release);
    }
    settled || !lock_unpoison(queue()).jobs.is_empty()
}

pub(crate) struct ChunkQuery<'a> {
    pub(crate) key: SessionKey,
    pub(crate) lang: &'static str,
    pub(crate) content_id: u64,
    pub(crate) base_line: u32,
    pub(crate) first: u32,
    pub(crate) last: u32,
    pub(crate) source_bytes_hint: usize,
    pub(crate) fallback: Option<&'a Arc<HighlightChunk>>,
}

/// Non-blocking UI-thread chunk acquisition backed by the shared [`SyntaxSessionPool`].
pub(crate) fn ui_chunk(query: ChunkQuery<'_>, build_source: impl FnOnce() -> Arc<String>) -> Arc<HighlightChunk> {
    ensure_thread_rest_hook();
    if query.last < query.first {
        return HighlightChunk::empty(0, false);
    }
    let count = (query.last - query.first) as usize + 1;
    let target_end = query.last.saturating_sub(query.base_line).saturating_add(1) as usize;
    let fallback_chunk = |fb: Option<&Arc<HighlightChunk>>| {
        fb.cloned().unwrap_or_else(|| HighlightChunk::empty(count, true))
    };

    let Some(mut state) = try_lock_unpoison(pool()) else {
        enqueue_step(StepRequest {
            key: query.key, lang: query.lang, content_id: query.content_id,
            base_line: query.base_line, source: Some(build_source()), target_end, seq: 0,
        });
        return fallback_chunk(query.fallback);
    };

    let is_live = state.matches(query.key, query.lang, query.content_id, query.base_line)
        && state
            .with_session_no_touch(query.key, |s| !matches!(s.phase(), SessionPhase::Evicted))
            .unwrap_or(false);
    let mut deferred_source = None;
    if !is_live {
        let src = build_source();
        if query.source_bytes_hint > UI_SYNC_OPEN_MAX_BYTES || src.len() > UI_SYNC_OPEN_MAX_BYTES {
            drop(state);
            enqueue_step(StepRequest {
                key: query.key, lang: query.lang, content_id: query.content_id,
                base_line: query.base_line, source: Some(src), target_end, seq: 0,
            });
            return fallback_chunk(query.fallback);
        }
        state.open(query.key, query.lang, query.content_id, query.base_line, &src);
        deferred_source = Some(src);
    }

    let built = state.with_session(query.key, |s| {
        let end = target_end.min(s.line_count());
        let vp = query.first.saturating_sub(query.base_line) as usize..end;
        if !s.is_viewport_ready(vp.clone()) && !s.is_faulted() {
            drop(s.step(vp, UI_STEP_BUDGET));
        }
        HighlightChunk::from_session_offset(s, query.base_line, query.first, query.last)
    });
    drop(state);

    let chunk = built.unwrap_or_else(|| HighlightChunk::empty(count, false));
    if chunk.is_pending() {
        enqueue_step(StepRequest {
            key: query.key, lang: query.lang, content_id: query.content_id,
            base_line: query.base_line, source: deferred_source, target_end, seq: 0,
        });
    }
    chunk
}

pub(crate) enum RefreshOutcome { Chunk(Arc<HighlightChunk>), Busy, Evicted }

pub(crate) fn try_refresh_chunk(
    key: SessionKey, lang: &'static str, content_id: u64, base_line: u32, first: u32, last: u32,
) -> RefreshOutcome {
    let Some(mut state) = try_lock_unpoison(pool()) else { return RefreshOutcome::Busy };
    if !state.matches(key, lang, content_id, base_line) { return RefreshOutcome::Evicted; }
    match state.with_session_no_touch(key, |s| {
        (!s.is_evicted()).then(|| HighlightChunk::from_session_offset(s, base_line, first, last))
    }) {
        Some(Some(chunk)) => RefreshOutcome::Chunk(chunk),
        _ => RefreshOutcome::Evicted,
    }
}

pub(crate) fn request_settle(
    key: SessionKey, lang: &'static str, content_id: u64, base_line: u32, source: Option<Arc<String>>, last_line: u32,
) {
    let target_end = last_line.saturating_sub(base_line).saturating_add(1) as usize;
    enqueue_step(StepRequest { key, lang, content_id, base_line, source, target_end, seq: 0 });
}

pub(crate) struct FilePrewarm<'a> {
    pub(crate) doc_id: u64,
    pub(crate) prior_content_id: Option<u64>,
    pub(crate) new_content_id: u64,
    pub(crate) lang: &'static str,
    pub(crate) old_src: &'a str,
    pub(crate) new_src: &'a str,
    pub(crate) chunk_indices: &'a [u32],
    pub(crate) total_lines: u32,
}

/// Prewarms file chunks on a background read worker (`Prepared::new`), reusing the pooled session
/// via `SyntaxSession::apply_byte_edit` when `prior_content_id` matches so untouched `Pending`
/// lines preserve pre-edit spans and unchanged lexer states converge early.
pub(crate) fn prewarm_file_chunks(req: FilePrewarm<'_>) -> (Vec<(u32, Arc<HighlightChunk>)>, Option<SessionLease>) {
    if req.chunk_indices.is_empty() || req.total_lines == 0 {
        return (Vec::new(), None);
    }
    let key = SessionKey::File(req.doc_id);
    let max_c = req.chunk_indices.iter().copied().max().unwrap_or(0);
    let min_c = req.chunk_indices.iter().copied().min().unwrap_or(0);
    let vp_start = (min_c * CHUNK_LINES) as usize;
    let vp_end = ((max_c + 1) * CHUNK_LINES).min(req.total_lines) as usize;
    let clean_new = sanitize_bare_cr(req.new_src);
    let mut state = lock_unpoison(pool());

    // Never clobber a newer concurrent read that already installed a higher `content_id`.
    let existing_newer = req
        .prior_content_id
        .is_some_and(|prev_id| state.meta.get(&key).is_some_and(|m| m.content_id > prev_id));
    if existing_newer {
        drop(state);
        let mut local = SyntaxSession::new(Some(req.lang), &clean_new);
        let end = vp_end.min(local.line_count());
        drop(local.step(vp_start.min(end)..end, PREWARM_STEP_BUDGET));
        return (extract_chunks(&mut local, 1, req.chunk_indices, req.total_lines), None);
    }

    let can_edit = req.prior_content_id.is_some_and(|prev_id| {
        state.matches(key, req.lang, prev_id, 1)
            && state.with_session_no_touch(key, |s| !s.is_evicted() && !s.is_faulted()).unwrap_or(false)
    });
    if can_edit {
        let clean_old = sanitize_bare_cr(req.old_src);
        let edit_ok = match diff_byte_range(&clean_old, &clean_new) {
            None => true,
            Some((range, repl)) => state.with_session(key, |s| s.apply_byte_edit(range, repl).is_ok()).unwrap_or(false),
        };
        if edit_ok {
            if let Some(m) = state.meta.get_mut(&key) { m.content_id = req.new_content_id; }
        } else {
            state.open_clean(key, req.lang, req.new_content_id, 1, &clean_new);
        }
    } else {
        state.open_clean(key, req.lang, req.new_content_id, 1, &clean_new);
    }

    let chunks = state
        .with_session(key, |s| {
            let end = vp_end.min(s.line_count());
            if !s.is_viewport_ready(vp_start.min(end)..end) && !s.is_faulted() {
                drop(s.step(vp_start.min(end)..end, PREWARM_STEP_BUDGET));
            }
            extract_chunks(s, 1, req.chunk_indices, req.total_lines)
        })
        .unwrap_or_default();
    let held = state.matches(key, req.lang, req.new_content_id, 1);
    drop(state);
    (chunks, held.then(|| SessionLease::new(key, req.new_content_id)))
}

fn extract_chunks(
    session: &mut SyntaxSession, base_line: u32, chunk_indices: &[u32], total_lines: u32,
) -> Vec<(u32, Arc<HighlightChunk>)> {
    chunk_indices
        .iter()
        .map(|&c| {
            let first = c * CHUNK_LINES + 1;
            let last = ((c + 1) * CHUNK_LINES).min(total_lines);
            (c, HighlightChunk::from_session_offset(session, base_line, first, last))
        })
        .collect()
}

pub(crate) fn prewarm_diff_chunk(
    key: SessionKey, lang: &'static str, content_id: u64, base_line: u32, first: u32, last: u32,
    build_source: impl FnOnce() -> Arc<String>,
) -> Arc<HighlightChunk> {
    if last < first {
        return HighlightChunk::empty(0, false);
    }
    let count = (last - first) as usize + 1;
    let target_end = last.saturating_sub(base_line).saturating_add(1) as usize;
    let mut state = lock_unpoison(pool());
    let is_live = state.matches(key, lang, content_id, base_line)
        && state.with_session_no_touch(key, |s| !s.is_evicted()).unwrap_or(false);
    if !is_live {
        let src = build_source();
        state.open(key, lang, content_id, base_line, &src);
    }
    let chunk = state
        .with_session(key, |s| {
            let end = target_end.min(s.line_count());
            let vp = first.saturating_sub(base_line) as usize..end;
            if !s.is_viewport_ready(vp.clone()) && !s.is_faulted() {
                drop(s.step(vp, PREWARM_STEP_BUDGET));
            }
            HighlightChunk::from_session_offset(s, base_line, first, last)
        })
        .unwrap_or_else(|| HighlightChunk::empty(count, false));
    drop(state);
    chunk
}

pub(crate) fn remove_file_doc(doc_id: u64) {
    cancel_jobs(CancelFilter::File(doc_id));
    if let Some(p) = POOL.get() { lock_unpoison(p).remove(SessionKey::File(doc_id)); }
}

pub(crate) fn remove_diff_doc(diff_doc_id: u64) {
    cancel_jobs(CancelFilter::DiffDoc(diff_doc_id));
    if let Some(p) = POOL.get() { lock_unpoison(p).remove_diff_doc(diff_doc_id); }
}

pub(crate) fn remove_if_content(key: SessionKey, content_id: u64) {
    cancel_jobs(CancelFilter::Exact(key, content_id));
    if let Some(p) = POOL.get() {
        let mut state = lock_unpoison(p);
        if state.meta.get(&key).is_some_and(|m| m.content_id == content_id) {
            state.remove(key);
        }
    }
}

/// Active and rest memory sweep for the shared [`SyntaxSessionPool`].
pub fn sweep_syntax_pool(full_rest: bool) {
    if full_rest { cancel_jobs(CancelFilter::All); }
    if let Some(p) = POOL.get() && let Some(mut state) = try_lock_unpoison(p) {
        state.sweep(full_rest);
    }
}

/// Aggregate heap bytes of pooled [`SyntaxSession`] lexer arenas and scratch buffers.
/// Already reported under the `rune.kit.syntax` `procwatch::Gauge` via each session's lease.
pub fn syntax_pool_session_bytes() -> usize {
    POOL.get().and_then(try_lock_unpoison).map_or(0, |s| s.pool.total_bytes())
}

/// Strictly disjoint wrapper heap bytes owned by the syntax pool metadata, LRU ring, inline pool
/// slots, and exclusively owned queued diff-side source buffers (non-blocking via `try_lock`).
pub fn syntax_pool_overhead_bytes() -> usize {
    let pool_meta = POOL.get().and_then(try_lock_unpoison).map_or(0, |s| s.overhead_bytes());
    let queue_meta = QUEUE.get().and_then(try_lock_unpoison).map_or(0, |q| {
        let slots = q.jobs.capacity().saturating_mul(std::mem::size_of::<StepRequest>());
        let diff_sources = q.jobs.iter().fold(0usize, |acc, job| {
            if matches!(job.key, SessionKey::Diff { .. }) && let Some(src) = &job.source {
                acc.saturating_add(src.capacity())
            } else {
                acc
            }
        });
        slots.saturating_add(diff_sources)
    });
    pool_meta.saturating_add(queue_meta)
}