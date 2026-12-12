//! IndexedDB connection lifecycle, isolated batch writes, and single-transaction atomic `DraftGc`
//! collection for the `wasm32` storage backend.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use indexmap::IndexMap;
use rune_core::machine::Attempt;
use serde_json::Value;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use web_sys::{IdbDatabase, IdbKeyRange, IdbObjectStore, IdbRequest, IdbTransaction, IdbTransactionMode};

use crate::cache::{Doc, DocsIndex};
use crate::machine::draft_gc::{BLOB_GRACE_MS, DraftGcEvent};
use crate::machine::write_behind as wb;
use crate::{Cmd, Done, Loaded, StorageError};

use super::coalesce::{DocValue, close_idb_buffers, write_caches_batch, write_docs_batch, write_previews_batch};
use super::{Web, gc_event, idb_cmd, later, lock_cache, now_ms, offline};

const DB: &str = "opencode-rune-storage";
const STORES: [&str; 5] = ["documents", "blobs", "outbox", "previews", "caches"];
/// Prefix inside `"blobs"` for persisted `touched_at` metadata (never collides with 64-hex SHA-256 IDs).
const BLOB_META_PREFIX: &str = "meta:";
const BLOB_META_UPPER: &str = "meta;";

/// Operations queued while IndexedDB is opening, replayed in FIFO order once `Idb::Open`.
pub(super) enum QueuedIdb {
    Cmd(Cmd),
    Docs(Attempt, IndexMap<String, DocValue>),
    Previews(Attempt, IndexMap<String, Option<(i64, Arc<[u8]>)>>),
    Caches(Attempt, IndexMap<String, Option<(i64, Arc<[u8]>)>>),
}

/// Explicit IndexedDB connection lifecycle state machine.
pub(crate) enum Idb {
    Opening(Vec<QueuedIdb>),
    Open(IdbDatabase),
    /// Another tab requested a version upgrade (`onversionchange`); connection closed cleanly.
    Closing,
    /// Permanently unavailable (Private Browsing, open error, or unexpected `onclose`).
    Failed,
}

enum IdbEvent {
    Opened(IdbDatabase),
    OpenFailed,
    Blocked,
    VersionChange,
    Closed,
}

enum IdbEffect {
    None,
    ReplayOpen(Vec<QueuedIdb>),
    DrainOffline(Vec<QueuedIdb>),
    CloseDb(IdbDatabase),
    MarkUnavailable,
    WarnBlocked,
}

fn step_idb(state: &mut Idb, event: IdbEvent) -> IdbEffect {
    match (std::mem::replace(state, Idb::Failed), event) {
        (Idb::Opening(queued), IdbEvent::Opened(db)) => {
            *state = Idb::Open(db);
            IdbEffect::ReplayOpen(queued)
        }
        (Idb::Opening(queued), IdbEvent::OpenFailed) => {
            *state = Idb::Failed;
            IdbEffect::DrainOffline(queued)
        }
        (Idb::Opening(queued), IdbEvent::Blocked) => {
            *state = Idb::Opening(queued);
            IdbEffect::WarnBlocked
        }
        (Idb::Open(db), IdbEvent::VersionChange) => {
            *state = Idb::Closing;
            IdbEffect::CloseDb(db)
        }
        (Idb::Open(_), IdbEvent::Closed) | (Idb::Closing, IdbEvent::Closed) => {
            *state = Idb::Failed;
            IdbEffect::MarkUnavailable
        }
        (other, _) => {
            *state = other;
            IdbEffect::None
        }
    }
}

