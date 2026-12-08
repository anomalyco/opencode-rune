//! Per-server liveness predicate and candidate-collection helpers for `memory_reclaim`.

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};

use opencode_kit::model::SessionInfo;
use opencode_kit::servers::ServerKey;
use rune::Tracked;

use crate::{App, Route, files, windows};

/// Borrowed per-server liveness predicate that avoids rebuilding `Catalog` or cloning
/// unreferenced subagent session IDs during periodic 30 s sweeps.
///
/// Product invariant: every open non-draft tab (even inactive background tabs) stays protected in
/// `ServerKeep::shown` so switching between open sidebar tabs is always instant without reload
/// spinners. Reclamation instead compacts/drops duplicate buffers, closed tabs, and idle caches.
pub(super) struct ServerKeep<'a> {
    shown: HashSet<&'a str>,
    starts: &'a crate::new_session::Starts,
    sessions_tracked: &'a Tracked<Vec<SessionInfo>>,
    sessions: &'a [SessionInfo],
    catalog: Option<&'a crate::session_catalog::Catalog>,
    parents: OnceCell<HashMap<&'a str, Option<&'a str>>>,
}

impl<'a> ServerKeep<'a> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        srv: &ServerKey, tabs: &'a [crate::tabs::Tab], route: &'a Route,
        opening: Option<&'a crate::session_pages::Opening>, running: &'a HashSet<String>,
        other_shown: &'a [String], starts: &'a crate::new_session::Starts,
        sessions_tracked: &'a Tracked<Vec<SessionInfo>>, catalog: Option<&'a crate::session_catalog::Catalog>,
    ) -> Self {
        let route_id = match route { Route::Session { server, id } if server == srv => Some(id.as_str()), _ => None };
        let open_id = opening.and_then(|o| match &o.from { Route::Session { server, id } if server == srv => Some(id.as_str()), _ => None });
        let shown = tabs.iter().filter(|t| !t.is_draft() && t.server == *srv).map(|t| t.id.as_str())
            .chain(route_id).chain(open_id)
            .chain(running.iter().map(String::as_str))
            .chain(other_shown.iter().map(String::as_str))
            .collect();
        Self { shown, starts, sessions_tracked, sessions: Tracked::untracked(sessions_tracked), catalog, parents: OnceCell::new() }
    }

    fn parent_of(&self, id: &str) -> Option<&'a str> {
        if self.sessions.len() < crate::session_catalog::THRESHOLD {
            return self.sessions.iter().find(|s| s.id == id)?.parent.as_deref();
        }
        if let Some(hit) = self.catalog.and_then(|c| c.lookup_cached_index(self.sessions_tracked, id)) {
            return hit.and_then(|i| self.sessions[i].parent.as_deref());
        }
        let map = self.parents.get_or_init(|| {
            let mut m = HashMap::with_capacity(self.sessions.len());
            for s in self.sessions { m.entry(s.id.as_str()).or_insert(s.parent.as_deref()); }
            m
        });
        map.get(id).copied().flatten()
    }

    fn has_shown_ancestor<'s>(&self, mut cur: &'s str, max_steps: usize) -> bool where 'a: 's {
        for _ in 0..max_steps {
            if self.shown.contains(cur) { return true; }
            let Some(parent) = self.parent_of(cur) else { return false };
            cur = parent;
        }
        false
    }

    pub(super) fn is_kept(&self, id: &str) -> bool {
        self.starts.has(id) || (!self.shown.is_empty() && self.has_shown_ancestor(id, 33))
    }

    fn is_session_kept(&self, sess: &SessionInfo) -> bool {
        self.starts.has(&sess.id) || (!self.shown.is_empty() && (
            self.shown.contains(sess.id.as_str())
                || sess.parent.as_deref().is_some_and(|p| self.has_shown_ancestor(p, 32))
        ))
    }

    pub(super) fn extend_all(&self, kept_ids: &mut HashSet<String>, mut keep_dirs: Option<&mut HashSet<String>>) {
        if self.shown.is_empty() && self.starts.is_empty() { return; }
        for &id in &self.shown {
            if !kept_ids.contains(id) { kept_ids.insert(id.to_owned()); }
        }
        let mut seen_raw_dirs: HashSet<&str> = HashSet::new();
        for sess in self.sessions {
            if !self.is_session_kept(sess) { continue; }
            if !kept_ids.contains(sess.id.as_str()) { kept_ids.insert(sess.id.clone()); }
            if let Some(dirs) = keep_dirs.as_deref_mut() && seen_raw_dirs.insert(sess.directory.as_str()) {
                let d = crate::review::dir_key(&sess.directory);
                if !d.is_empty() { dirs.insert(d); }
            }
        }
    }
}

