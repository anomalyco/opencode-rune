//! Explicit state machines for incremental cold-chunk packing (`TabIdle`, `DriverPhase`,
//! `WakeSlot`, `PackJobState`, `Driver`) and narrow structural fingerprints.

#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::Duration;

use opencode_kit::model::{ColdChunk, Transcript};
use opencode_kit::servers::ServerKey;
use rune::Tracked;
use rune::time::Instant;
use rustc_hash::FxHashMap;

use super::{BG_IDLE, BG_KEEP_TAIL, BG_MIN_PACK_EXTRA, CHUNK_PACE, ColdPackTiming, UNPACK_GRACE};
use crate::App;

/// Per-session idle and post-unpack grace state tracked by [`Driver`].
#[derive(Clone, Copy, Debug)]
pub(super) enum TabIdle {
    Active { idle_since: Instant, grace_until: Option<Instant> },
    Cooling { since: Instant, grace_until: Option<Instant> },
}

impl TabIdle {
    fn grace_until(self) -> Option<Instant> {
        match self {
            Self::Active { grace_until, .. } | Self::Cooling { grace_until, .. } => grace_until,
        }
    }

    fn note_unpacked(prev: Option<Self>, at: Instant, is_active: bool) -> Self {
        let until = at + UNPACK_GRACE;
        let merged = prev.and_then(Self::grace_until).map_or(until, |g| g.max(until));
        match prev {
            Some(Self::Active { idle_since, .. }) if is_active => {
                Self::Active { idle_since: idle_since.max(at), grace_until: Some(merged) }
            }
            Some(Self::Cooling { since, .. }) if !is_active => {
                Self::Cooling { since, grace_until: Some(merged) }
            }
            _ if is_active => Self::Active { idle_since: at, grace_until: Some(merged) },
            _ => Self::Cooling { since: at, grace_until: Some(merged) },
        }
    }
}

/// Explicit timer state machine for the cold-chunk packing driver.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum DriverPhase {
    #[default]
    Idle,
    Armed { due: Instant },
}

/// Deferred wake-cancel state for transitions outside `poll` (e.g. `pages::State::rest`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum WakeSlot {
    #[default]
    Synced,
    CancelPending,
}

pub(super) enum PhaseEvent {
    StateChanged,
    Tick,
    Completed { next_due: Option<Instant> },
}

pub(super) enum PhaseEffect {
    None,
    Run,
    WakeAfter(Duration),
    CancelWake,
}

/// Pure transition: never reads a clock internally (`now` is supplied by the caller).
pub(super) fn step_phase(phase: &mut DriverPhase, event: PhaseEvent, now: Instant) -> PhaseEffect {
    match (*phase, event) {
        (DriverPhase::Idle, PhaseEvent::Completed { next_due: None }) => PhaseEffect::None,
        (DriverPhase::Armed { .. }, PhaseEvent::Completed { next_due: None }) => {
            *phase = DriverPhase::Idle;
            PhaseEffect::CancelWake
        }
        (_, PhaseEvent::Completed { next_due: Some(due) }) => {
            *phase = DriverPhase::Armed { due };
            PhaseEffect::WakeAfter(due.saturating_duration_since(now))
        }
        (_, PhaseEvent::StateChanged) => PhaseEffect::Run,
        (DriverPhase::Armed { due }, PhaseEvent::Tick) if now >= due => PhaseEffect::Run,
        _ => PhaseEffect::None,
    }
}

/// Explicit state machine for the single in-flight off-UI zstd compression job per server.
#[derive(Default)]
pub(super) enum PackJobState {
    #[default]
    Idle,
    Compressing {
        server: ServerKey,
        session: String,
        count: usize,
        first_id: String,
        last_id: String,
        stamp: u64,
        cushion: usize,
        is_active: bool,
        rx: Receiver<ColdChunk>,
        peeked: RefCell<Option<ColdChunk>>,
    },
}