fn dispatch_idb(web: &Rc<RefCell<Web>>, event: IdbEvent) {
    let effect = step_idb(&mut web.borrow_mut().idb, event);
    match effect {
        IdbEffect::None => {}
        IdbEffect::WarnBlocked => {
            web_sys::console::warn_1(&"opencode-storage: IndexedDB open blocked by another tab".into());
        }
        IdbEffect::CloseDb(db) => {
            db.close();
            mark_docs_index_ready(web);
            close_idb_buffers(web);
        }
        IdbEffect::MarkUnavailable => {
            mark_docs_index_ready(web);
            close_idb_buffers(web);
        }
        IdbEffect::DrainOffline(queued) => {
            mark_docs_index_ready(web);
            close_idb_buffers(web);
            for item in queued {
                if let QueuedIdb::Cmd(cmd) = item {
                    offline(cmd);
                }
            }
        }
        IdbEffect::ReplayOpen(queued) => {
            attach_db_lifecycle(web);
            index_documents(web);
            for item in queued {
                match item {
                    QueuedIdb::Cmd(cmd) => idb_cmd(web, cmd),
                    QueuedIdb::Docs(attempt, batch) => write_docs_batch(web, attempt, batch),
                    QueuedIdb::Previews(attempt, batch) => write_previews_batch(web, attempt, batch),
                    QueuedIdb::Caches(attempt, batch) => write_caches_batch(web, attempt, batch),
                }
            }
        }
    }
}

fn mark_docs_index_ready(web: &Rc<RefCell<Web>>) {
    let cache = web.borrow().cache.clone();
    lock_cache(&cache).docs_index = DocsIndex::Ready;
}

fn attach_db_lifecycle(web: &Rc<RefCell<Web>>) {
    let db = {
        let w = web.borrow();
        let Idb::Open(db) = &w.idb else { return };
        db.clone()
    };
    let on_vc_web = web.clone();
    let on_vc = Closure::once_into_js(move || dispatch_idb(&on_vc_web, IdbEvent::VersionChange));
    db.set_onversionchange(Some(on_vc.unchecked_ref()));
    let on_close_web = web.clone();
    let on_close = Closure::once_into_js(move || dispatch_idb(&on_close_web, IdbEvent::Closed));
    db.set_onclose(Some(on_close.unchecked_ref()));
}

pub(super) fn open_idb(web: &Rc<RefCell<Web>>) {
    let opening = web_sys::window()
        .and_then(|w| w.indexed_db().ok().flatten())
        .and_then(|factory| factory.open_with_u32(DB, 1).ok());
    let Some(req) = opening else {
        dispatch_idb(web, IdbEvent::OpenFailed);
        return;
    };
    let upgrade = req.clone();
    let on_upgrade = Closure::once_into_js(move || {
        let Ok(db) = upgrade.result().and_then(|r| r.dyn_into::<IdbDatabase>()) else { return };
        for store in STORES {
            if !db.object_store_names().contains(store) {
                db.create_object_store(store).ok();
            }
        }
    });
    req.set_onupgradeneeded(Some(on_upgrade.unchecked_ref()));
    let blocked = web.clone();
    let on_blocked = Closure::once_into_js(move || dispatch_idb(&blocked, IdbEvent::Blocked));
    req.set_onblocked(Some(on_blocked.unchecked_ref()));
    let failed = web.clone();
    let on_error = Closure::once_into_js(move || dispatch_idb(&failed, IdbEvent::OpenFailed));
    req.set_onerror(Some(on_error.unchecked_ref()));
    let opened = web.clone();
    on_success(&req, move |result| match result.dyn_into::<IdbDatabase>() {
        Ok(db) => dispatch_idb(&opened, IdbEvent::Opened(db)),
        Err(_) => dispatch_idb(&opened, IdbEvent::OpenFailed),
    });
}

/// The document keys, so a lookup of one that isn't stored answers at once.
fn index_documents(web: &Rc<RefCell<Web>>) {
    let Some(store) = store(web, "documents", IdbTransactionMode::Readonly) else {
        mark_docs_index_ready(web);
        return;
    };
    let Ok(req) = store.get_all_keys() else {
        mark_docs_index_ready(web);
        return;
    };
    let cache = web.borrow().cache.clone();
    let fail_cache = cache.clone();
    let on_err = Closure::once_into_js(move || {
        lock_cache(&fail_cache).docs_index = DocsIndex::Ready;
    });
    req.set_onerror(Some(on_err.unchecked_ref()));
    on_success(&req, move |keys| {
        let mut c = lock_cache(&cache);
        for k in js_sys::Array::from(&keys).iter().filter_map(|k| k.as_string()) {
            c.docs.entry(k).or_insert(Doc::Stored);
        }
        c.docs_index = DocsIndex::Ready;
    });
}

