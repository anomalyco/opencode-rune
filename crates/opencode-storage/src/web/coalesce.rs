//! Write-behind coalescing buffers for the `wasm32` storage backend (`state`, `windows`,
//! `docs`, `previews`, `caches`) with per-key `QuotaExceededError` isolation so one oversized
//! key never blocks deletes or wedges `WriteBehind`.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use indexmap::IndexMap;
use rune_core::machine::Attempt;
use wasm_bindgen::JsValue;

use crate::cache::PostLoadGuard;
use crate::{Loaded, WindowFrame};
use crate::machine::draft_gc::DraftGcEvent;
use crate::machine::write_behind::{self as wb, WriteBehindEffect, WriteBehindEvent};

use super::idb::{BatchOutcome, Idb, QueuedIdb, classify_js_error, pack_tagged, write_batch_isolated};
use super::{FRAMES, Web, gc_event, later, lock_cache, now_ms};

pub(super) type StateKey = (String, String);
pub(super) type Value = Option<Arc<str>>;
pub(super) type StateValue = (Value, u64);
pub(super) type DocValue = (Value, u64);
pub(super) type TaggedValue = Option<(i64, Arc<[u8]>)>;

/// Coalescing delays on `wasm32`: `pagehide` and `visibilitychange` flush immediately.
pub(super) const STATE_MS: u64 = 2_000;
pub(super) const DOCS_MS: u64 = 3_000;
pub(super) const WINDOWS_MS: u64 = 2_000;
pub(super) const PREVIEWS_MS: u64 = 5_000;
pub(super) const CACHES_MS: u64 = 5_000;

pub(super) fn has_any_pending(web: &Web) -> bool {
    wb::has_pending(&web.state)
        || wb::has_pending(&web.windows)
        || wb::has_pending(&web.docs)
        || wb::has_pending(&web.previews)
        || wb::has_pending(&web.caches)
}

pub(super) fn flush_all(web: &Rc<RefCell<Web>>) -> usize {
    let mut rows = 0;
    rows += state_event(web, WriteBehindEvent::FlushRequested);
    rows += windows_event(web, WriteBehindEvent::FlushRequested);
    rows += docs_event(web, WriteBehindEvent::FlushRequested);
    rows += previews_event(web, WriteBehindEvent::FlushRequested);
    rows += caches_event(web, WriteBehindEvent::FlushRequested);
    rows
}

/// Flushes queued documents before a Tier-0 `OutboxOp::Put` and drops `clear_keys` from the
/// document buffer so a cleared draft can never be resurrected by a later write-behind retry.
pub(super) fn flush_docs_for_outbox(web: &Rc<RefCell<Web>>, clear_keys: &[(String, u64)]) {
    if !clear_keys.is_empty() {
        let drop_set: HashSet<String> = clear_keys.iter().map(|(k, _)| k.clone()).collect();
        let _ = docs_event(web, WriteBehindEvent::Drop(Box::new(move |k, _| drop_set.contains(k))));
    }
    let _ = docs_event(web, WriteBehindEvent::FlushRequested);
}

/// Closes IndexedDB-backed write-behind buffers when IDB permanently fails or closes so retry
/// timers never spin in Private Browsing.
pub(super) fn close_idb_buffers(web: &Rc<RefCell<Web>>) {
    let _ = docs_event(web, WriteBehindEvent::CloseRequested);
    let _ = previews_event(web, WriteBehindEvent::CloseRequested);
    let _ = caches_event(web, WriteBehindEvent::CloseRequested);
}

fn rehydrate_keys(c: &mut crate::cache::Cache, ls: &web_sys::Storage, name: &str, keys: Vec<String>) {
    let (mut found, mut absent) = (BTreeMap::new(), Vec::new());
    for key in keys {
        match ls.get_item(&[name, ":", key.as_str()].concat()) {
            Ok(Some(v)) => { found.insert(key, Arc::<str>::from(v)); }
            Ok(None) => absent.push(key),
            Err(_) => {}
        }
    }
    c.rehydrate_web(name, found, &absent);
}

