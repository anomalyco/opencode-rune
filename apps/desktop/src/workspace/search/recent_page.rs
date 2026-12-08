//! Recent ranks the shared session records by the last list response. Projects and Customize
//! use the records' live server times (`shell/titlebar/recent-sessions-model.ts:397-417`,
//! `sidebar-organized.tsx:238-251`, `sidebar-customized.tsx:190-275`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;
use rune::time::Instant;
use opencode_kit::client::Request;
use opencode_kit::model::SessionInfo;
use serde_json::Value;
use crate::{App, Source};

#[derive(Clone, Default)]
pub struct Page {
    times: HashMap<String, i64>,
    idles: HashMap<String, i64>,
    range: Option<(i64, i64)>,
    sends: HashMap<String, SendTime>,
    receipts: VecDeque<(String, String)>,
}

/// `createSessionRecency` (packages/app/src/runtime/server/data.ts:95-98,139-188).
/// After catch-up, keep the server's time as a floor for a stale page.
#[derive(Clone, Copy)]
enum SendTime {
    Accepted { sent_at: i64, server_updated_at: i64 },
    CaughtUp(i64),
}

impl Page {
    fn listed(&mut self, list: &[SessionInfo]) {
        self.times.clear();
        self.idles.clear();
        for session in list {
            self.observe(session);
            self.times.insert(session.id.clone(), session.active_ms());
            self.idles.insert(session.id.clone(), session.idle.unwrap_or(0));
        }
        self.range = self.times.values().min().zip(self.times.values().max()).map(|(&min, &max)| (min, max));
    }

    /// Whether `record_info(info)` would advance an indexed session's `idle` recency.
    pub fn would_record_info(&self, info: &SessionInfo) -> bool {
        if !self.times.contains_key(&info.id) {
            return false;
        }
        let indexed_idle = self.idles.get(&info.id).copied().unwrap_or(0);
        info.idle.unwrap_or(0) > indexed_idle
    }

    /// Ports `mergeRootSessionIndex` (`packages/app/src/runtime/server/session-index.ts:4-20`)
    /// without mutating `SessionInfo` in `app.sessions`: records a newer completed-run `idle`
    /// timestamp when `info.idle > indexed_idle`, keeping raw `info.updated` intact for transcript
    /// cache invalidation (`pages/mod.rs:519,589`) and plugin `Sessions:Get`.
    pub fn record_info(&mut self, info: &SessionInfo) {
        if !self.would_record_info(info) {
            return;
        }
        let next_idle = info.idle.unwrap_or(0);
        self.idles.insert(info.id.clone(), next_idle);
        self.times.insert(info.id.clone(), info.active_ms());
    }

    fn clamped_ms(&self, session: &SessionInfo) -> i64 {
        let Some(&indexed_updated) = self.times.get(&session.id) else {
            return session.active_ms();
        };
        let indexed_idle = self.idles.get(&session.id).copied().unwrap_or(0);
        if session.idle.unwrap_or(0) > indexed_idle {
            session.active_ms()
        } else {
            indexed_updated
        }
    }

    pub fn would_observe(&self, session: &SessionInfo) -> bool {
        matches!(self.sends.get(&session.id), Some(SendTime::Accepted { server_updated_at, .. }) if session.active_ms() > *server_updated_at)
    }

    pub fn observe(&mut self, session: &SessionInfo) {
        if let Some(state) = self.sends.get_mut(&session.id)
            && let SendTime::Accepted { server_updated_at, .. } = *state
            && session.active_ms() > server_updated_at {
            *state = SendTime::CaughtUp(session.active_ms());
        }
    }

    fn accepted(&mut self, session: &str, prompt: &str, sent_at: i64, raw: i64) -> bool {
        // The enqueue and HTTP receipt can land in either order, even across a list reload.
        if self.receipts.iter().any(|(_, id)| id == prompt) { return false; }
        self.receipts.push_back((session.to_owned(), prompt.to_owned()));
        if self.receipts.len() > 512 && let Some((old, _)) = self.receipts.pop_front()
            && !self.receipts.iter().any(|(session, _)| session == &old) {
            self.sends.remove(&old);
        }
        let previous = match self.sends.get(session) {
            Some(SendTime::Accepted { server_updated_at, .. }) => *server_updated_at,
            Some(SendTime::CaughtUp(time)) => *time,
            None => 0,
        };
        let server_updated_at = raw.max(previous).max(self.times.get(session).copied().unwrap_or_default());
        self.sends.insert(session.to_owned(), SendTime::Accepted { sent_at, server_updated_at });
        true
    }