pub(crate) fn on_success(req: &IdbRequest, f: impl FnOnce(JsValue) + 'static) {
    let target = req.clone();
    let callback = Closure::once_into_js(move || f(target.result().unwrap_or(JsValue::UNDEFINED)));
    req.set_onsuccess(Some(callback.unchecked_ref()));
}

pub(crate) fn bytes(v: &JsValue) -> Option<Vec<u8>> {
    v.dyn_ref::<js_sys::Uint8Array>().map(js_sys::Uint8Array::to_vec)
}

pub(super) fn pack_tagged(tag: i64, data: &[u8]) -> JsValue {
    let mut b = tag.to_le_bytes().to_vec();
    b.extend_from_slice(data);
    JsValue::from(js_sys::Uint8Array::from(&b[..]))
}

pub(super) fn unpack_tagged(v: &JsValue) -> Option<(i64, Vec<u8>)> {
    let b = bytes(v)?;
    if b.len() < 8 {
        return None;
    }
    Some((i64::from_le_bytes(b[..8].try_into().unwrap_or([0; 8])), b[8..].to_vec()))
}

pub(crate) fn transaction(web: &Rc<RefCell<Web>>, stores: &[&str], mode: IdbTransactionMode) -> Option<IdbTransaction> {
    let w = web.borrow();
    let Idb::Open(db) = &w.idb else { return None };
    let names: js_sys::Array = stores.iter().map(|s| JsValue::from_str(s)).collect();
    db.transaction_with_str_sequence_and_mode(&names, mode).ok()
}

pub(crate) fn store(web: &Rc<RefCell<Web>>, name: &str, mode: IdbTransactionMode) -> Option<IdbObjectStore> {
    let w = web.borrow();
    let Idb::Open(db) = &w.idb else { return None };
    db.transaction_with_str_and_mode(name, mode).ok()?.object_store(name).ok()
}

/// Inspects a JS error value (such as `localStorage` exception or `IdbTransaction.error`) and
/// returns `(message, is_quota_exceeded)`.
pub(super) fn classify_js_error(err: &JsValue) -> (String, bool) {
    let name = js_sys::Reflect::get(err, &JsValue::from_str("name"))
        .ok()
        .and_then(|v| v.as_string())
        .unwrap_or_default();
    let message = js_sys::Reflect::get(err, &JsValue::from_str("message"))
        .ok()
        .and_then(|v| v.as_string())
        .unwrap_or_default();
    let raw = if !name.is_empty() && !message.is_empty() {
        format!("{name}: {message}")
    } else if !name.is_empty() {
        name.clone()
    } else if !message.is_empty() {
        message
    } else {
        format!("{err:?}")
    };
    let lower = raw.to_ascii_lowercase();
    let is_quota = name == "QuotaExceededError"
        || name == "NS_ERROR_DOM_QUOTA_REACHED"
        || lower.contains("quotaexceeded")
        || lower.contains("quota_exceeded")
        || lower.contains("quota");
    (raw, is_quota)
}

fn tx_error(tx: &IdbTransaction, fallback: &str) -> (String, bool) {
    match js_sys::Reflect::get(tx, &JsValue::from_str("error")) {
        Ok(err) if !err.is_null() && !err.is_undefined() => classify_js_error(&err),
        _ => (fallback.to_owned(), false),
    }
}

pub(crate) fn blob_meta_key(id: &str) -> String {
    [BLOB_META_PREFIX, id].concat()
}