pub(super) fn collect_active_candidates(s: &App) -> HashSet<String> {
    let mut out = HashSet::new();
    if let Some(r) = s.kernel.slots.try_untracked(&crate::review::REVIEW) { out.extend(r.sessions.keys().cloned()); }
    if let Some(f) = s.kernel.slots.try_untracked(&files::FILES) {
        for id in f.sessions.keys() { if !out.contains(id) { out.insert(id.clone()); } }
    }
    crate::plugin_host::PluginHostFeature::collect_cache_session_ids(s, &mut out);
    out
}

pub(super) fn collect_all_kept(s: &mut App, keys: &[ServerKey], need_dirs: bool) -> (HashSet<String>, HashSet<String>) {
    let (mut kept_ids, mut keep_dirs) = (HashSet::new(), HashSet::new());
    for key in keys {
        let _ = crate::servers::runtime::with_server_no_snap(s, key, |s| {
            let srv = crate::servers::runtime::active(s).clone();
            let other = windows::other_windows_shown(&Tracked::untracked(&s.window).id, &srv);
            let keep = ServerKeep::new(
                &srv, Tracked::untracked(&s.tabs), Tracked::untracked(&s.route),
                Tracked::untracked(&s.opening).as_ref(), Tracked::untracked(&s.running), &other,
                Tracked::untracked(&s.queue.starts), &s.sessions,
                s.kernel.slots.try_untracked(&crate::session_catalog::CATALOG),
            );
            keep.extend_all(&mut kept_ids, need_dirs.then_some(&mut keep_dirs));
        });
    }
    (kept_ids, keep_dirs)
}

pub(super) fn stale_slot_keys(s: &App, kept: &HashSet<String>) -> (Vec<String>, Vec<String>) {
    let review_gone = s.kernel.slots.try_untracked(&crate::review::REVIEW)
        .map_or_else(Vec::new, |r| r.sessions.keys().filter(|id| !kept.contains(*id)).cloned().collect());
    let files_gone = s.kernel.slots.try_untracked(&files::FILES)
        .map_or_else(Vec::new, |f| f.sessions.keys().filter(|id| !kept.contains(*id)).cloned().collect());
    (review_gone, files_gone)
}

/// Active 30 s sweeps before running a periodic `retain_global_user_messages` pass even when no
/// transcript key disappeared (120 s), reclaiming `USER_FILES` left behind by LRU-evicted hover
/// prefetches or message trims.
const PERIODIC_USER_RETAIN_SWEEPS: u8 = 4;