    fn project(&self, id: &str, raw: i64) -> i64 {
        match self.sends.get(id) {
            Some(SendTime::Accepted { sent_at, .. }) => raw.max(*sent_at),
            Some(SendTime::CaughtUp(time)) => raw.max(*time),
            None => raw,
        }
    }

    pub fn active_ms(&self, session: &SessionInfo) -> i64 {
        self.project(&session.id, self.clamped_ms(session))
    }

    pub fn time(&self, session: &SessionInfo) -> i64 {
        // A known session past the page stays behind its oldest row. A new one may join it.
        let snapshot = match (self.times.get(&session.id), self.range) {
            (Some(_), _) => self.clamped_ms(session),
            (None, Some((oldest, newest))) if session.created <= newest => session.active_ms().min(oldest),
            _ => session.active_ms(),
        };
        self.project(&session.id, snapshot)
    }
}

/// `recentReloadsOn`, recent-sessions-model.ts (#64503): reload page one only when a new root
/// session is created. Other changes (run ends, renames, archive) reach rows through live events.
pub fn reloads_on(ty: &str, data: &Value) -> bool {
    ty == "session.created" && data["parentID"].is_null()
}

/// One trailing-edge reload per server (`recent-sessions.tsx:133-146,319-322,334-344`).
#[derive(Default)]
pub enum Reload { #[default] BeforeFirstPage, Idle, Scheduled(Instant) }
enum Event { Invalidate, Poll, Refresh, Listed }
enum Effect { None, Wake(Duration), Fetch }

impl Reload {
    fn step(&mut self, event: Event, now: Instant) -> Effect {
        match event {
            Event::Invalidate | Event::Refresh if matches!(self, Self::BeforeFirstPage) => (),
            Event::Listed if matches!(self, Self::BeforeFirstPage) => *self = Self::Idle,
            Event::Listed => (),
            Event::Invalidate => *self = Self::Scheduled(now + Duration::from_millis(250)),
            Event::Refresh => *self = Self::Idle,
            Event::Poll => match *self {
                Self::BeforeFirstPage | Self::Idle => (),
                Self::Scheduled(at) if now < at => return Effect::Wake(at - now),
                Self::Scheduled(_) => { *self = Self::Idle; return Effect::Fetch; }
            },
        }
        Effect::None
    }
}

/// High-water retention ceiling for `ServerData::sessions` after merging a fresh newest-500 page.
/// All protected rows (fresh page, open tabs across windows, active route/opening, running/stopping/
/// starting/pending/request/inbox/unsent sessions, resident transcripts, newest `ARCHIVED_LIMIT`
/// archived roots, direct children of open tabs/transcripts, and their ancestor chains) are always
/// kept even when their combined count exceeds this ceiling.
const MAX_RETAINED_SESSIONS: usize = 1_000;

/// Minimum `sessions` vector capacity retained before `shrink_to` reclaims peak list spikes.
const MIN_SHRINK_CAPACITY: usize = 256;

impl App {
    /// Replace the page, dropping active roots that vanished from it (archived or deleted while
    /// disconnected) unless open in a tab or active route, which are re-verified via `Lookup`,
    /// then pruning excess stale unreferenced rows above [`MAX_RETAINED_SESSIONS`].
    pub(crate) fn sessions_listed(&mut self, mut list: Vec<SessionInfo>) {
        let prev_listed: HashSet<String> = self.recent_page.times.keys().cloned().collect();
        let incoming_len = list.len();
        let complete = incoming_len < opencode_kit::client::SESSION_INDEX_LIMIT;
        self.recent_page.listed(&list);
        let new_oldest = self.recent_page.range.map(|(min, _)| min);
        self.recent_reload.step(Event::Listed, Instant::now());
        let viewed: HashMap<String, Option<i64>> = self.sessions.iter().map(|s| (s.id.clone(), s.viewed)).collect();
        for info in &mut list {
            if let Some(&old) = viewed.get(&info.id) { info.viewed = info.viewed.max(old); }
        }
        let here = crate::servers::runtime::active(self).clone();
        let mut verify = Vec::new();
        for old in self.sessions.drain(..) {
            if self.recent_page.times.contains_key(&old.id) { continue; }
            let vanished = old.parent.is_none()
                && old.archived.is_none()
                && prev_listed.contains(&old.id)
                && (complete || new_oldest.is_some_and(|oldest| old.active_ms() >= oldest));
            if vanished {
                let open = self.tabs.iter().any(|t| !t.is_draft() && t.server == here && t.id == old.id)
                    || matches!(&*self.route, crate::Route::Session { id, server } if server == &here && *id == old.id);
                if !open { continue; }
                verify.push(old.id.clone());
            }
            list.push(old);
        }
        self.prune_stale_sessions(&here, incoming_len, &verify, &mut list);
        let floor = list.len().max(MIN_SHRINK_CAPACITY);
        if list.capacity() > floor.saturating_mul(2) {
            list.shrink_to(floor);
        }
        *self.sessions = list;
        if let Source::Live { requests: Some(r), .. } = &*self.source {
            for id in verify { r.send(Request::Lookup(id)).ok(); }
        }
        self.sidebar_inbox.heard_sessions();
        self.note_tab_titles();
    }