pub(super) fn load_state(web: &Rc<RefCell<Web>>, names: Vec<String>, done: Option<Loaded>) {
    let (ls, cache) = {
        let w = web.borrow();
        (w.ls.clone(), w.cache.clone())
    };
    let has_done = done.is_some();
    let mut pinned = Vec::new();
    {
        let mut c = lock_cache(&cache);
        for name in names {
            c.loading_state.remove(&name);
            let keys = c.evicted_state_keys(&name);
            if keys.is_empty() {
                if has_done && crate::is_lazy_plugin_namespace(&name) {
                    c.pin_state_load(&name, PostLoadGuard::None);
                    pinned.push(name);
                }
                continue;
            }
            if let Some(ls) = &ls {
                rehydrate_keys(&mut c, ls, &name, keys);
                if crate::is_lazy_plugin_namespace(&name) {
                    c.pin_state_load(&name, PostLoadGuard::JustLoaded);
                    pinned.push(name);
                }
            }
        }
    }
    if let Some(done) = done {
        done();
    }
    if !pinned.is_empty() {
        let mut c = lock_cache(&cache);
        for name in &pinned {
            c.finish_state_load(name);
        }
    }
}

pub(super) fn ls_set_classified(web: &Rc<RefCell<Web>>, key: &str, value: Option<&str>) -> Result<(), (String, bool)> {
    let w = web.borrow();
    let Some(ls) = &w.ls else { return Ok(()) };
    value
        .map_or_else(|| ls.remove_item(key), |v| ls.set_item(key, v))
        .map_err(|e| classify_js_error(&e))
}

/// Steps the `localStorage` state buffer; isolates failing keys so deletes always land and a
/// single `QuotaExceededError` never wedges `WriteBehind`.
pub(super) fn state_event(web: &Rc<RefCell<Web>>, event: WriteBehindEvent<StateKey, StateValue>) -> usize {
    let effects: Vec<_> = {
        let mut w = web.borrow_mut();
        let Web { seq, state, .. } = &mut *w;
        wb::step(seq, state, event, STATE_MS).into_iter().collect()
    };
    let mut written = 0;
    for effect in effects {
        match effect {
            WriteBehindEffect::ArmTimer { attempt, delay_ms } => {
                let again = web.clone();
                later(delay_ms, move || { state_event(&again, WriteBehindEvent::TimerFired { attempt }); });
            }
            WriteBehindEffect::WriteBatch { attempt, batch } => {
                written += batch.len();
                let outcome = write_state_isolated(web, &batch);
                let next = match outcome {
                    LsOutcome::AllOk => {
                        crate::note_write(None);
                        WriteBehindEvent::WriteSucceeded { attempt }
                    }
                    LsOutcome::IsolatedQuota(msg) => {
                        crate::note_write(Some((msg, true)));
                        WriteBehindEvent::WriteSucceeded { attempt }
                    }
                    LsOutcome::Transient { error, succeeded } => {
                        crate::note_write(Some((error.clone(), false)));
                        if !succeeded.is_empty() {
                            let _ = state_event(web, WriteBehindEvent::Drop(Box::new(move |k, _| succeeded.contains(k))));
                        }
                        WriteBehindEvent::WriteFailed { attempt, error }
                    }
                };
                written += state_event(web, next);
            }
            WriteBehindEffect::ReportError(e) => {
                web_sys::console::warn_1(&format!("opencode-storage: state write failed, retrying: {e}").into());
            }
            WriteBehindEffect::CancelTimer | WriteBehindEffect::RejectClosed => {}
        }
    }
    written
}

enum LsOutcome<K> {
    AllOk,
    IsolatedQuota(String),
    Transient { error: String, succeeded: HashSet<K> },
}