/// Atomically stores a binary blob and its persisted `touched_at` metadata in one `"blobs"` tx.
pub(super) fn put_blob_with_meta(web: &Rc<RefCell<Web>>, id: &str, data: &[u8], now: i64) {
    let Some(tx) = transaction(web, &["blobs"], IdbTransactionMode::Readwrite) else { return };
    let Ok(blobs) = tx.object_store("blobs") else { return };
    blobs.put_with_key(&js_sys::Uint8Array::from(data).into(), &JsValue::from_str(id)).ok();
    blobs.put_with_key(&JsValue::from_f64(now as f64), &JsValue::from_str(&blob_meta_key(id))).ok();
}

/// Outcome of an isolated IndexedDB batch write.
pub(super) enum BatchOutcome {
    /// Every key in the batch committed.
    Committed,
    /// Quota error isolated: `committed` keys landed (including deletes), oversized key(s) skipped.
    IsolatedQuota { committed: HashSet<String> },
    /// Non-quota transient failure: caller may retry via `WriteBehind`.
    Failed(String),
}

/// Writes `entries` to `store_name` in one `Readwrite` transaction (deletes first). On
/// `QuotaExceededError`, falls back to isolated per-key transactions so deletes and smaller keys
/// still commit and one oversized row never wedges `WriteBehind`.
pub(super) fn write_batch_isolated(
    web: &Rc<RefCell<Web>>,
    store_name: &'static str,
    mut entries: Vec<(String, Option<JsValue>)>,
    on_done: impl FnOnce(BatchOutcome) + 'static,
) {
    // Run deletes (`None`) before puts (`Some`) to reclaim space first.
    entries.sort_by_key(|(_, v)| u8::from(v.is_some()));
    let Some(tx) = transaction(web, &[store_name], IdbTransactionMode::Readwrite) else {
        on_done(BatchOutcome::Failed("IndexedDB is unavailable".into()));
        return;
    };
    let Ok(s) = tx.object_store(store_name) else {
        on_done(BatchOutcome::Failed("IndexedDB store unavailable".into()));
        return;
    };
    for (k, v) in &entries {
        let key = JsValue::from_str(k);
        let _ = match v {
            Some(val) => s.put_with_key(val, &key),
            None => s.delete(&key),
        };
    }
    let slot = Rc::new(RefCell::new(Some((entries, on_done))));
    let ok_slot = slot.clone();
    let on_complete = Closure::once_into_js(move || {
        if let Some((_, cb)) = ok_slot.borrow_mut().take() {
            crate::note_write(None);
            cb(BatchOutcome::Committed);
        }
    });
    let err_web = web.clone();
    let err_slot = slot.clone();
    let err_tx = tx.clone();
    let on_error = Closure::once_into_js(move || {
        if let Some((entries, cb)) = err_slot.borrow_mut().take() {
            handle_batch_failure(&err_web, store_name, &err_tx, entries, cb);
        }
    });
    let abort_web = web.clone();
    let abort_tx = tx.clone();
    let on_abort = Closure::once_into_js(move || {
        if let Some((entries, cb)) = slot.borrow_mut().take() {
            handle_batch_failure(&abort_web, store_name, &abort_tx, entries, cb);
        }
    });
    tx.set_oncomplete(Some(on_complete.unchecked_ref()));
    tx.set_onerror(Some(on_error.unchecked_ref()));
    tx.set_onabort(Some(on_abort.unchecked_ref()));
}