    /// Bounds monotonic `ServerData::sessions` growth across long multi-server runs by trimming
    /// unreferenced stale rows (completed subagents first, then aged archived roots beyond
    /// `ARCHIVED_LIMIT`, then aged-out unarchived roots) whenever `list.len()` exceeds
    /// [`MAX_RETAINED_SESSIONS`]. Skips trimming during the brief multi-window startup gap while a
    /// sibling window has not yet reported its shown tabs/route.
    fn prune_stale_sessions(
        &self,
        here: &opencode_kit::servers::ServerKey,
        incoming_len: usize,
        verify: &[String],
        list: &mut Vec<SessionInfo>,
    ) {
        let len = list.len();
        if len <= MAX_RETAINED_SESSIONS || crate::windows::any_other_window_unreported(&self.window.id) {
            return;
        }
        let other_shown = crate::windows::other_windows_shown(&self.window.id, here);
        let keep = {
            let mut id_to_idx: HashMap<&str, usize> = HashMap::with_capacity(len);
            for (i, s) in list.iter().enumerate() {
                id_to_idx.entry(s.id.as_str()).or_insert(i);
            }
            let mut protected = vec![false; len];
            let mut tab_or_transcript = vec![false; len];
            protected[..incoming_len.min(len)].fill(true);
            let mark = |id: &str, keep_children: bool, prot: &mut [bool], kids: &mut [bool]| {
                if let Some(&idx) = id_to_idx.get(id) {
                    prot[idx] = true;
                    if keep_children {
                        kids[idx] = true;
                    }
                }
            };
            for tab in &*self.tabs {
                if !tab.is_draft() && tab.server == *here {
                    mark(&tab.id, true, &mut protected, &mut tab_or_transcript);
                }
            }
            if let Some(pins) = self.kernel.slots.try_untracked(&crate::tabs::pins::PINS) {
                for r in pins.doc.refs() {
                    if r.server == *here {
                        mark(&r.session_id, false, &mut protected, &mut tab_or_transcript);
                    }
                }
            }
            for id in &other_shown {
                mark(id, true, &mut protected, &mut tab_or_transcript);
            }
            if let crate::Route::Session { id, server } = &*self.route
                && server == here
            {
                mark(id, true, &mut protected, &mut tab_or_transcript);
            }
            if let Some(opening) = self.opening.as_ref() {
                mark(&opening.id, true, &mut protected, &mut tab_or_transcript);
                if let crate::Route::Session { id, server } = &opening.from
                    && server == here
                {
                    mark(id, true, &mut protected, &mut tab_or_transcript);
                }
            }
            for id in &*self.running {
                mark(id, false, &mut protected, &mut tab_or_transcript);
            }
            for p in &*self.pending {
                mark(p.session(), false, &mut protected, &mut tab_or_transcript);
            }
            for (sid, _) in &*self.requests {
                mark(sid, false, &mut protected, &mut tab_or_transcript);
            }
            for (sid, inbox) in &*self.inboxes {
                if !inbox.items.is_empty() || inbox.compaction.is_some() {
                    mark(sid, false, &mut protected, &mut tab_or_transcript);
                }
            }
            for id in verify {
                mark(id, false, &mut protected, &mut tab_or_transcript);
            }
            for sid in self.transcripts.keys() {
                mark(sid, true, &mut protected, &mut tab_or_transcript);
            }
            for (i, s) in list.iter().enumerate() {
                if !protected[i]
                    && (self.stops.has(&s.id)
                        || self.queue.starts.has(&s.id)
                        || self.unsent.latest_for_session(&s.id).is_some())
                {
                    protected[i] = true;
                }
            }
            let arch_limit = crate::inbox_model::ARCHIVED_LIMIT;
            for a in self.inbox_archived().iter().take(arch_limit) {
                mark(&a.id, false, &mut protected, &mut tab_or_transcript);
            }
            let mut archived_roots: Vec<usize> = (0..len)
                .filter(|&i| list[i].parent.is_none() && list[i].archived.is_some())
                .collect();
            if archived_roots.len() > arch_limit {
                archived_roots.select_nth_unstable_by_key(arch_limit, |&i| {
                    let s = &list[i];
                    (std::cmp::Reverse(s.archived.unwrap_or(0)), std::cmp::Reverse(s.active_ms()), i)
                });
                archived_roots.truncate(arch_limit);
            }
            for i in archived_roots {
                protected[i] = true;
            }
            // Protect direct children of open tabs, shown routes, opening targets, and resident
            // transcripts so parent timelines, activity panels, and subagent counts stay exact.
            for (i, s) in list.iter().enumerate() {
                if let Some(parent) = s.parent.as_deref()
                    && let Some(&p_idx) = id_to_idx.get(parent)
                    && tab_or_transcript[p_idx]
                {
                    protected[i] = true;
                }
            }
            // Protect the full transitive ancestor chain of every protected session. Stopping when
            // a parent is already marked is cycle-safe and strictly O(N) because the outer loop
            // visits every initially protected node and each newly marked node is walked at once.
            for start in 0..len {
                if !protected[start] {
                    continue;
                }
                let mut cur = start;
                while let Some(parent) = list[cur].parent.as_deref()
                    && let Some(&p_idx) = id_to_idx.get(parent)
                {
                    if protected[p_idx] {
                        break;
                    }
                    protected[p_idx] = true;
                    cur = p_idx;
                }
            }
            let protected_count = protected.iter().filter(|&&k| k).count();
            let budget = MAX_RETAINED_SESSIONS.saturating_sub(protected_count);
            if budget > 0 {
                let mut unprotected: Vec<usize> = (0..len).filter(|&i| !protected[i]).collect();
                if unprotected.len() > budget {
                    unprotected.select_nth_unstable_by_key(budget, |&i| {
                        let s = &list[i];
                        let tier: u8 = if s.parent.is_some() {
                            2
                        } else if s.archived.is_some() {
                            1
                        } else {
                            0
                        };
                        (tier, std::cmp::Reverse(s.active_ms()), i)
                    });
                    unprotected.truncate(budget);
                }
                for i in unprotected {
                    protected[i] = true;
                }
            }
            protected
        };
        let mut i = 0usize;
        list.retain(|_| {
            let k = keep[i];
            i += 1;
            k
        });
    }

