//! Explicit active-tab off-viewport and tighter inactive-tab cold-chunk packing policy driven
//! from `TranscriptEdits` write boundaries (`session.step.ended` / `session.execution.*` /
//! page merges) without per-frame `Tracked` invalidations or streaming-delta churn.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::time::Duration;

use opencode_kit::model::{Message, Transcript};
use rune::Tracked;
use rune::time::Instant;

use crate::{App, Route};

/// Generous hot tail kept uncompressed on the bottom-pinned active tab so normal scrolling and
/// live streaming stay `0 ms` instant while far-above turns compress into zstd cold chunks.
const ACTIVE_KEEP_TAIL: usize = 48;
/// Hysteresis above `ACTIVE_KEEP_TAIL` before count-based active packing triggers.
const ACTIVE_MIN_PACK_EXTRA: usize = 8;
/// Minimum hot tail preserved when byte-based active packing compresses heavy tool-output turns.
const ACTIVE_BYTE_KEEP_TAIL: usize = 24;
/// Retained-byte threshold on complete turns above `ACTIVE_BYTE_KEEP_TAIL` for active packing.
const ACTIVE_PACK_MIN_BYTES: usize = 256 * 1024;
/// Spare `Vec<Message>` slots retained after packing on an active tab to avoid next-push realloc.
const ACTIVE_VEC_CUSHION: usize = 8;

/// Tighter hot tail kept uncompressed on cooled inactive open tabs (`0.00 ms` `Alt+Down` switch).
const INACTIVE_KEEP_TAIL: usize = 12;
/// Hysteresis above `INACTIVE_KEEP_TAIL` before count-based inactive packing triggers.
const INACTIVE_MIN_PACK_EXTRA: usize = 4;
/// Retained-byte threshold on complete turns above `INACTIVE_KEEP_TAIL` for heavy short tabs.
const INACTIVE_PACK_MIN_BYTES: usize = 64 * 1024;
/// Extra messages kept hot above a scrolled-up inactive tab's saved scroll-anchor turn.
const INACTIVE_ANCHOR_MARGIN: usize = 12;

/// Minimum inactive duration before an open background tab begins tighter packing.
const INACTIVE_COOLDOWN: Duration = Duration::from_secs(15);
/// Grace period after an explicit unpack (scroll-up, Ctrl+F, Rewind, Fork, Jump, history page).
const UNPACK_GRACE: Duration = Duration::from_secs(30);
/// Minimum interval between opportunistic 1-chunk pack operations (`~200 µs` each).
const PACK_PACE: Duration = Duration::from_millis(250);

/// Explicit pacing state machine bounding opportunistic packing to at most one chunk per `PACK_PACE`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PackGate {
    #[default]
    Ready,
    Paced { until: Instant },
}

enum PackGateEvent {
    TryPack { now: Instant },
    NotePacked { now: Instant },
    Reset,
}

enum PackGateEffect {
    Allow,
    Defer,
}

impl PackGate {
    fn step(&mut self, event: PackGateEvent) -> PackGateEffect {
        match (*self, event) {
            (Self::Ready, PackGateEvent::TryPack { .. }) => PackGateEffect::Allow,
            (Self::Paced { until }, PackGateEvent::TryPack { now }) if now >= until => {
                *self = Self::Ready;
                PackGateEffect::Allow
            }
            (Self::Paced { .. }, PackGateEvent::TryPack { .. }) => PackGateEffect::Defer,
            (_, PackGateEvent::NotePacked { now }) => {
                *self = Self::Paced { until: now + PACK_PACE };
                PackGateEffect::Defer
            }
            (_, PackGateEvent::Reset) => {
                *self = Self::Ready;
                PackGateEffect::Defer
            }
        }
    }
}

/// Explicit per-session lifecycle state for active, cooling inactive, and post-unpack grace periods.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionPackState {
    Active,
    Cooling { since: Instant },
    UnpackGrace { until: Instant },
}

enum SessionPackEvent {
    BecameActive { now: Instant },
    BecameInactive { now: Instant },
    Unpacked { now: Instant },
}