pub(super) struct CompletedPackJob {
    pub(super) server: ServerKey,
    pub(super) session: String,
    pub(super) count: usize,
    pub(super) first_id: String,
    pub(super) last_id: String,
    pub(super) stamp: u64,
    pub(super) cushion: usize,
    pub(super) is_active: bool,
    pub(super) chunk: Option<ColdChunk>,
}

impl PackJobState {
    #[inline]
    pub(super) fn is_compressing(&self) -> bool {
        matches!(self, Self::Compressing { .. })
    }

    /// O(1) non-destructive readiness check (peeks at most 1 finished chunk into `peeked`; also
    /// returns `true` if the worker channel disconnected so `poll_cold_pack` resets to `Idle`).
    pub(super) fn has_ready(&self) -> bool {
        match self {
            Self::Idle => false,
            Self::Compressing { rx, peeked, .. } => {
                if peeked.borrow().is_some() {
                    return true;
                }
                match rx.try_recv() {
                    Ok(chunk) => {
                        *peeked.borrow_mut() = Some(chunk);
                        true
                    }
                    Err(TryRecvError::Empty) => false,
                    Err(TryRecvError::Disconnected) => true,
                }
            }
        }
    }

    pub(super) fn take_ready(&mut self) -> Option<CompletedPackJob> {
        if !self.has_ready() {
            return None;
        }
        match std::mem::take(self) {
            Self::Idle => None,
            Self::Compressing { server, session, count, first_id, last_id, stamp, cushion, is_active, rx, peeked } => {
                let chunk = peeked.into_inner().or_else(|| rx.try_recv().ok());
                Some(CompletedPackJob { server, session, count, first_id, last_id, stamp, cushion, is_active, chunk })
            }
        }
    }

    pub(super) fn cancel_if(&mut self, should_cancel: impl FnOnce(&str) -> bool) {
        if let Self::Compressing { session, .. } = self && should_cancel(session) {
            *self = Self::Idle;
        }
    }
}

/// Narrow structural fingerprint for parked servers (omits active-window `route`, `ends`, and
/// modal versions so scrolling or typing on the active server never wakes parked servers).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ParkedFingerprint {
    pub(crate) active_server_ver: u64,
    pub(crate) running_ver: u64,
    pub(crate) sessions_ver: (u64, u64),
    pub(crate) transcripts_len: usize,
    pub(crate) unpack_seq: u64,
    pub(crate) turn_or_tool_settled_seq: u64,
}

/// Untracked snapshot avoiding both allocations and `Tracked<pages>` mutations on steady-state
/// frames. Re-evaluates automatically when route, scroll follow, running set, pending starts,
/// session metadata (e.g. `revert`), modal overlays, unpack sequence, or resident transcript count
/// changes — zero perpetual idle polling.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Fingerprint {
    pub(super) route_ver: u64,
    pub(super) ends_ver: u64,
    pub(super) running_ver: u64,
    pub(super) starts_ver: u64,
    pub(super) sessions_ver: (u64, u64),
    pub(super) find_ver: u64,
    pub(super) fork_ver: u64,
    pub(super) jump_ver: u64,
    pub(super) rewind_ver: u64,
    pub(super) transcripts_len: usize,
    pub(super) unpack_seq: u64,
    pub(super) turn_or_tool_settled_seq: u64,
    pub(super) active_server_ver: u64,
}

