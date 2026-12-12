//! Cross-window synchronization of plugin enable/disable and trust transitions.
//!
//! When a user toggles a plugin or grants/defers/invalidates third-party trust in one window
//! (for example the popped-out `Kind::Settings` window), every other live window updates its
//! `disabled`/`trusted` tables and steps its own `window_half` VM cleanly so no sibling window
//! keeps zombie VMs or stale UI surfaces and newly enabled/trusted plugins activate immediately.

#[cfg(target_arch = "wasm32")]
mod imp {
    use rune::Tx;

    use crate::App;

    #[inline]
    pub(crate) fn poll_window(_app: &mut App, _tx: &mut Tx) -> bool {
        false
    }

    #[inline]
    pub(crate) fn broadcast_disable(_sender: &App, _id: &str, _revoke_trust: bool) {}

    #[inline]
    pub(crate) fn broadcast_enable(_sender: &App, _id: &str) {}

    #[inline]
    pub(crate) fn broadcast_trust_granted(_sender: &App, _id: &str, _hash: String, _durable: bool) {}

    #[inline]
    pub(crate) fn broadcast_trust_deferred(_sender: &App, _id: &str) {}

    #[inline]
    pub(crate) fn broadcast_trust_invalidated(_sender: &App, _id: &str, _hash: String) {}
}

#[cfg(not(target_arch = "wasm32"))]
mod imp {
    use std::cell::RefCell;

    use rune::{AppHandle, Tx};

    use super::super::drive;
    use super::super::super::trust::step_trust_local;
    use super::super::super::{boot, dormant, poll_state, sources};
    use crate::App;
    use crate::plugin_host::{Life, LifeEvent, Tier, Trust, TrustEvent, bump};

    /// Bounded per-plugin latest-transition log for windows that open or register mid-broadcast.
    const MAX_LOG_ENTRIES: usize = 128;

    #[derive(Clone, Debug)]
    enum SyncEvent {
        Disable { id: String, revoke_trust: bool },
        Enable { id: String },
        TrustGranted { id: String, hash: String, durable: bool },
        TrustDeferred { id: String },
        TrustInvalidated { id: String, hash: String },
    }

    impl SyncEvent {
        fn plugin_id(&self) -> &str {
            match self {
                Self::Disable { id, .. }
                | Self::Enable { id }
                | Self::TrustGranted { id, .. }
                | Self::TrustDeferred { id }
                | Self::TrustInvalidated { id, .. } => id.as_str(),
            }
        }
    }

    struct LiveWindow {
        id: String,
        handle: AppHandle<App>,
        seen_seq: u64,
    }

    #[derive(Default)]
    struct SyncState {
        seq: u64,
        entries: Vec<(u64, SyncEvent)>,
        windows: Vec<LiveWindow>,
    }

    thread_local! {
        static SYNC: RefCell<SyncState> = RefCell::new(SyncState::default());
    }

    /// Removes a closing window from cross-window plugin sync targets.
    pub(crate) fn unregister(window_id: &str) {
        if window_id.is_empty() {
            return;
        }
        SYNC.with_borrow_mut(|state| {
            state.windows.retain(|w| w.id != window_id);
        });
    }

    /// Ensures this window is registered for cross-window plugin broadcasts and applies any
    /// transitions recorded before its `AppHandle` was registered.
    pub(crate) fn poll_window(app: &mut App, tx: &mut Tx) -> bool {
        let win_id = app.window.id.as_str();
        if win_id.is_empty() {
            return false;
        }
        let pending: Option<Vec<SyncEvent>> = SYNC.with_borrow_mut(|state| {
            let idx = match state.windows.iter().position(|w| w.id == win_id) {
                Some(idx) => idx,
                None => {
                    let handle = app.app_handle()?;
                    state.windows.push(LiveWindow {
                        id: win_id.to_owned(),
                        handle,
                        seen_seq: 0,
                    });
                    state.windows.len() - 1
                }
            };
            let seen = state.windows[idx].seen_seq;
            if seen >= state.seq {
                return None;
            }
            let target_seq = state.seq;
            let events: Vec<SyncEvent> = state
                .entries
                .iter()
                .filter(|(s, _)| *s > seen)
                .map(|(_, e)| e.clone())
                .collect();
            state.windows[idx].seen_seq = target_seq;
            (!events.is_empty()).then_some(events)
        });
        let Some(events) = pending else {
            return false;
        };
        let mut changed = false;
        for event in &events {
            changed |= apply_event(app, event, tx);
        }
        changed
    }