impl SessionPackState {
    fn step(prev: Option<Self>, event: SessionPackEvent) -> Self {
        match (prev, event) {
            (_, SessionPackEvent::Unpacked { now }) => {
                Self::UnpackGrace { until: now + UNPACK_GRACE }
            }
            (Some(Self::UnpackGrace { until }), SessionPackEvent::BecameActive { now })
                if now < until =>
            {
                Self::UnpackGrace { until }
            }
            (_, SessionPackEvent::BecameActive { .. }) => Self::Active,
            (Some(Self::UnpackGrace { until }), SessionPackEvent::BecameInactive { now })
                if now < until =>
            {
                Self::UnpackGrace { until }
            }
            (Some(Self::Cooling { since }), SessionPackEvent::BecameInactive { .. }) => {
                Self::Cooling { since }
            }
            (_, SessionPackEvent::BecameInactive { now }) => Self::Cooling { since: now },
        }
    }

    fn active_eligible(self, now: Instant) -> bool {
        match self {
            Self::Active => true,
            Self::UnpackGrace { until } => now >= until,
            Self::Cooling { .. } => false,
        }
    }

    fn inactive_cooled(self, now: Instant) -> bool {
        match self {
            Self::Cooling { since } => now.saturating_duration_since(since) >= INACTIVE_COOLDOWN,
            Self::UnpackGrace { until } => now >= until,
            Self::Active => false,
        }
    }
}

#[derive(Default)]
enum ActivePackTarget {
    #[default]
    None,
    Eligible { id: String },
}

struct InactiveTarget {
    id: String,
    keep_tail: usize,
    observed_len: usize,
    priority_bytes: usize,
    avail: usize,
}

/// Narrow untracked fingerprint gating [`PackPolicy::observe`]: omits `Tracked::version(&app.transcripts)`
/// so token-by-token streaming takes an `O(1)` allocation-free fast path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ObserveFp {
    cell: u64,
    route_ver: u64,
    ends_ver: u64,
    pages_ver: u64,
    running_ver: u64,
    starts_ver: u64,
    sessions_ver: u64,
    opening_ver: u64,
    find_ver: u64,
    rewind_ver: u64,
    fork_ver: u64,
    shells_ver: u64,
    transcripts_len: usize,
    echoes_len: usize,
    active_server_ver: u64,
    near_top_nonempty: bool,
    other_live_window: bool,
}

impl ObserveFp {
    fn capture(app: &App) -> Self {
        let slots = &app.kernel.slots;
        let near_top_nonempty = !Tracked::untracked(&app.pages).near_top().is_empty();
        let other_live_window =
            crate::windows::any_other_live_window(&Tracked::untracked(&app.window).id);
        Self {
            cell: Tracked::id(&app.transcripts),
            route_ver: Tracked::version(&app.route),
            ends_ver: Tracked::version(&app.timeline_fx.ends),
            pages_ver: Tracked::version(&app.pages),
            running_ver: Tracked::version(&app.running),
            starts_ver: Tracked::version(&app.queue.starts),
            sessions_ver: Tracked::version(&app.sessions),
            opening_ver: Tracked::version(&app.opening),
            find_ver: slots.try_tracked(&crate::find::FIND).map_or(0, Tracked::version),
            rewind_ver: slots.try_tracked(&crate::rewind::REWIND).map_or(0, Tracked::version),
            fork_ver: slots.try_tracked(&crate::fork::FORK).map_or(0, Tracked::version),
            shells_ver: slots.try_tracked(&crate::subagents::SHELLS).map_or(0, Tracked::version),
            transcripts_len: Tracked::untracked(&app.transcripts).len(),
            echoes_len: app.composer_ext.attach.echoes.len(),
            active_server_ver: app.checkout.version(),
            near_top_nonempty,
            other_live_window,
        }
    }
}

/// Calm SSE boundaries where opportunistic 1-chunk packing may run without interfering with
/// live text-delta streaming, `TextAppendProof`, or user-bubble launch animations.
pub(super) fn is_pack_trigger_event(ty: &str) -> bool {
    matches!(
        ty,
        "session.execution.succeeded"
            | "session.execution.failed"
            | "session.execution.interrupted"
            | "session.step.ended"
            | "session.step.failed"
    )
}

#[derive(Default)]
pub(super) struct PackPolicy {
    cell: u64,
    last_fp: Option<ObserveFp>,
    gate: PackGate,
    states: HashMap<String, SessionPackState>,
    active: ActivePackTarget,
    inactive: Vec<InactiveTarget>,
}