fn handle_batch_failure(
    web: &Rc<RefCell<Web>>,
    store_name: &'static str,
    tx: &IdbTransaction,
    entries: Vec<(String, Option<JsValue>)>,
    cb: impl FnOnce(BatchOutcome) + 'static,
) {
    let (msg, is_quota) = tx_error(tx, &format!("IndexedDB {store_name} write failed"));
    crate::note_write(Some((msg.clone(), is_quota)));
    if !is_quota {
        cb(BatchOutcome::Failed(msg));
        return;
    }
    if entries.len() <= 1 {
        if let Some((k, _)) = entries.first() {
            web_sys::console::warn_1(&format!("opencode-storage: skipping {store_name}:{k} after quota error: {msg}").into());
        }
        cb(BatchOutcome::IsolatedQuota { committed: HashSet::new() });
        return;
    }
    // Isolate each key in its own transaction so deletes and small puts still land.
    let remaining = Rc::new(RefCell::new((entries.len(), HashSet::<String>::new(), Some(cb))));
    for (k, v) in entries {
        let rem = remaining.clone();
        let key_name = k.clone();
        put(web, store_name, &k, v.as_ref(), Some(Box::new(move |res| {
            let done = {
                let mut g = rem.borrow_mut();
                match res {
                    Ok(()) => { g.1.insert(key_name); }
                    Err(e) => web_sys::console::warn_1(&format!("opencode-storage: skipping {store_name}:{key_name}: {e}").into()),
                }
                g.0 -= 1;
                if g.0 == 0 {
                    Some((std::mem::take(&mut g.1), g.2.take()))
                } else {
                    None
                }
            };
            if let Some((committed, Some(cb))) = done {
                cb(BatchOutcome::IsolatedQuota { committed });
            }
        })));
    }
}

pub(super) fn put(web: &Rc<RefCell<Web>>, name: &str, key: &str, value: Option<&JsValue>, done: Option<Done>) {
    let tx = transaction(web, &[name], IdbTransactionMode::Readwrite);
    let started = tx.as_ref().and_then(|tx| {
        let s = tx.object_store(name).ok()?;
        let req = match value {
            Some(v) => s.put_with_key(v, &JsValue::from_str(key)).ok()?,
            None => s.delete(&JsValue::from_str(key)).ok()?,
        };
        Some((tx, req))
    });
    match (started, done) {
        (Some((tx, _req)), Some(done)) => {
            let slot = Rc::new(RefCell::new(Some(done)));
            let finish = |slot: Rc<RefCell<Option<Done>>>, res: Result<(), StorageError>| {
                Closure::once_into_js(move || {
                    if let Some(done) = slot.borrow_mut().take() {
                        done(res);
                    }
                })
            };
            let on_complete = finish(slot.clone(), Ok(()));
            let on_error = finish(slot.clone(), Err(StorageError(format!("IndexedDB {name} write failed"))));
            let on_abort = finish(slot, Err(StorageError(format!("IndexedDB {name} write aborted"))));
            tx.set_oncomplete(Some(on_complete.unchecked_ref()));
            tx.set_onerror(Some(on_error.unchecked_ref()));
            tx.set_onabort(Some(on_abort.unchecked_ref()));
        }
        (None, Some(done)) => done(Err(StorageError("IndexedDB is unavailable".into()))),
        _ => {}
    }
}

pub(super) fn get(web: &Rc<RefCell<Web>>, name: &str, key: &str, f: impl FnOnce(JsValue) + 'static) {
    let tx = transaction(web, &[name], IdbTransactionMode::Readonly);
    let req = tx
        .as_ref()
        .and_then(|tx| tx.object_store(name).ok())
        .and_then(|s| s.get(&JsValue::from_str(key)).ok());
    let (Some(tx), Some(req)) = (tx, req) else {
        f(JsValue::UNDEFINED);
        return;
    };
    type GetState = (Option<Box<dyn FnOnce(JsValue)>>, Vec<Closure<dyn FnMut(JsValue)>>);
    let state: Rc<RefCell<GetState>> = Rc::new(RefCell::new((Some(Box::new(f)), Vec::with_capacity(4))));
    let make_cb = |req: IdbRequest, tx: IdbTransaction, state: Rc<RefCell<GetState>>, read_result: bool| {
        Closure::<dyn FnMut(JsValue)>::new(move |_: JsValue| {
            req.set_onsuccess(None);
            req.set_onerror(None);
            tx.set_onerror(None);
            tx.set_onabort(None);
            let val = if read_result { req.result().unwrap_or(JsValue::UNDEFINED) } else { JsValue::UNDEFINED };
            let (cb, closures) = {
                let mut guard = state.borrow_mut();
                (guard.0.take(), std::mem::take(&mut guard.1))
            };
            if let Some(cb) = cb {
                cb(val);
            }
            if !closures.is_empty() {
                later(0, move || drop(closures));
            }
        })
    };
    let on_ok = make_cb(req.clone(), tx.clone(), state.clone(), true);
    let on_err = make_cb(req.clone(), tx.clone(), state.clone(), false);
    let on_tx_err = make_cb(req.clone(), tx.clone(), state.clone(), false);
    let on_abort = make_cb(req.clone(), tx.clone(), state.clone(), false);
    req.set_onsuccess(Some(on_ok.as_ref().unchecked_ref()));
    req.set_onerror(Some(on_err.as_ref().unchecked_ref()));
    tx.set_onerror(Some(on_tx_err.as_ref().unchecked_ref()));
    tx.set_onabort(Some(on_abort.as_ref().unchecked_ref()));
    state.borrow_mut().1.extend([on_ok, on_err, on_tx_err, on_abort]);
}