fn write_state_isolated(web: &Rc<RefCell<Web>>, batch: &IndexMap<StateKey, StateValue>) -> LsOutcome<StateKey> {
    let mut entries: Vec<(&StateKey, &StateValue)> = batch.iter().collect();
    // Run deletes (`None`) first so freeing storage happens before `set_item` calls.
    entries.sort_by_key(|(_, (v, _))| u8::from(v.is_some()));
    let mut succeeded = HashSet::new();
    let mut quota_err: Option<String> = None;
    let mut transient_err: Option<String> = None;
    let cache = web.borrow().cache.clone();
    for (k @ (name, key), (value, seq)) in entries {
        let ls_key = [name.as_str(), ":", key.as_str()].concat();
        match ls_set_classified(web, &ls_key, value.as_deref()) {
            Ok(()) => {
                if *seq > 0 {
                    lock_cache(&cache).clear_state_dirty(name, key, *seq);
                }
                succeeded.insert(k.clone());
            }
            Err((msg, true)) => {
                web_sys::console::warn_1(&format!("opencode-storage: skipping {ls_key} after quota error: {msg}").into());
                if quota_err.is_none() {
                    quota_err = Some(msg);
                }
            }
            Err((msg, false)) => {
                if transient_err.is_none() {
                    transient_err = Some(msg);
                }
            }
        }
    }
    if let Some(error) = transient_err {
        LsOutcome::Transient { error, succeeded }
    } else if let Some(msg) = quota_err {
        LsOutcome::IsolatedQuota(msg)
    } else {
        LsOutcome::AllOk
    }
}

/// Steps the coalesced window-frame buffer (`WINDOWS_MS = 2_000`).
pub(super) fn windows_event(web: &Rc<RefCell<Web>>, event: WriteBehindEvent<String, Option<WindowFrame>>) -> usize {
    let effects: Vec<_> = {
        let mut w = web.borrow_mut();
        let Web { seq, windows, .. } = &mut *w;
        wb::step(seq, windows, event, WINDOWS_MS).into_iter().collect()
    };
    let mut written = 0;
    for effect in effects {
        match effect {
            WriteBehindEffect::ArmTimer { attempt, delay_ms } => {
                let again = web.clone();
                later(delay_ms, move || { windows_event(&again, WriteBehindEvent::TimerFired { attempt }); });
            }
            WriteBehindEffect::WriteBatch { attempt, batch } => {
                written += batch.len();
                let mut entries: Vec<(&String, &Option<WindowFrame>)> = batch.iter().collect();
                entries.sort_by_key(|(_, f)| u8::from(f.is_some()));
                let mut succeeded = HashSet::new();
                let mut quota_err: Option<String> = None;
                let mut transient_err: Option<String> = None;
                for (id, frame) in entries {
                    let ls_key = [FRAMES, ":", id.as_str()].concat();
                    let json = frame.map(|f| f.to_json().to_string());
                    match ls_set_classified(web, &ls_key, json.as_deref()) {
                        Ok(()) => { succeeded.insert(id.clone()); }
                        Err((msg, true)) => {
                            web_sys::console::warn_1(&format!("opencode-storage: skipping {ls_key} after quota error: {msg}").into());
                            if quota_err.is_none() { quota_err = Some(msg); }
                        }
                        Err((msg, false)) => {
                            if transient_err.is_none() { transient_err = Some(msg); }
                        }
                    }
                }
                let next = if let Some(error) = transient_err {
                    crate::note_write(Some((error.clone(), false)));
                    if !succeeded.is_empty() {
                        let _ = windows_event(web, WriteBehindEvent::Drop(Box::new(move |k, _| succeeded.contains(k))));
                    }
                    WriteBehindEvent::WriteFailed { attempt, error }
                } else if let Some(msg) = quota_err {
                    crate::note_write(Some((msg, true)));
                    WriteBehindEvent::WriteSucceeded { attempt }
                } else {
                    crate::note_write(None);
                    WriteBehindEvent::WriteSucceeded { attempt }
                };
                written += windows_event(web, next);
            }
            WriteBehindEffect::ReportError(e) => {
                web_sys::console::warn_1(&format!("opencode-storage: window write failed, retrying: {e}").into());
            }
            WriteBehindEffect::CancelTimer | WriteBehindEffect::RejectClosed => {}
        }
    }
    written
}