impl PackPolicy {
    pub(super) fn reset_for_cell(&mut self, cell: u64) {
        if self.cell != cell {
            self.cell = cell;
            self.last_fp = None;
            self.gate.step(PackGateEvent::Reset);
            self.states.clear();
            self.active = ActivePackTarget::None;
            self.inactive.clear();
        }
    }

    pub(super) fn forget(&mut self, id: &str) {
        self.states.remove(id);
        if matches!(&self.active, ActivePackTarget::Eligible { id: aid } if aid == id) {
            self.active = ActivePackTarget::None;
        }
        self.inactive.retain(|e| e.id != id);
        self.last_fp = None;
    }

    pub(super) fn note_unpacked(&mut self, id: &str) {
        let now = Instant::now();
        let prev = self.states.get(id).copied();
        self.states
            .insert(id.to_owned(), SessionPackState::step(prev, SessionPackEvent::Unpacked { now }));
        self.inactive.retain(|e| e.id != id);
    }

    pub(super) fn note_packed(&mut self) {
        self.gate.step(PackGateEvent::NotePacked { now: Instant::now() });
    }

    /// Captures a read-only, untracked eligibility snapshot whenever route, scroll-follow,
    /// running state, reverts, Find/Rewind/Fork, or transcript count changes.
    pub(super) fn observe(&mut self, app: &App) {
        let fp = ObserveFp::capture(app);
        if self.last_fp == Some(fp) {
            return;
        }
        self.last_fp = Some(fp);
        let now = Instant::now();
        if self.cell != fp.cell {
            self.cell = fp.cell;
            self.gate.step(PackGateEvent::Reset);
            self.states.clear();
        }
        let transcripts = Tracked::untracked(&app.transcripts);
        self.states.retain(|id, _| transcripts.contains_key(id));
        self.active = ActivePackTarget::None;
        self.inactive.clear();

        if fp.other_live_window
            || Tracked::untracked(&app.opening).is_some()
            || crate::launch::trace::held().is_some()
            || transcripts.is_empty()
        {
            return;
        }

        let active_server = app.checkout.active_untracked();
        let active_id = match Tracked::untracked(&app.route) {
            Route::Session { server, id } if server == active_server => Some(id.as_str()),
            _ => None,
        };
        for sid in transcripts.keys() {
            let prev = self.states.get(sid).copied();
            let ev = if active_id == Some(sid.as_str()) {
                SessionPackEvent::BecameActive { now }
            } else {
                SessionPackEvent::BecameInactive { now }
            };
            self.states.insert(sid.clone(), SessionPackState::step(prev, ev));
        }

        let pages = Tracked::untracked(&app.pages);
        if pages.bridge_messages().next().is_some() {
            return;
        }
        let near_top = pages.near_top();
        let ends = Tracked::untracked(&app.timeline_fx.ends);
        let running = Tracked::untracked(&app.running);
        let starts = Tracked::untracked(&app.queue.starts);
        let sessions = Tracked::untracked(&app.sessions);
        let slots = &app.kernel.slots;
        let find_open = slots.try_untracked(&crate::find::FIND).is_some_and(|f| f.is_open());
        let rewind = slots.try_untracked(&crate::rewind::REWIND);
        let forking = slots.try_untracked(&crate::fork::FORK).and_then(|f| f.forking_session());
        let shells = slots.try_untracked(&crate::subagents::SHELLS);
        let job_tracker = shells.and_then(|sh| sh.jobs.get(active_server.as_str()));

        let has_pool = pages.has_pool();
        let shared_blocked = |sid: &str| {
            near_top.as_str() == sid
                || pages.gap(sid)
                || pages.loading_older(sid)
                || pages.has_pending_or_ready(sid)
                || (has_pool && !pages.first_read_done(sid))
                || sessions.iter().any(|s| s.id == sid && s.has_revert())
                || app.composer_ext.attach.echoes.iter().any(|(s, _, _)| s.as_str() == sid)
                || rewind.is_some_and(|r| r.busy(sid) || r.taking_back(sid))
                || forking == Some(sid)
        };

        if let Some(aid) = active_id
            && !find_open
            && ends.at_end(aid)
            && !ends.due(aid)
            && !shared_blocked(aid)
        {
            self.active = ActivePackTarget::Eligible { id: aid.to_owned() };
        }

        for (sid, t) in transcripts {
            if active_id == Some(sid.as_str()) {
                continue;
            }
            if t.messages.len() <= INACTIVE_KEEP_TAIL
                || shared_blocked(sid)
                || running.contains(sid)
                || starts.has(sid)
                || t.busy()
                || shells.is_some_and(|sh| sh.running().iter().any(|r| r.session.as_str() == sid))
                || job_tracker.is_some_and(|tr| tr.running().into_iter().any(|j| j.owner() == sid))
            {
                continue;
            }
            let Some(mut keep_tail) = inactive_keep_tail(ends, sid, &t.messages) else {
                continue;
            };
            if let Some(todo_keep) = t.unfinished_todo_keep_tail(keep_tail) {
                keep_tail = keep_tail.max(todo_keep);
            }
            let Some(avail) = t.packable_turn_prefix(keep_tail) else {
                continue;
            };
            if t.has_unsettled_work(0..t.messages.len()) {
                continue;
            }
            let prefix_bytes = t.prefix_retained_bytes(avail);
            let count_ok = t.messages.len() >= keep_tail.saturating_add(INACTIVE_MIN_PACK_EXTRA);
            if !count_ok && prefix_bytes < INACTIVE_PACK_MIN_BYTES {
                continue;
            }
            self.inactive.push(InactiveTarget {
                id: sid.clone(),
                keep_tail,
                observed_len: t.messages.len(),
                priority_bytes: prefix_bytes,
                avail,
            });
        }
        self.inactive.sort_unstable_by(|a, b| {
            b.priority_bytes
                .cmp(&a.priority_bytes)
                .then_with(|| b.avail.cmp(&a.avail))
                .then_with(|| a.id.cmp(&b.id))
        });
        if self.states.capacity() > self.states.len().saturating_mul(2).saturating_add(16) {
            self.states.shrink_to_fit();
        }
        if self.inactive.capacity() > self.inactive.len().saturating_mul(2).saturating_add(8) {
            self.inactive.shrink_to_fit();
        }
    }

