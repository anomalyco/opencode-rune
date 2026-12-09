//! Active maintenance trimming for [`ReviewPane`]: keeps the currently open Review panel and active
//! session untouched while capping inactive background session diff caches and snapshot entries so
//! multi-tab runs do not retain up to `REVIEW_SESSIONS_CAP` (4) full diff trees indefinitely.

use std::rc::Rc;

use crate::{REVIEW_CACHE_CAP, REVIEW_SESSIONS_CAP, ReviewCacheKey, ReviewPane, SessionReview};

/// Maximum resident `SessionReview` entries kept across quiet maintenance when Review is visible
/// (active session + 1 most recently used inactive session).
const MAINTENANCE_SESSIONS_SHOWN_CAP: usize = 2;
/// Maximum resident `SessionReview` entries kept across quiet maintenance when Review is closed
/// (the active session, or 1 most recent session on Home/Draft).
const MAINTENANCE_SESSIONS_CLOSED_CAP: usize = 1;
/// Maximum `CachedReview` snapshots kept across quiet maintenance when Review is visible.
const MAINTENANCE_CACHE_SHOWN_CAP: usize = 2;
/// Maximum `CachedReview` snapshots kept across quiet maintenance when Review is closed.
const MAINTENANCE_CACHE_CLOSED_CAP: usize = 1;

impl ReviewPane {
    fn maintenance_caps(review_shown: bool) -> (usize, usize) {
        if review_shown {
            (MAINTENANCE_SESSIONS_SHOWN_CAP, MAINTENANCE_CACHE_SHOWN_CAP)
        } else {
            (MAINTENANCE_SESSIONS_CLOSED_CAP, MAINTENANCE_CACHE_CLOSED_CAP)
        }
    }

    fn can_evict_session(&self, id: &str, active_session: Option<&str>) -> bool {
        let asked_id = self.asked.as_ref().map(|(sid, ..)| sid.as_str());
        active_session != Some(id) && asked_id != Some(id) && !self.waiting.contains(id)
    }

    /// Untracked pre-check for [`Self::trim_maintenance`] so clean windows skip mutating `REVIEW`.
    pub fn has_prunable_maintenance(&self, active_session: Option<&str>, review_shown: bool) -> bool {
        let (session_cap, cache_cap) = Self::maintenance_caps(review_shown);
        let extra_sessions = self.sessions.len() > session_cap
            && self.sessions.keys().any(|id| self.can_evict_session(id, active_session));
        let extra_cache = self.cache.len() > cache_cap;
        let cold_full_texts = self.sessions.iter().any(|(id, sr)| {
            (!review_shown || active_session != Some(id.as_str())) && sr.has_full_texts()
        });
        extra_sessions || extra_cache || cold_full_texts
    }

    /// Trims inactive background `SessionReview` entries, cold expanded `full_texts`, and excess
    /// `CachedReview` snapshots during quiet maintenance / rest without ever disturbing the active
    /// session or an open Review panel. Displaced diff trees drop off the UI thread.
    pub fn trim_maintenance(&mut self, active_session: Option<&str>, review_shown: bool) {
        let (session_cap, cache_cap) = Self::maintenance_caps(review_shown);
        while self.sessions.len() > session_cap {
            let oldest = self
                .sessions
                .iter()
                .filter(|(k, _)| self.can_evict_session(k.as_str(), active_session))
                .min_by_key(|(_, sr)| sr.last_used)
                .map(|(k, _)| k.clone());
            let Some(id) = oldest else { break };
            if let Some(evicted) = self.sessions.remove(&id) {
                evicted.drop_heavy_off_ui();
            }
        }
        for (id, sr) in &mut self.sessions {
            if !review_shown || active_session != Some(id.as_str()) {
                sr.clear_full_texts();
            }
        }
        let active_files_ptr = active_session
            .and_then(|sid| self.sessions.get(sid))
            .map(|sr: &SessionReview| Rc::as_ptr(&sr.diffs.shared_files()) as usize);
        while self.cache.len() > cache_cap {
            let is_active_cache = |k: &ReviewCacheKey, ptr: usize| {
                active_files_ptr == Some(ptr)
                    || matches!(k, ReviewCacheKey::Turn { session_id, .. } if active_session == Some(session_id.as_str()))
            };
            let oldest = self
                .cache
                .iter()
                .filter(|(k, v)| !is_active_cache(k, Rc::as_ptr(&v.files) as usize))
                .min_by_key(|(_, v)| v.seq)
                .or_else(|| self.cache.iter().min_by_key(|(_, v)| v.seq))
                .map(|(k, _)| k.clone());
            let Some(key) = oldest else { break };
            if let Some(evicted) = self.cache.remove(&key) {
                evicted.drop_heavy_off_ui();
            }
        }
        if self.cache.capacity() > self.cache.len().max(REVIEW_CACHE_CAP) * 2 {
            self.cache.shrink_to(self.cache.len());
        }
        if self.sessions.capacity() > self.sessions.len().max(REVIEW_SESSIONS_CAP) * 2 {
            self.sessions.shrink_to(self.sessions.len());
        }
    }
}