    pub(crate) fn broadcast_disable(sender: &App, id: &str, revoke_trust: bool) {
        broadcast(sender, SyncEvent::Disable { id: id.to_owned(), revoke_trust });
    }

    pub(crate) fn broadcast_enable(sender: &App, id: &str) {
        broadcast(sender, SyncEvent::Enable { id: id.to_owned() });
    }

    pub(crate) fn broadcast_trust_granted(sender: &App, id: &str, hash: String, durable: bool) {
        broadcast(sender, SyncEvent::TrustGranted { id: id.to_owned(), hash, durable });
    }

    pub(crate) fn broadcast_trust_deferred(sender: &App, id: &str) {
        broadcast(sender, SyncEvent::TrustDeferred { id: id.to_owned() });
    }

    pub(crate) fn broadcast_trust_invalidated(sender: &App, id: &str, hash: String) {
        broadcast(sender, SyncEvent::TrustInvalidated { id: id.to_owned(), hash });
    }

    fn broadcast(sender: &App, event: SyncEvent) {
        let sender_id = sender.window.id.as_str();
        let (seq, targets): (u64, Vec<(String, AppHandle<App>)>) = SYNC.with_borrow_mut(|state| {
            state.seq = state.seq.wrapping_add(1);
            let seq = state.seq;
            state.entries.retain(|(_, e)| e.plugin_id() != event.plugin_id());
            state.entries.push((seq, event.clone()));
            if state.entries.len() > MAX_LOG_ENTRIES {
                let drop_n = state.entries.len() - MAX_LOG_ENTRIES;
                state.entries.drain(..drop_n);
            }
            if !sender_id.is_empty() {
                if let Some(w) = state.windows.iter_mut().find(|w| w.id == sender_id) {
                    w.seen_seq = seq;
                } else if let Some(handle) = sender.app_handle() {
                    state.windows.push(LiveWindow {
                        id: sender_id.to_owned(),
                        handle,
                        seen_seq: seq,
                    });
                }
            }
            let targets = state
                .windows
                .iter()
                .filter(|w| w.id != sender_id)
                .map(|w| (w.id.clone(), w.handle.clone()))
                .collect();
            (seq, targets)
        });
        // Dispatch with `SYNC` unborrowed so synchronous or queued `update_if` calls cannot
        // re-entrantly borrow `SYNC` or deadlock across sibling windows.
        for (win_id, handle) in targets {
            let event = event.clone();
            handle.update_if(move |other, tx| {
                if is_seen(&win_id, seq) {
                    return false;
                }
                mark_seen(&win_id, seq);
                apply_event(other, &event, tx)
            });
        }
        // Bump global plugin epoch and wake all windows so any live sibling not yet registered in
        // `SYNC.windows` wakes out of quiescence and catches up on its next `lifecycle::poll`.
        bump();
        crate::windows::wake_all_windows();
    }

    fn is_seen(win_id: &str, seq: u64) -> bool {
        SYNC.with_borrow(|state| {
            state.windows.iter().find(|w| w.id == win_id).is_some_and(|w| w.seen_seq >= seq)
        })
    }

    fn mark_seen(win_id: &str, seq: u64) {
        SYNC.with_borrow_mut(|state| {
            if let Some(w) = state.windows.iter_mut().find(|w| w.id == win_id) {
                w.seen_seq = w.seen_seq.max(seq);
            }
        });
    }

    fn trust_hash(trust: &Trust) -> Option<&str> {
        match trust {
            Trust::NotNeeded => None,
            Trust::Unknown { hash }
            | Trust::Deferred { hash }
            | Trust::Granting { hash }
            | Trust::Granted { hash }
            | Trust::GrantedThisRun { hash } => Some(hash.as_str()),
        }
    }

    fn start_or_doze_enabled(other: &mut App, idx: usize) {
        if other.window.is_settings() {
            let (id, hash) = {
                let p = &other.plugins.list[idx];
                let hash = (p.tier == Tier::Bundled)
                    .then(|| sources::files_hash(&p.manifest.id, &p.origin, p.tier))
                    .flatten();
                (p.manifest.id.clone(), hash)
            };
            if let Some(record) = hash.and_then(|h| other.plugins.dormant.record(&id, &h)) {
                other.plugins.list[idx].life = Life::Discovered;
                dormant::doze(other, idx, record, false);
                return;
            }
        }
        drive(other, idx, LifeEvent::Load);
    }