pub(super) fn load_docs(web: &Rc<RefCell<Web>>, keys: Vec<String>, done: Option<Loaded>) {
    let left = Rc::new(RefCell::new((keys.len(), Vec::<String>::new(), done)));
    if keys.is_empty()
        && let Some(done) = left.borrow_mut().2.take()
    {
        done();
    }
    for key in keys {
        let (cache, left) = (web.borrow().cache.clone(), left.clone());
        let k = key.clone();
        get(web, "documents", &key, move |v| {
            let mut pinned = false;
            if let Some(text) = v.as_string() {
                let mut c = lock_cache(&cache);
                if matches!(c.docs.get(&k), Some(Doc::Stored)) {
                    c.pin_doc_load(&k);
                    c.docs.insert(k.clone(), Doc::Present(text.into()));
                    pinned = true;
                }
            }
            let (finished_done, finished_pins) = {
                let mut l = left.borrow_mut();
                if pinned {
                    l.1.push(k);
                }
                l.0 -= 1;
                if l.0 == 0 { (l.2.take(), std::mem::take(&mut l.1)) } else { (None, Vec::new()) }
            };
            if let Some(done) = finished_done {
                done();
            }
            if !finished_pins.is_empty() {
                let mut c = lock_cache(&cache);
                for key in &finished_pins {
                    c.finish_doc_load(key);
                }
            }
        });
    }
}

/// Extracts all referenced blob IDs from a JSON tree (`{ "blob": { "id" | "ids" } }`,
/// `{ "blob": "<id>" }`, or `"blob:<id>"` URI strings).
fn collect_json_blob_refs(v: &Value, out: &mut HashSet<String>) {
    match v {
        Value::Object(map) => {
            if let Some(blob) = map.get("blob") {
                match blob {
                    Value::String(id) if !id.is_empty() => { out.insert(id.clone()); }
                    Value::Object(b) => {
                        if let Some(id) = b.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                            out.insert(id.to_owned());
                        }
                        if let Some(ids) = b.get("ids").and_then(Value::as_array) {
                            for id in ids.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()) {
                                out.insert(id.to_owned());
                            }
                        }
                    }
                    _ => {}
                }
            }
            for child in map.values() {
                collect_json_blob_refs(child, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_json_blob_refs(item, out);
            }
        }
        Value::String(s) => {
            if let Some(id) = s.strip_prefix("blob:").filter(|s| !s.is_empty()) {
                out.insert(id.to_owned());
            }
        }
        _ => {}
    }
}

/// Scans `blob:<id>` substrings directly so embedded URI strings are never missed even if non-JSON.
fn extract_uri_blob_refs(raw: &str, out: &mut HashSet<String>) {
    let mut rest = raw;
    while let Some(idx) = rest.find("blob:") {
        let after = &rest[idx + 5..];
        let end = after.bytes().take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')).count();
        if end >= 16 {
            out.insert(after[..end].to_owned());
        }
        rest = &after[end..];
    }
}