/// Steps the coalesced IndexedDB document buffer (`DOCS_MS = 3_000`).
pub(super) fn docs_event(web: &Rc<RefCell<Web>>, event: WriteBehindEvent<String, DocValue>) -> usize {
    let effects: Vec<_> = {
        let mut w = web.borrow_mut();
        let Web { seq, docs, .. } = &mut *w;
        wb::step(seq, docs, event, DOCS_MS).into_iter().collect()
    };
    let mut written = 0;
    for effect in effects {
        match effect {
            WriteBehindEffect::ArmTimer { attempt, delay_ms } => {
                let again = web.clone();
                later(delay_ms, move || { docs_event(&again, WriteBehindEvent::TimerFired { attempt }); });
            }
            WriteBehindEffect::WriteBatch { attempt, batch } => {
                written += batch.len();
                write_docs_batch(web, attempt, batch);
            }
            WriteBehindEffect::ReportError(e) => {
                web_sys::console::warn_1(&format!("opencode-storage: document write failed, retrying: {e}").into());
            }
            WriteBehindEffect::CancelTimer | WriteBehindEffect::RejectClosed => {}
        }
    }
    written
}

pub(super) fn write_docs_batch(web: &Rc<RefCell<Web>>, attempt: Attempt, batch: IndexMap<String, DocValue>) {
    {
        let mut w = web.borrow_mut();
        match &mut w.idb {
            Idb::Opening(q) => {
                q.push(QueuedIdb::Docs(attempt, batch));
                return;
            }
            Idb::Failed | Idb::Closing => {
                drop(w);
                let _ = docs_event(web, WriteBehindEvent::WriteSucceeded { attempt });
                return;
            }
            Idb::Open(_) => {}
        }
    }
    let seqs: Vec<(String, u64)> = batch.iter().filter(|(_, (_, seq))| *seq > 0).map(|(k, (_, seq))| (k.clone(), *seq)).collect();
    let entries: Vec<(String, Option<JsValue>)> = batch
        .into_iter()
        .map(|(k, (v, _))| (k, v.map(|s| JsValue::from_str(&s))))
        .collect();
    let done_web = web.clone();
    write_batch_isolated(web, "documents", entries, move |outcome| {
        let cache = done_web.borrow().cache.clone();
        match outcome {
            BatchOutcome::Committed => {
                let mut g = lock_cache(&cache);
                for (k, seq) in &seqs {
                    g.clear_doc_dirty(k, *seq);
                }
                drop(g);
                gc_event(&done_web, DraftGcEvent::DocumentsWritten { at_ms: now_ms() });
                let _ = docs_event(&done_web, WriteBehindEvent::WriteSucceeded { attempt });
            }
            BatchOutcome::IsolatedQuota { committed } => {
                let mut g = lock_cache(&cache);
                for (k, seq) in &seqs {
                    if committed.contains(k) {
                        g.clear_doc_dirty(k, *seq);
                    }
                }
                drop(g);
                if !committed.is_empty() {
                    gc_event(&done_web, DraftGcEvent::DocumentsWritten { at_ms: now_ms() });
                }
                let _ = docs_event(&done_web, WriteBehindEvent::WriteSucceeded { attempt });
            }
            BatchOutcome::Failed(error) => {
                let _ = docs_event(&done_web, WriteBehindEvent::WriteFailed { attempt, error });
            }
        }
    });
}

/// Steps the coalesced IndexedDB preview buffer (`PREVIEWS_MS = 5_000`).
pub(super) fn previews_event(web: &Rc<RefCell<Web>>, event: WriteBehindEvent<String, TaggedValue>) -> usize {
    let effects: Vec<_> = {
        let mut w = web.borrow_mut();
        let Web { seq, previews, .. } = &mut *w;
        wb::step(seq, previews, event, PREVIEWS_MS).into_iter().collect()
    };
    let mut written = 0;
    for effect in effects {
        match effect {
            WriteBehindEffect::ArmTimer { attempt, delay_ms } => {
                let again = web.clone();
                later(delay_ms, move || { previews_event(&again, WriteBehindEvent::TimerFired { attempt }); });
            }
            WriteBehindEffect::WriteBatch { attempt, batch } => {
                written += batch.len();
                write_previews_batch(web, attempt, batch);
            }
            WriteBehindEffect::ReportError(e) => {
                web_sys::console::warn_1(&format!("opencode-storage: preview write failed, retrying: {e}").into());
            }
            WriteBehindEffect::CancelTimer | WriteBehindEffect::RejectClosed => {}
        }
    }
    written
}