impl Fingerprint {
    pub(super) fn capture(s: &App) -> Self {
        let slots = &s.kernel.slots;
        // Omit `transcripts` and `line_hold` versions so streaming deltas never trigger scans;
        // `turn_or_tool_settled_seq` advances only on turn appends and tool/step settlements.
        Self {
            route_ver: Tracked::version(&s.route),
            ends_ver: Tracked::version(&s.timeline_fx.ends),
            running_ver: Tracked::version(&s.running),
            starts_ver: Tracked::version(&s.queue.starts),
            sessions_ver: crate::session_cost::sessions_structural_version(s),
            find_ver: slots.try_tracked(&crate::find::FIND).map_or(0, Tracked::version),
            fork_ver: slots.try_tracked(&crate::fork::FORK).map_or(0, Tracked::version),
            jump_ver: slots.try_tracked(&crate::message_nav::JUMP).map_or(0, Tracked::version),
            rewind_ver: slots.try_tracked(&crate::rewind::REWIND).map_or(0, Tracked::version),
            transcripts_len: Tracked::untracked(&s.transcripts).len(),
            unpack_seq: s.transcript_edits.unpack_seq(),
            turn_or_tool_settled_seq: s.transcript_edits.turn_or_tool_settled_seq(),
            active_server_ver: s.checkout.version(),
        }
    }

    #[inline]
    pub(super) fn parked(self) -> ParkedFingerprint {
        ParkedFingerprint {
            active_server_ver: self.active_server_ver,
            running_ver: self.running_ver,
            sessions_ver: self.sessions_ver,
            transcripts_len: self.transcripts_len,
            unpack_seq: self.unpack_seq,
            turn_or_tool_settled_seq: self.turn_or_tool_settled_seq,
        }
    }
}

/// State hosted inside `session::pages::State` driving incremental 1-chunk-per-poll packing.
#[derive(Default)]
pub(in crate::session::pages) struct Driver {
    pub(super) phase: DriverPhase,
    pub(super) wake_slot: WakeSlot,
    pub(super) job: PackJobState,
    pub(super) idle: FxHashMap<String, TabIdle>,
    pub(super) last_fp: Option<Fingerprint>,
    pub(super) parked_fp: Option<ParkedFingerprint>,
}

impl Driver {
    /// Called from `pages::State::rest` (no `tx` available): prunes evicted sessions and defers
    /// cancelling this server's `cold_pack_wake_key` to the next poll if currently armed.
    pub(in crate::session::pages) fn retain(&mut self, keep: &dyn Fn(&str) -> bool) {
        self.idle.retain(|id, _| keep(id));
        self.job.cancel_if(|id| !keep(id));
        if matches!(self.phase, DriverPhase::Armed { .. }) {
            self.phase = DriverPhase::Idle;
            self.wake_slot = WakeSlot::CancelPending;
        }
        self.last_fp = None;
        self.parked_fp = None;
    }

    pub(in crate::session::pages) fn forget(&mut self, id: &str) {
        self.idle.remove(id);
        self.job.cancel_if(|s| s == id);
    }

    /// Non-swapping O(1) readiness probe for a parked server half (zero `Instant::now()` syscall
    /// when `Idle` and fingerprint matches).
    pub(in crate::session::pages) fn has_pending_parked_work(&self, fp: Option<ParkedFingerprint>) -> bool {
        if self.wake_slot == WakeSlot::CancelPending {
            return true;
        }
        if self.job.is_compressing() {
            return self.job.has_ready();
        }
        if let Some(fp) = fp {
            if fp.transcripts_len == 0 {
                return !self.idle.is_empty() || matches!(self.phase, DriverPhase::Armed { .. });
            }
            if self.parked_fp != Some(fp) {
                return true;
            }
        }
        match self.phase {
            DriverPhase::Armed { due } => Instant::now() >= due,
            DriverPhase::Idle => false,
        }
    }

    pub(super) fn note_unpacked(&mut self, id: String, at: Instant, is_active: bool) {
        match self.idle.entry(id) {
            Entry::Occupied(mut e) => {
                *e.get_mut() = TabIdle::note_unpacked(Some(*e.get()), at, is_active);
            }
            Entry::Vacant(v) => {
                v.insert(TabIdle::note_unpacked(None, at, is_active));
            }
        }
    }