fn extract_doc_blob_refs(raw: &str, out: &mut HashSet<String>) {
    extract_uri_blob_refs(raw, out);
    if let Ok(v) = serde_json::from_str::<Value>(raw) {
        collect_json_blob_refs(&v, out);
    }
}

fn extract_outbox_blob_refs(raw: &str, out: &mut HashSet<String>) {
    extract_uri_blob_refs(raw, out);
    let Ok(v) = serde_json::from_str::<Value>(raw) else { return };
    collect_json_blob_refs(&v, out);
    for nested in ["prompt_json", "draft_json"] {
        if let Some(inner) = v.get(nested).and_then(Value::as_str) {
            extract_doc_blob_refs(inner, out);
        }
    }
}

#[derive(Default)]
struct CollectSnap {
    refs: HashSet<String>,
    blob_ids: Vec<String>,
    meta_keys: Vec<String>,
    meta_vals: Vec<i64>,
}

/// Single-transaction atomic `DraftGc::collect()` across `["documents", "outbox", "blobs"]`:
/// extracts blob references per row into a `HashSet<String>` (zero full-DB string concatenation)
/// and reads persisted `"meta:<id>"` `touched_at` timestamps so sibling tabs and reloads never
/// delete live attachment blobs.
pub(super) fn collect(web: &Rc<RefCell<Web>>, attempt: Attempt, at_ms: i64, before_ms: i64) {
    let Some(tx) = transaction(web, &["documents", "outbox", "blobs"], IdbTransactionMode::Readonly) else {
        gc_event(web, DraftGcEvent::CollectFailed { attempt, at_ms, error: "IndexedDB is unavailable".into() });
        return;
    };
    let reqs = (|| -> Option<(IdbRequest, IdbRequest, IdbRequest, IdbRequest, IdbRequest)> {
        let docs = tx.object_store("documents").ok()?.get_all().ok()?;
        let outbox = tx.object_store("outbox").ok()?.get_all().ok()?;
        let blobs = tx.object_store("blobs").ok()?;
        let all_keys = blobs.get_all_keys().ok()?;
        let range = IdbKeyRange::bound_with_lower_open_and_upper_open(
            &JsValue::from_str(BLOB_META_PREFIX),
            &JsValue::from_str(BLOB_META_UPPER),
            false,
            true,
        )
        .ok()?;
        let meta_keys = blobs.get_all_keys_with_key(range.as_ref()).ok()?;
        let meta_vals = blobs.get_all_with_key(range.as_ref()).ok()?;
        Some((docs, outbox, all_keys, meta_keys, meta_vals))
    })();
    let Some((docs_req, outbox_req, all_keys_req, meta_keys_req, meta_vals_req)) = reqs else {
        gc_event(web, DraftGcEvent::CollectFailed { attempt, at_ms, error: "IndexedDB sweep setup failed".into() });
        return;
    };
    // Protect blobs referenced by any unflushed/in-flight coalesced documents in this tab.
    let mut initial_refs = HashSet::new();
    wb::visit_values(&web.borrow().docs, |(val, _)| {
        if let Some(text) = val {
            extract_doc_blob_refs(text, &mut initial_refs);
        }
    });
    let snap = Rc::new(RefCell::new(CollectSnap { refs: initial_refs, ..CollectSnap::default() }));

    let s_docs = snap.clone();
    on_success(&docs_req, move |all| {
        let mut g = s_docs.borrow_mut();
        for row in js_sys::Array::from(&all).iter().filter_map(|v| v.as_string()) {
            extract_doc_blob_refs(&row, &mut g.refs);
        }
    });
    let s_outbox = snap.clone();
    on_success(&outbox_req, move |all| {
        let mut g = s_outbox.borrow_mut();
        for row in js_sys::Array::from(&all).iter().filter_map(|v| v.as_string()) {
            extract_outbox_blob_refs(&row, &mut g.refs);
        }
    });
    let s_keys = snap.clone();
    on_success(&all_keys_req, move |keys| {
        let mut g = s_keys.borrow_mut();
        for k in js_sys::Array::from(&keys).iter().filter_map(|k| k.as_string()) {
            if !k.starts_with(BLOB_META_PREFIX) {
                g.blob_ids.push(k);
            }
        }
    });
    let s_mkeys = snap.clone();
    on_success(&meta_keys_req, move |keys| {
        let mut g = s_mkeys.borrow_mut();
        g.meta_keys = js_sys::Array::from(&keys).iter().filter_map(|k| k.as_string()).collect();
    });
    let s_mvals = snap.clone();
    on_success(&meta_vals_req, move |vals| {
        let mut g = s_mvals.borrow_mut();
        g.meta_vals = js_sys::Array::from(&vals).iter().map(|v| v.as_f64().unwrap_or(0.0) as i64).collect();
    });

    let settled = Rc::new(RefCell::new(false));
    let ok_web = web.clone();
    let ok_settled = settled.clone();
    let on_complete = Closure::once_into_js(move || {
        if std::mem::replace(&mut *ok_settled.borrow_mut(), true) {
            return;
        }
        let s = std::mem::take(&mut *snap.borrow_mut());
        let mut persisted_touched: HashMap<String, i64> = HashMap::with_capacity(s.meta_keys.len());
        let blob_set: HashSet<&str> = s.blob_ids.iter().map(String::as_str).collect();
        let mut orphan_meta: Vec<String> = Vec::new();
        for (mk, ts) in s.meta_keys.into_iter().zip(s.meta_vals) {
            if let Some(id) = mk.strip_prefix(BLOB_META_PREFIX) {
                if blob_set.contains(id) {
                    persisted_touched.insert(id.to_owned(), ts);
                } else {
                    orphan_meta.push(mk);
                }
            }
        }
        let (stale, oldest) = {
            let w = ok_web.borrow();
            let mut oldest: Option<i64> = None;
            let mut stale: Vec<String> = Vec::new();
            for id in &s.blob_ids {
                if s.refs.contains(id) {
                    continue;
                }
                let touched_at = match (persisted_touched.get(id).copied(), w.touched.get(id).copied()) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                match touched_at {
                    Some(t) if t >= before_ms => {
                        oldest = Some(oldest.map_or(t, |o| o.min(t)));
                    }
                    _ => stale.push(id.clone()),
                }
            }
            (stale, oldest)
        };
        if (!stale.is_empty() || !orphan_meta.is_empty())
            && let Some(del_tx) = transaction(&ok_web, &["blobs"], IdbTransactionMode::Readwrite)
            && let Ok(blobs) = del_tx.object_store("blobs")
        {
            for id in &stale {
                blobs.delete(&JsValue::from_str(id)).ok();
                blobs.delete(&JsValue::from_str(&blob_meta_key(id))).ok();
            }
            for mk in &orphan_meta {
                blobs.delete(&JsValue::from_str(mk)).ok();
            }
        }
        ok_web.borrow_mut().touched.retain(|_, t| *t >= now_ms() - BLOB_GRACE_MS);
        gc_event(&ok_web, DraftGcEvent::CollectSucceeded { attempt, at_ms, oldest_orphan_ms: oldest });
    });
    let err_web = web.clone();
    let err_settled = settled.clone();
    let on_error = Closure::once_into_js(move || {
        if std::mem::replace(&mut *err_settled.borrow_mut(), true) {
            return;
        }
        gc_event(&err_web, DraftGcEvent::CollectFailed { attempt, at_ms, error: "IndexedDB sweep failed".into() });
    });
    let abort_web = web.clone();
    let on_abort = Closure::once_into_js(move || {
        if std::mem::replace(&mut *settled.borrow_mut(), true) {
            return;
        }
        gc_event(&abort_web, DraftGcEvent::CollectFailed { attempt, at_ms, error: "IndexedDB sweep aborted".into() });
    });
    tx.set_oncomplete(Some(on_complete.unchecked_ref()));
    tx.set_onerror(Some(on_error.unchecked_ref()));
    tx.set_onabort(Some(on_abort.unchecked_ref()));
}