    /// Packs at most one `~64 KiB` chunk of complete settled turns far above the bottom-pinned
    /// active viewport, keeping a generous hot tail uncompressed for instant scrolling and streaming.
    pub(super) fn try_pack_active(&mut self, cell: u64, id: &str, t: &mut Transcript) -> bool {
        if self.cell != cell
            || !matches!(&self.active, ActivePackTarget::Eligible { id: aid } if aid == id)
        {
            return false;
        }
        let now = Instant::now();
        if !self.states.get(id).copied().is_some_and(|st| st.active_eligible(now))
            || t.messages.len() <= ACTIVE_BYTE_KEEP_TAIL
        {
            return false;
        }
        let Some(keep_tail) = active_pack_keep_tail(t) else {
            return false;
        };
        if !matches!(self.gate.step(PackGateEvent::TryPack { now }), PackGateEffect::Allow) {
            return false;
        }
        if !t.pack_older_one_chunk_with_cushion(keep_tail, ACTIVE_VEC_CUSHION) {
            return false;
        }
        self.gate.step(PackGateEvent::NotePacked { now });
        true
    }

    /// Packs at most one `~64 KiB` chunk from one cooled inactive open tab (`id != skip_id`) down
    /// to `INACTIVE_KEEP_TAIL` (`12` messages + full newest turn + scroll anchor / open todo).
    pub(super) fn try_pack_one_inactive(
        &mut self,
        cell: u64,
        skip_id: &str,
        rows: &mut HashMap<String, Transcript>,
    ) -> Option<String> {
        if self.cell != cell || self.inactive.is_empty() {
            return None;
        }
        let now = Instant::now();
        if !matches!(self.gate.step(PackGateEvent::TryPack { now }), PackGateEffect::Allow) {
            return None;
        }
        let mut idx = 0usize;
        while idx < self.inactive.len() {
            if self.inactive[idx].id.as_str() == skip_id {
                idx += 1;
                continue;
            }
            let cooled = self
                .states
                .get(self.inactive[idx].id.as_str())
                .copied()
                .is_some_and(|st| st.inactive_cooled(now));
            if !cooled {
                idx += 1;
                continue;
            }
            let keep_tail = self.inactive[idx].keep_tail;
            let observed_len = self.inactive[idx].observed_len;
            let Some(t) = rows.get_mut(self.inactive[idx].id.as_str()) else {
                self.inactive.remove(idx);
                continue;
            };
            if t.messages.len() != observed_len
                || t.busy()
                || t.has_unsettled_work(0..t.messages.len())
            {
                self.inactive.remove(idx);
                continue;
            }
            if !t.pack_older_one_chunk_with_cushion(keep_tail, 0) {
                self.inactive.remove(idx);
                continue;
            }
            let packed_id = self.inactive[idx].id.clone();
            let next_len = t.messages.len();
            let still_eligible = t.packable_turn_prefix(keep_tail).and_then(|avail| {
                let bytes = t.prefix_retained_bytes(avail);
                let count_ok = next_len >= keep_tail.saturating_add(INACTIVE_MIN_PACK_EXTRA);
                (count_ok || bytes >= INACTIVE_PACK_MIN_BYTES).then_some((avail, bytes))
            });
            if let Some((avail, bytes)) = still_eligible {
                let entry = &mut self.inactive[idx];
                entry.observed_len = next_len;
                entry.avail = avail;
                entry.priority_bytes = bytes;
            } else {
                self.inactive.remove(idx);
            }
            self.gate.step(PackGateEvent::NotePacked { now });
            return Some(packed_id);
        }
        None
    }