pub(super) fn write_previews_batch(web: &Rc<RefCell<Web>>, attempt: Attempt, batch: IndexMap<String, TaggedValue>) {
    {
        let mut w = web.borrow_mut();
        match &mut w.idb {
            Idb::Opening(q) => {
                q.push(QueuedIdb::Previews(attempt, batch));
                return;
            }
            Idb::Failed | Idb::Closing => {
                drop(w);
                let _ = previews_event(web, WriteBehindEvent::WriteSucceeded { attempt });
                return;
            }
            Idb::Open(_) => {}
        }
    }
    let entries: Vec<(String, Option<JsValue>)> = batch
        .into_iter()
        .map(|(k, v)| (k, v.map(|(at, data)| pack_tagged(at, &data))))
        .collect();
    let done_web = web.clone();
    write_batch_isolated(web, "previews", entries, move |outcome| {
        let ev = match outcome {
            BatchOutcome::Committed | BatchOutcome::IsolatedQuota { .. } => WriteBehindEvent::WriteSucceeded { attempt },
            BatchOutcome::Failed(error) => WriteBehindEvent::WriteFailed { attempt, error },
        };
        let _ = previews_event(&done_web, ev);
    });
}

/// Steps the coalesced IndexedDB cache buffer (`CACHES_MS = 5_000`).
pub(super) fn caches_event(web: &Rc<RefCell<Web>>, event: WriteBehindEvent<String, TaggedValue>) -> usize {
    let effects: Vec<_> = {
        let mut w = web.borrow_mut();
        let Web { seq, caches, .. } = &mut *w;
        wb::step(seq, caches, event, CACHES_MS).into_iter().collect()
    };
    let mut written = 0;
    for effect in effects {
        match effect {
            WriteBehindEffect::ArmTimer { attempt, delay_ms } => {
                let again = web.clone();
                later(delay_ms, move || { caches_event(&again, WriteBehindEvent::TimerFired { attempt }); });
            }
            WriteBehindEffect::WriteBatch { attempt, batch } => {
                written += batch.len();
                write_caches_batch(web, attempt, batch);
            }
            WriteBehindEffect::ReportError(e) => {
                web_sys::console::warn_1(&format!("opencode-storage: cache write failed, retrying: {e}").into());
            }
            WriteBehindEffect::CancelTimer | WriteBehindEffect::RejectClosed => {}
        }
    }
    written
}

pub(super) fn write_caches_batch(web: &Rc<RefCell<Web>>, attempt: Attempt, batch: IndexMap<String, TaggedValue>) {
    {
        let mut w = web.borrow_mut();
        match &mut w.idb {
            Idb::Opening(q) => {
                q.push(QueuedIdb::Caches(attempt, batch));
                return;
            }
            Idb::Failed | Idb::Closing => {
                drop(w);
                let _ = caches_event(web, WriteBehindEvent::WriteSucceeded { attempt });
                return;
            }
            Idb::Open(_) => {}
        }
    }
    let entries: Vec<(String, Option<JsValue>)> = batch
        .into_iter()
        .map(|(k, v)| (k, v.map(|(ver, data)| pack_tagged(ver, &data))))
        .collect();
    let done_web = web.clone();
    write_batch_isolated(web, "caches", entries, move |outcome| {
        let ev = match outcome {
            BatchOutcome::Committed | BatchOutcome::IsolatedQuota { .. } => WriteBehindEvent::WriteSucceeded { attempt },
            BatchOutcome::Failed(error) => WriteBehindEvent::WriteFailed { attempt, error },
        };
        let _ = caches_event(&done_web, ev);
    });
}