    pub(super) fn sync_idle(
        &mut self,
        transcripts: &HashMap<String, Transcript>,
        active: Option<&str>,
        active_busy: bool,
        now: Instant,
    ) {
        self.idle.retain(|id, _| transcripts.contains_key(id));
        for id in transcripts.keys() {
            let is_active = active == Some(id.as_str());
            if let Some(slot) = self.idle.get_mut(id) {
                let prev = *slot;
                let grace = prev.grace_until().filter(|&g| now < g);
                *slot = if is_active {
                    let idle_since = match prev {
                        TabIdle::Active { idle_since, .. } if !active_busy => idle_since,
                        _ => now,
                    };
                    TabIdle::Active { idle_since, grace_until: grace }
                } else {
                    let since = match prev {
                        TabIdle::Cooling { since, .. } => since,
                        _ => now,
                    };
                    TabIdle::Cooling { since, grace_until: grace }
                };
            } else {
                let next = if is_active {
                    TabIdle::Active { idle_since: now, grace_until: None }
                } else {
                    TabIdle::Cooling { since: now, grace_until: None }
                };
                self.idle.insert(id.clone(), next);
            }
        }
    }

    /// Read-only check returning `Some(now)` only when the driver needs to run, avoiding both
    /// `borrow_mut()` and `Instant::now()` on steady-state `Idle` frames.
    pub(super) fn poll_now(&self, fp: Fingerprint) -> Option<Instant> {
        if self.wake_slot == WakeSlot::CancelPending {
            return Some(Instant::now());
        }
        if self.job.is_compressing() {
            return self.job.has_ready().then(Instant::now);
        }
        if fp.transcripts_len == 0 {
            return (!self.idle.is_empty() || matches!(self.phase, DriverPhase::Armed { .. }))
                .then(Instant::now);
        }
        if self.last_fp != Some(fp) {
            return Some(Instant::now());
        }
        match self.phase {
            DriverPhase::Armed { due } => {
                let now = Instant::now();
                (now >= due).then_some(now)
            }
            DriverPhase::Idle => None,
        }
    }

    pub(super) fn timing(&self, now: Instant) -> ColdPackTiming {
        let (driver_phase, next_due_in_ms) = match self.phase {
            DriverPhase::Idle => ("idle", None),
            DriverPhase::Armed { due } => {
                let rem = u64::try_from(due.saturating_duration_since(now).as_millis()).unwrap_or(u64::MAX);
                ("armed", Some(rem))
            }
        };
        let wake_slot = match self.wake_slot {
            WakeSlot::Synced => "synced",
            WakeSlot::CancelPending => "cancelPending",
        };
        let mut cooling_tracked_count = 0u64;
        let mut cooling_cooled_count = 0u64;
        let mut max_cooldown_elapsed_ms: Option<u64> = None;
        for &state in self.idle.values() {
            if let TabIdle::Cooling { since, grace_until } = state {
                cooling_tracked_count = cooling_tracked_count.saturating_add(1);
                let elapsed = now.saturating_duration_since(since);
                let ready_at = grace_until.map_or(since + BG_IDLE, |g| (since + BG_IDLE).max(g));
                if now >= ready_at {
                    cooling_cooled_count = cooling_cooled_count.saturating_add(1);
                }
                let ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
                max_cooldown_elapsed_ms = Some(max_cooldown_elapsed_ms.map_or(ms, |prev| prev.max(ms)));
            }
        }
        ColdPackTiming {
            cooldown_ms: BG_IDLE.as_millis() as u64,
            chunk_pace_ms: CHUNK_PACE.as_millis() as u64,
            keep_tail_messages: BG_KEEP_TAIL as u64,
            min_pack_extra_messages: BG_MIN_PACK_EXTRA as u64,
            driver_phase,
            wake_slot,
            next_due_in_ms,
            cooling_tracked_count,
            cooling_cooled_count,
            max_cooldown_elapsed_ms,
        }
    }
}