    pub(super) fn estimated_bytes(&self) -> usize {
        let states_bytes = self
            .states
            .capacity()
            .saturating_mul(size_of::<String>() + size_of::<SessionPackState>() + 1)
            .saturating_add(self.states.keys().fold(0usize, |a, k| a.saturating_add(k.capacity())));
        let active_bytes = match &self.active {
            ActivePackTarget::Eligible { id } => id.capacity(),
            ActivePackTarget::None => 0,
        };
        let inactive_bytes = self
            .inactive
            .capacity()
            .saturating_mul(size_of::<InactiveTarget>())
            .saturating_add(
                self.inactive.iter().fold(0usize, |a, e| a.saturating_add(e.id.capacity())),
            );
        states_bytes.saturating_add(active_bytes).saturating_add(inactive_bytes)
    }
}

fn active_pack_keep_tail(t: &Transcript) -> Option<usize> {
    let len = t.messages.len();
    if len >= ACTIVE_KEEP_TAIL.saturating_add(ACTIVE_MIN_PACK_EXTRA) {
        let mut keep = ACTIVE_KEEP_TAIL;
        if let Some(todo_keep) = t.unfinished_todo_keep_tail(keep) {
            keep = keep.max(todo_keep);
        }
        if len >= keep.saturating_add(ACTIVE_MIN_PACK_EXTRA)
            && let Some(avail) = t.packable_turn_prefix(keep)
            && !t.has_unsettled_work(0..avail)
        {
            return Some(keep);
        }
    }
    let mut keep = ACTIVE_BYTE_KEEP_TAIL;
    if let Some(todo_keep) = t.unfinished_todo_keep_tail(keep) {
        keep = keep.max(todo_keep);
    }
    let avail = t.packable_turn_prefix(keep)?;
    if t.has_unsettled_work(0..avail) || t.prefix_retained_bytes(avail) < ACTIVE_PACK_MIN_BYTES {
        return None;
    }
    Some(keep)
}

fn inactive_keep_tail(
    ends: &session_view::jump::Ends,
    sid: &str,
    messages: &[Message],
) -> Option<usize> {
    if ends.at_end(sid) {
        return Some(INACTIVE_KEEP_TAIL);
    }
    let (row_key, _) = ends.place(sid)?;
    let anchor = messages.iter().position(|m| {
        let id = m.id();
        !id.is_empty() && row_key_has_id(&row_key, id)
    })?;
    let turn_start = messages[..=anchor]
        .iter()
        .rposition(|m| matches!(m, Message::User { .. }))
        .unwrap_or(anchor);
    let hot_from = turn_start.saturating_sub(INACTIVE_ANCHOR_MARGIN);
    Some(messages.len().saturating_sub(hot_from).max(INACTIVE_KEEP_TAIL))
}

fn row_key_has_id(row_key: &str, id: &str) -> bool {
    let is_id_byte = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let bytes = row_key.as_bytes();
    let mut start = 0usize;
    while let Some(rel) = row_key[start..].find(id) {
        let pos = start + rel;
        let end = pos + id.len();
        let left_ok = pos == 0 || !is_id_byte(bytes[pos - 1]);
        let right_ok = end == bytes.len() || !is_id_byte(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        start = pos + row_key[pos..].chars().next().map_or(1, char::len_utf8);
    }
    false
}
