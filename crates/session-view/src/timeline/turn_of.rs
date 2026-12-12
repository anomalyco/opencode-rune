//! Bounded per-session LRU cache for prompt ordinal lookup (`turn_of`).
//!
//! Replaces the legacy single-slot `TURN_OF` cache so multi-tab switching across up to
//! [`MAX_TURN_OF_SESSIONS`] resident sessions never rescans `t.messages` on warm tab return while
//! keeping total retained prompt indices bounded by [`MAX_TURN_OF_ENTRIES`] and accurately
//! accounted in `app.session_view.timeline_tls`.

#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::collections::VecDeque;

use opencode_kit::model::{Message, Transcript};

use super::lru::sync_opt_str;

/// Maximum resident sessions retained in `TURN_OF` on native desktop (`8` on `wasm32`).
#[cfg(not(target_arch = "wasm32"))]
const MAX_TURN_OF_SESSIONS: usize = 16;
#[cfg(target_arch = "wasm32")]
const MAX_TURN_OF_SESSIONS: usize = 8;

/// Maximum total cached prompt indices across all sessions in `TURN_OF` (`<= 128 KiB` on 64-bit).
#[cfg(not(target_arch = "wasm32"))]
const MAX_TURN_OF_ENTRIES: usize = 16_384;
#[cfg(target_arch = "wasm32")]
const MAX_TURN_OF_ENTRIES: usize = 4_096;

struct TurnOfEntry {
    session: String,
    msg_len: usize,
    last_id: Option<String>,
    prompts: Vec<usize>,
}

impl TurnOfEntry {
    #[inline]
    fn matches(&self, session: &str, msg_len: usize, last_id: Option<&str>) -> bool {
        self.session == session && self.msg_len == msg_len && self.last_id.as_deref() == last_id
    }

    fn rebuild(&mut self, t: &Transcript, last_id: Option<&str>) {
        self.msg_len = t.messages.len();
        sync_opt_str(&mut self.last_id, last_id);
        self.prompts.clear();
        self.prompts.extend(
            t.messages
                .iter()
                .enumerate()
                .filter(|(_, m)| matches!(m, Message::User { .. }))
                .map(|(i, _)| i),
        );
    }

    fn shrink_excess(&mut self) {
        if self.prompts.capacity() > self.prompts.len().max(16).saturating_mul(2) {
            let len = self.prompts.len();
            self.prompts.shrink_to(len);
        }
    }

    fn heap_bytes(&self) -> usize {
        self.session
            .capacity()
            .saturating_add(self.last_id.as_ref().map_or(0, String::capacity))
            .saturating_add(self.prompts.capacity().saturating_mul(std::mem::size_of::<usize>()))
    }
}

struct TurnOfLru {
    entries: VecDeque<TurnOfEntry>,
    total_entries: usize,
}

impl TurnOfLru {
    const fn new() -> Self {
        Self { entries: VecDeque::new(), total_entries: 0 }
    }

    fn evict_over_budget(&mut self) {
        while self.entries.len() > 1 && self.total_entries > MAX_TURN_OF_ENTRIES {
            if let Some(evicted) = self.entries.pop_front() {
                self.total_entries = self.total_entries.saturating_sub(evicted.prompts.len());
            }
        }
    }

    fn with_prompts<R>(&mut self, t: &Transcript, f: impl FnOnce(&[usize]) -> R) -> R {
        let last = t.messages.last().map(Message::id);
        if let Some(pos) = self.entries.iter().rposition(|e| e.session == t.session) {
            let last_idx = self.entries.len() - 1;
            if pos != last_idx
                && let Some(entry) = self.entries.remove(pos)
            {
                self.entries.push_back(entry);
            }
            if let Some(entry) = self.entries.back_mut()
                && !entry.matches(&t.session, t.messages.len(), last)
            {
                self.total_entries = self.total_entries.saturating_sub(entry.prompts.len());
                entry.rebuild(t, last);
                self.total_entries = self.total_entries.saturating_add(entry.prompts.len());
                self.evict_over_budget();
            }
            return f(&self.entries.back().expect("just touched").prompts);
        }

        let mut reused = if self.entries.len() >= MAX_TURN_OF_SESSIONS {
            self.entries.pop_front().map(|e| {
                self.total_entries = self.total_entries.saturating_sub(e.prompts.len());
                e
            })
        } else {
            None
        };
        let entry = match reused.take() {
            Some(mut e) => {
                e.session.clear();
                e.session.push_str(&t.session);
                e.rebuild(t, last);
                e
            }
            None => {
                let mut e = TurnOfEntry {
                    session: t.session.clone(),
                    msg_len: 0,
                    last_id: None,
                    prompts: Vec::new(),
                };
                e.rebuild(t, last);
                e
            }
        };
        self.total_entries = self.total_entries.saturating_add(entry.prompts.len());
        self.entries.push_back(entry);
        self.evict_over_budget();
        f(&self.entries.back().expect("just inserted").prompts)
    }

    fn rest_trim(&mut self, kept: &[(u64, String)]) {
        self.entries.retain_mut(|e| {
            let keep = kept.iter().any(|(_, id)| id == &e.session);
            if keep {
                e.shrink_excess();
            }
            keep
        });
        self.recompute_total();
        if self.entries.is_empty() {
            self.entries.shrink_to_fit();
        } else if self.entries.capacity() > self.entries.len().max(4).saturating_mul(2) {
            self.entries.shrink_to(self.entries.len());
        }
    }

    fn forget(&mut self, ids: &[String]) {
        let before = self.entries.len();
        self.entries.retain(|e| !ids.iter().any(|id| id == &e.session));
        if self.entries.len() != before {
            self.recompute_total();
            if self.entries.is_empty() {
                self.entries.shrink_to_fit();
            }
        }
    }

    fn recompute_total(&mut self) {
        self.total_entries = self.entries.iter().map(|e| e.prompts.len()).sum();
    }

    fn cache_bytes(&self) -> usize {
        let backing = self.entries.capacity().saturating_mul(std::mem::size_of::<TurnOfEntry>());
        self.entries
            .iter()
            .fold(backing, |acc, e| acc.saturating_add(e.heap_bytes()))
    }
}

thread_local! {
    static TURN_OF: RefCell<TurnOfLru> = const { RefCell::new(TurnOfLru::new()) };
}

pub(super) fn rest_turn_of(kept: &[(u64, String)]) {
    TURN_OF.with(|c| {
        if let Ok(mut g) = c.try_borrow_mut() {
            g.rest_trim(kept);
        }
    });
}

pub(super) fn forget_turn_of(ids: &[String]) {
    TURN_OF.with(|c| {
        if let Ok(mut g) = c.try_borrow_mut() {
            g.forget(ids);
        }
    });
}

pub(super) fn turn_of_cache_bytes() -> usize {
    TURN_OF.with(|c| c.try_borrow().map_or(0, |g| g.cache_bytes()))
}

/// Prompt `message`'s place among the transcript's prompts, 1-based, and how many there are,
/// for its turn heading. Counted once per transcript as it stands (its session, length and last
/// message), not per row build.
pub fn turn_of(t: &Transcript, message: usize) -> (usize, usize) {
    TURN_OF.with(|c| c.borrow_mut().with_prompts(t, |ps| (ps.partition_point(|&i| i < message) + 1, ps.len())))
}