    fn apply_event(other: &mut App, event: &SyncEvent, tx: &mut Tx) -> bool {
        let changed = match event {
            SyncEvent::Disable { id, revoke_trust } => {
                let mut changed = other.plugins.disabled.insert(id.clone());
                if *revoke_trust {
                    changed |= other.plugins.trusted.remove(id.as_str()).is_some();
                }
                if let Some(idx) = other.plugins.find(id) {
                    dormant::forget(other, id);
                    if !matches!(other.plugins.list[idx].life, Life::Disabled | Life::Refused(_)) {
                        if matches!(other.plugins.list[idx].life, Life::Loading) {
                            other.plugins.list[idx].life = Life::Disabled;
                            crate::plugin_host::contrib::bump();
                            bump();
                            poll_state::mark_dirty(other);
                        } else {
                            drive(other, idx, LifeEvent::Disable);
                        }
                        changed = true;
                    }
                    if *revoke_trust {
                        step_trust_local(other, idx, TrustEvent::Revoke);
                    }
                }
                changed
            }
            SyncEvent::Enable { id } => {
                let mut changed = other.plugins.disabled.remove(id.as_str());
                if other.plugins.find(id).is_none() {
                    changed |= boot::adopt_later_id(other, id);
                }
                if let Some(idx) = other.plugins.find(id) {
                    let p = &other.plugins.list[idx];
                    if p.trust.allows()
                        && matches!(p.life, Life::Disabled | Life::AwaitingTrust | Life::Discovered)
                    {
                        start_or_doze_enabled(other, idx);
                        changed = true;
                    }
                }
                changed
            }
            SyncEvent::TrustGranted { id, hash, durable } => {
                let mut changed = other.plugins.disabled.remove(id.as_str());
                if other.plugins.trusted.get(id).map(String::as_str) != Some(hash.as_str()) {
                    other.plugins.trusted.insert(id.clone(), hash.clone());
                    changed = true;
                }
                if other.plugins.find(id).is_none() {
                    changed |= boot::adopt_later_id(other, id);
                }
                if let Some(idx) = other.plugins.find(id)
                    && trust_hash(&other.plugins.list[idx].trust) == Some(hash.as_str())
                {
                    let next_trust = if *durable {
                        Trust::Granted { hash: hash.clone() }
                    } else {
                        Trust::GrantedThisRun { hash: hash.clone() }
                    };
                    if other.plugins.list[idx].trust != next_trust {
                        other.plugins.list[idx].trust = next_trust;
                        changed = true;
                    }
                    if matches!(
                        other.plugins.list[idx].life,
                        Life::AwaitingTrust | Life::Disabled | Life::Discovered
                    ) {
                        start_or_doze_enabled(other, idx);
                        changed = true;
                    }
                }
                changed
            }
            SyncEvent::TrustDeferred { id } => {
                if let Some(idx) = other.plugins.find(id)
                    && matches!(other.plugins.list[idx].trust, Trust::Unknown { .. })
                {
                    step_trust_local(other, idx, TrustEvent::Later);
                    true
                } else {
                    false
                }
            }
            SyncEvent::TrustInvalidated { id, hash } => {
                let mut changed = false;
                if let Some(idx) = other.plugins.find(id)
                    && other.plugins.list[idx].tier.needs_trust()
                {
                    step_trust_local(other, idx, TrustEvent::FilesChanged(hash.clone()));
                    if !other.plugins.list[idx].trust.allows() {
                        dormant::forget(other, id);
                        if !matches!(other.plugins.list[idx].life, Life::AwaitingTrust | Life::Refused(_)) {
                            drive(other, idx, LifeEvent::NeedTrust);
                            changed = true;
                        }
                    }
                }
                changed
            }
        };
        if changed {
            rune::Tracked::touch(&other.plugins);
            tx.instant();
        }
        changed
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use imp::unregister;
pub(crate) use imp::{
    broadcast_disable, broadcast_enable, broadcast_trust_deferred, broadcast_trust_granted,
    broadcast_trust_invalidated, poll_window,
};