/// Prunes process-global user-message metadata (`USER_FILES`, creation times, mentions, comments,
/// inbox payloads) to IDs still referenced by active/parked transcripts, cached/bridge pages across
/// all windows, other server peers, and active inboxes.
pub(super) fn retain_global_user_messages(s: &App) {
    let active_server = crate::servers::runtime::active(s).clone();
    let cached = Tracked::untracked(&s.pages).user_message_ids();
    let parked = crate::servers::runtime::parked_user_message_ids(s);
    let other_cached = windows::other_windows_cached_user_messages(&Tracked::untracked(&s.window).id);
    let other_peer_msgs = crate::servers::runtime::other_peer_user_message_ids(&active_server);
    let inboxes = Tracked::untracked(&s.inboxes);
    let inbox_ids: Vec<&str> = inboxes.values().flat_map(|i| i.items.iter().map(|it| it.id.as_str())).collect();
    let messages: HashSet<&str> = Tracked::untracked(&s.transcripts)
        .values()
        .flat_map(|t| t.messages.iter())
        .filter_map(|m| match m {
            opencode_kit::model::Message::User { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .chain(cached.iter().map(String::as_str))
        .chain(parked.iter().map(String::as_str))
        .chain(other_cached.iter().map(String::as_str))
        .chain(other_peer_msgs.iter().map(String::as_str))
        .chain(inbox_ids)
        .collect();
    opencode_kit::model::retain_user_messages(&|id| messages.contains(id));
}

/// Deterministic 64-bit FNV-1a fingerprint for one `(server, session_id)` resident transcript key.
pub(super) fn hash_transcript_key(srv: &ServerKey, id: &str) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0100_0000_01b3;
    let mix = |mut h: u64, bytes: &[u8]| {
        for &b in bytes {
            h = (h ^ u64::from(b)).wrapping_mul(PRIME);
        }
        h
    };
    let h = mix(OFFSET, srv.as_str().as_bytes());
    mix((h ^ 0xff).wrapping_mul(PRIME), id.as_bytes())
}

/// Explicit state machine deciding when `retain_global_user_messages` runs during active 30 s
/// sweeps so `USER_FILES` (`Arc<[Attachment]>`, up to 20 MiB each) orphaned by `tab_hibernate`
/// (which skips global retention to avoid racing page workers) are reclaimed promptly without
/// per-sweep allocation churn or racing active foreground/history page loads.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum UserRetainState {
    #[default]
    Unprimed,
    /// Retained against `seen` (sorted deduplicated `(server, session_id)` hashes).
    Clean { seen: Vec<u64>, quiet_sweeps: u8 },
    /// A transcript disappeared or a periodic pass came due while unsafe; retry when safe.
    Pending { seen: Vec<u64> },
}

pub(super) enum UserRetainEvent {
    Sweep { current: Vec<u64>, removed_any: bool, full_rest: bool, safe: bool },
    /// `on_tab_closed` already ran `retain_global_user_messages` after dropping `dropped`.
    ExternalRetained { dropped: Vec<u64> },
}

pub(super) fn step_user_retain(state: &mut UserRetainState, event: UserRetainEvent) -> bool {
    match event {
        UserRetainEvent::ExternalRetained { dropped } => {
            let mut seen = match std::mem::take(state) {
                UserRetainState::Unprimed => return false,
                UserRetainState::Clean { seen, .. } | UserRetainState::Pending { seen } => seen,
            };
            seen.retain(|h| !dropped.contains(h));
            *state = UserRetainState::Clean { seen, quiet_sweeps: 0 };
            false
        }
        UserRetainEvent::Sweep { mut current, removed_any, full_rest, safe } => {
            current.sort_unstable();
            current.dedup();
            let prev = std::mem::take(state);
            let due = if full_rest {
                true
            } else {
                match &prev {
                    UserRetainState::Unprimed | UserRetainState::Pending { .. } => true,
                    UserRetainState::Clean { seen, quiet_sweeps } => {
                        removed_any
                            || seen.iter().any(|h| current.binary_search(h).is_err())
                            || quiet_sweeps.saturating_add(1) >= PERIODIC_USER_RETAIN_SWEEPS
                    }
                }
            };
            if due {
                if safe {
                    *state = UserRetainState::Clean { seen: current, quiet_sweeps: 0 };
                    true
                } else {
                    *state = UserRetainState::Pending { seen: current };
                    false
                }
            } else {
                let next_quiet = match prev {
                    UserRetainState::Clean { quiet_sweeps, .. } => quiet_sweeps.saturating_add(1),
                    UserRetainState::Unprimed | UserRetainState::Pending { .. } => 0,
                };
                *state = UserRetainState::Clean { seen: current, quiet_sweeps: next_quiet };
                false
            }
        }
    }
}