    pub(crate) fn schedule_recent_reload(&mut self) {
        self.recent_reload.step(Event::Invalidate, Instant::now());
    }

    pub(crate) fn prompt_accepted(&mut self, session: &str, prompt: &str) -> bool {
        let raw = self.session(session).map_or(0, SessionInfo::active_ms);
        self.recent_page.accepted(session, prompt, *self.now_ms, raw)
    }

    pub(crate) fn refresh_recent(&mut self) {
        self.recent_reload.step(Event::Refresh, Instant::now());
    }

    pub(crate) fn poll_recent_reload(&mut self, tx: &mut rune::Tx) {
        thread_local! {
            static ARMED_RELOAD: std::cell::RefCell<Vec<(String, u64, Instant, f64)>> =
                const { std::cell::RefCell::new(Vec::new()) };
        }
        let now = Instant::now();
        let token = crate::windows::peer::token(self);
        let target = match self.recent_reload {
            Reload::Scheduled(at) if now < at => Some(at),
            _ => None,
        };
        match self.recent_reload.step(Event::Poll, now) {
            Effect::Wake(delay) => {
                let clock = *self.clock;
                let due = target.unwrap_or_else(|| now + delay);
                let win = self.window.id.as_str();
                let already = ARMED_RELOAD.with(|v| {
                    let mut entries = v.borrow_mut();
                    if let Some(slot) = entries.iter_mut().find(|(id, tok, _, _)| id == win && *tok == token) {
                        if slot.2 == due && slot.3 > clock + 1e-3 && slot.3 - clock <= delay.as_secs_f64() + 0.5 {
                            return true;
                        }
                        slot.2 = due;
                        slot.3 = clock + delay.as_secs_f64();
                        return false;
                    }
                    if entries.len() >= 16 {
                        entries.retain(|(_, _, d, _)| *d > now);
                    }
                    entries.push((win.to_owned(), token, due, clock + delay.as_secs_f64()));
                    false
                });
                if !already {
                    tx.wake_after(delay);
                }
            }
            Effect::Fetch => {
                let win = self.window.id.as_str();
                ARMED_RELOAD.with(|v| { let mut e = v.borrow_mut(); if !e.is_empty() { e.retain(|(id, tok, _, _)| !(id == win && *tok == token)); } });
                if let Source::Live { requests: Some(r), .. } = &*self.source { r.send(Request::Sessions).ok(); }
            }
            Effect::None => {
                let win = self.window.id.as_str();
                ARMED_RELOAD.with(|v| { let mut e = v.borrow_mut(); if !e.is_empty() { e.retain(|(id, tok, _, _)| !(id == win && *tok == token)); } });
            }
        }
    }
}
