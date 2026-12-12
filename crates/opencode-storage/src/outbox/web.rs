//! The outbox in IndexedDB (`outbox`, `blobs`) and per-server cross-tab pump lease coordination
//! (`navigator.locks` with `localStorage` TTL fallback). A put's blobs, persisted `touched_at`
//! metadata, cleared drafts, and row go in one readwrite transaction; its callback runs once that
//! transaction completes. Rows are keyed `<server>\n<id>`.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::sync::Arc;

use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use web_sys::{IdbTransaction, IdbTransactionMode};

use super::{OutboxEntry, OutboxLease, OutboxOp, OutboxPut, Written};
use crate::cache::OutboxCache;
use crate::web::idb::{blob_meta_key, bytes, on_success, store, transaction};
use crate::web::{Web, fnv1a_64, lock_cache, now_ms};
use crate::{Done, Loaded, OutboxRow, StorageError};

const LEASE_TTL_MS: i64 = 15_000;

#[wasm_bindgen(inline_js = "export function hasWebLocks() {\n  return typeof navigator !== 'undefined' && !!navigator.locks && typeof navigator.locks.request === 'function';\n}\nexport function requestWebLock(name, onGranted, onFailed) {\n  if (!hasWebLocks()) { onFailed(); return; }\n  try {\n    navigator.locks.request(name, () => new Promise(resolve => {\n      onGranted(resolve);\n    })).catch(() => onFailed());\n  } catch {\n    onFailed();\n  }\n}\n")]
extern "C" {
    #[wasm_bindgen(js_name = hasWebLocks)]
    fn has_web_locks() -> bool;
    #[wasm_bindgen(js_name = requestWebLock)]
    fn request_web_lock(name: &str, on_granted: &js_sys::Function, on_failed: &js_sys::Function);
}

/// Explicit per-server cross-tab pump lease state machine.
enum LeaseState {
    Released,
    Acquiring {
        token: u64,
        wakers: Vec<Box<dyn FnOnce() + Send>>,
    },
    HeldLock {
        token: u64,
        release: js_sys::Function,
    },
    HeldStorage {
        owner: String,
        expires_ms: i64,
    },
}

enum LeaseEvent {
    Acquire { wake: Option<Box<dyn FnOnce() + Send>>, now: i64, web_locks: bool },
    LockGranted { token: u64, release: js_sys::Function },
    LockFailed { token: u64 },
    Release,
}

enum LeaseEffect {
    None,
    RequestLock { token: u64 },
    TryStorageClaim { owner: String, now: i64 },
    RenewStorage { owner: String, now: i64 },
    ReleaseLock(js_sys::Function),
    ReleaseStorage(String),
    Wake(Vec<Box<dyn FnOnce() + Send>>),
}

struct LeaseSlot {
    state: LeaseState,
}

impl Default for LeaseSlot {
    fn default() -> Self {
        Self { state: LeaseState::Released }
    }
}

thread_local! {
    static LEASES: RefCell<HashMap<String, LeaseSlot>> = RefCell::new(HashMap::new());
    static NEXT_TOKEN: Cell<u64> = const { Cell::new(1) };
    static WEB_LOCKS_BROKEN: Cell<bool> = const { Cell::new(false) };
    static TAB_OWNER: RefCell<Option<String>> = const { RefCell::new(None) };
}

fn tab_owner() -> String {
    TAB_OWNER.with(|slot| {
        let mut g = slot.borrow_mut();
        if let Some(id) = g.as_ref() {
            return id.clone();
        }
        let id = format!("{:x}-{:016x}", now_ms(), js_sys::Math::random().to_bits());
        *g = Some(id.clone());
        id
    })
}

fn next_token() -> u64 {
    NEXT_TOKEN.with(|c| {
        let t = c.get();
        c.set(t.wrapping_add(1).max(1));
        t
    })
}

fn lock_name(server: &str) -> String {
    format!("opencode-outbox:{:016x}", fnv1a_64(server.trim_end_matches('/').as_bytes()))
}

fn ls_lease_key(server: &str) -> String {
    format!("opencode.outbox.lease.{:016x}", fnv1a_64(server.trim_end_matches('/').as_bytes()))
}

fn step_lease(state: &mut LeaseState, event: LeaseEvent) -> (OutboxLease, LeaseEffect) {
    match (std::mem::replace(state, LeaseState::Released), event) {
        (LeaseState::HeldLock { token, release }, LeaseEvent::Acquire { .. }) => {
            *state = LeaseState::HeldLock { token, release };
            (OutboxLease::Held, LeaseEffect::None)
        }
        (LeaseState::HeldStorage { owner, expires_ms }, LeaseEvent::Acquire { now, .. }) => {
            *state = LeaseState::HeldStorage { owner: owner.clone(), expires_ms };
            if now + LEASE_TTL_MS / 3 >= expires_ms {
                (OutboxLease::Held, LeaseEffect::RenewStorage { owner, now })
            } else {
                (OutboxLease::Held, LeaseEffect::None)
            }
        }
        (LeaseState::Acquiring { token, mut wakers }, LeaseEvent::Acquire { wake, .. }) => {
            if let Some(w) = wake {
                wakers.clear();
                wakers.push(w);
            }
            *state = LeaseState::Acquiring { token, wakers };
            (OutboxLease::Contended, LeaseEffect::None)
        }
        (LeaseState::Released, LeaseEvent::Acquire { wake, now, web_locks }) => {
            if web_locks {
                let token = next_token();
                let mut wakers = Vec::new();
                if let Some(w) = wake {
                    wakers.push(w);
                }
                *state = LeaseState::Acquiring { token, wakers };
                (OutboxLease::Contended, LeaseEffect::RequestLock { token })
            } else {
                *state = LeaseState::Released;
                (OutboxLease::Contended, LeaseEffect::TryStorageClaim { owner: tab_owner(), now })
            }
        }
        (LeaseState::Acquiring { token: expected, wakers }, LeaseEvent::LockGranted { token, release }) if token == expected => {
            *state = LeaseState::HeldLock { token, release };
            (OutboxLease::Held, LeaseEffect::Wake(wakers))
        }
        (other, LeaseEvent::LockGranted { release, .. }) => {
            *state = other;
            (OutboxLease::Contended, LeaseEffect::ReleaseLock(release))
        }
        (LeaseState::Acquiring { token: expected, wakers }, LeaseEvent::LockFailed { token }) if token == expected => {
            *state = LeaseState::Released;
            (OutboxLease::Contended, LeaseEffect::Wake(wakers))
        }
        (LeaseState::HeldLock { release, .. }, LeaseEvent::Release) => {
            *state = LeaseState::Released;
            (OutboxLease::Contended, LeaseEffect::ReleaseLock(release))
        }
        (LeaseState::HeldStorage { owner, .. }, LeaseEvent::Release) => {
            *state = LeaseState::Released;
            (OutboxLease::Contended, LeaseEffect::ReleaseStorage(owner))
        }
        (LeaseState::Acquiring { .. } | LeaseState::Released, LeaseEvent::Release) => {
            *state = LeaseState::Released;
            (OutboxLease::Contended, LeaseEffect::None)
        }
        (other, _) => {
            let status = if matches!(other, LeaseState::HeldLock { .. } | LeaseState::HeldStorage { .. }) {
                OutboxLease::Held
            } else {
                OutboxLease::Contended
            };
            *state = other;
            (status, LeaseEffect::None)
        }
    }
}

fn claim_storage_lease(server: &str, owner: &str, now: i64) -> Option<i64> {
    let ls = web_sys::window().and_then(|w| w.local_storage().ok().flatten())?;
    let key = ls_lease_key(server);
    if let Ok(Some(raw)) = ls.get_item(&key)
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw)
    {
        let cur_owner = v["owner"].as_str().unwrap_or_default();
        let expires = v["expires"].as_i64().unwrap_or(0);
        if !cur_owner.is_empty() && cur_owner != owner && expires > now {
            return None;
        }
    }
    let expires = now + LEASE_TTL_MS;
    let payload = serde_json::json!({ "owner": owner, "expires": expires }).to_string();
    ls.set_item(&key, &payload).ok()?;
    let verified = ls.get_item(&key).ok().flatten()?;
    let v: serde_json::Value = serde_json::from_str(&verified).ok()?;
    (v["owner"].as_str() == Some(owner)).then_some(expires)
}

fn drop_storage_lease(server: &str, owner: &str) {
    let Some(ls) = web_sys::window().and_then(|w| w.local_storage().ok().flatten()) else { return };
    let key = ls_lease_key(server);
    if let Ok(Some(raw)) = ls.get_item(&key)
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw)
        && v["owner"].as_str() == Some(owner)
    {
        let _ = ls.remove_item(&key);
    }
}

pub(super) fn acquire_lease(server: &str, wake: Option<Box<dyn FnOnce() + Send>>) -> OutboxLease {
    let now = now_ms();
    let web_locks = !WEB_LOCKS_BROKEN.with(Cell::get) && has_web_locks();
    let (mut status, effect) = LEASES.with(|map| {
        let mut g = map.borrow_mut();
        let slot = g.entry(server.to_owned()).or_default();
        step_lease(&mut slot.state, LeaseEvent::Acquire { wake, now, web_locks })
    });
    match effect {
        LeaseEffect::None => {}
        LeaseEffect::RequestLock { token } => {
            let srv_ok = server.to_owned();
            let srv_err = server.to_owned();
            let on_granted = Closure::once_into_js(move |release: JsValue| {
                let Ok(release) = release.dyn_into::<js_sys::Function>() else { return };
                let (_, eff) = LEASES.with(|map| {
                    let mut g = map.borrow_mut();
                    let slot = g.entry(srv_ok).or_default();
                    step_lease(&mut slot.state, LeaseEvent::LockGranted { token, release })
                });
                run_post_effect(eff);
            });
            let on_failed = Closure::once_into_js(move || {
                WEB_LOCKS_BROKEN.with(|c| c.set(true));
                let (_, eff) = LEASES.with(|map| {
                    let mut g = map.borrow_mut();
                    let slot = g.entry(srv_err).or_default();
                    step_lease(&mut slot.state, LeaseEvent::LockFailed { token })
                });
                run_post_effect(eff);
            });
            request_web_lock(&lock_name(server), on_granted.unchecked_ref(), on_failed.unchecked_ref());
        }
        LeaseEffect::TryStorageClaim { owner, now } => {
            if let Some(expires_ms) = claim_storage_lease(server, &owner, now) {
                LEASES.with(|map| {
                    let mut g = map.borrow_mut();
                    g.entry(server.to_owned()).or_default().state = LeaseState::HeldStorage { owner, expires_ms };
                });
                status = OutboxLease::Held;
            }
        }
        LeaseEffect::RenewStorage { owner, now } => match claim_storage_lease(server, &owner, now) {
            Some(expires_ms) => {
                LEASES.with(|map| {
                    if let Some(slot) = map.borrow_mut().get_mut(server) {
                        slot.state = LeaseState::HeldStorage { owner, expires_ms };
                    }
                });
            }
            None => {
                LEASES.with(|map| {
                    if let Some(slot) = map.borrow_mut().get_mut(server) {
                        slot.state = LeaseState::Released;
                    }
                });
                status = OutboxLease::Contended;
            }
        },
        other => run_post_effect(other),
    }
    status
}

pub(super) fn release_lease(server: &str) {
    let effect = LEASES.with(|map| {
        let mut g = map.borrow_mut();
        let Some(slot) = g.get_mut(server) else { return LeaseEffect::None };
        let (_, eff) = step_lease(&mut slot.state, LeaseEvent::Release);
        eff
    });
    match effect {
        LeaseEffect::ReleaseStorage(owner) => drop_storage_lease(server, &owner),
        other => run_post_effect(other),
    }
}

pub(crate) fn release_all_leases() {
    let servers: Vec<String> = LEASES.with(|map| map.borrow().keys().cloned().collect());
    for server in servers {
        release_lease(&server);
    }
}

fn run_post_effect(effect: LeaseEffect) {
    match effect {
        LeaseEffect::ReleaseLock(release) => {
            let _ = release.call0(&JsValue::UNDEFINED);
        }
        LeaseEffect::Wake(wakers) => {
            for w in wakers {
                w();
            }
        }
        _ => {}
    }
}

pub(crate) fn load_outbox(web: &Rc<RefCell<Web>>, done: Option<Loaded>) {
    let cache = web.borrow().cache.clone();
    let req = store(web, "outbox", IdbTransactionMode::Readonly).and_then(|s| s.get_all().ok());
    let finish = move |all: JsValue| {
        let mut rows: BTreeMap<String, Vec<OutboxRow>> = BTreeMap::new();
        for v in js_sys::Array::from(&all).iter().filter_map(|v| v.as_string()) {
            if let Some(row) = outbox_from(&v) {
                rows.entry(row.server.clone()).or_default().push(row);
            }
        }
        rows.values_mut().for_each(|l| l.sort_by_key(|r| r.seq));
        let mut c = lock_cache(&cache);
        if matches!(c.outbox, OutboxCache::Unloaded) {
            c.outbox = OutboxCache::Loaded(rows);
        }
        drop(c);
        if let Some(done) = done {
            done();
        }
    };
    match req {
        Some(req) => on_success(&req, finish),
        None => finish(JsValue::UNDEFINED),
    }
}

fn outbox_json(row: &OutboxRow) -> String {
    serde_json::json!({
        "server": row.server, "id": row.id, "seq": row.seq, "session": row.session, "state": row.state,
        "operation_json": row.operation_json, "draft_json": row.draft_json, "prompt_json": row.prompt_json,
        "attachments": row.attachments, "paths_json": row.paths_json, "inbox": row.inbox, "why": row.why,
        "after_check": row.after_check, "restored": row.restored, "durable": row.durable, "legacy_json": row.legacy_json,
    })
    .to_string()
}

fn outbox_from(text: &str) -> Option<OutboxRow> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    let s = |k: &str| v[k].as_str().unwrap_or_default().to_owned();
    let opt = |k: &str| v[k].as_str().map(str::to_owned);
    let flag = |k: &str, default: bool| v[k].as_bool().unwrap_or(default);
    Some(OutboxRow {
        server: s("server"), id: s("id"), seq: v["seq"].as_i64().unwrap_or(0), session: s("session"), state: s("state"),
        operation_json: s("operation_json"), draft_json: s("draft_json"), prompt_json: opt("prompt_json"),
        attachments: serde_json::from_value(v["attachments"].clone()).unwrap_or_default(), paths_json: s("paths_json"),
        inbox: flag("inbox", false), why: s("why"), after_check: opt("after_check"), restored: flag("restored", false),
        durable: flag("durable", true), legacy_json: opt("legacy_json"),
    })
}

fn key(server: &str, id: &str) -> JsValue {
    JsValue::from_str(&format!("{server}\n{id}"))
}

/// `done` once `tx` completes (`Ok`) or fails or aborts (`Err`).
fn on_complete(tx: &IdbTransaction, done: impl FnOnce(Result<(), StorageError>) + 'static) {
    let done = Rc::new(RefCell::new(Some(done)));
    let ok = done.clone();
    let complete = Closure::once_into_js(move || {
        if let Some(d) = ok.borrow_mut().take() {
            d(Ok(()));
        }
    });
    tx.set_oncomplete(Some(complete.unchecked_ref()));
    let failed = done.clone();
    let error = Closure::once_into_js(move || {
        if let Some(d) = failed.borrow_mut().take() {
            d(Err(StorageError("IndexedDB outbox write failed".into())));
        }
    });
    tx.set_onerror(Some(error.unchecked_ref()));
    let aborted = done;
    let abort = Closure::once_into_js(move || {
        if let Some(d) = aborted.borrow_mut().take() {
            d(Err(StorageError("IndexedDB outbox write aborted".into())));
        }
    });
    tx.set_onabort(Some(abort.unchecked_ref()));
}

pub(crate) fn handle_put(web: &Rc<RefCell<Web>>, put: OutboxPut, done: Option<Done>) {
    let unavailable = |done: Option<Done>| {
        if let Some(done) = done {
            done(Err(StorageError("IndexedDB is unavailable".into())));
        }
    };
    let Some(tx) = transaction(web, &["blobs", "outbox", "documents"], IdbTransactionMode::Readwrite) else {
        return unavailable(done);
    };
    let (Ok(blobs), Ok(rows), Ok(docs)) = (tx.object_store("blobs"), tx.object_store("outbox"), tx.object_store("documents")) else {
        return unavailable(done);
    };
    for (k, _) in &put.clear_documents {
        docs.delete(&JsValue::from_str(k)).ok();
    }
    let now = now_ms();
    for (id, data) in &put.blobs {
        blobs.put_with_key(&js_sys::Uint8Array::from(&**data).into(), &JsValue::from_str(id)).ok();
        blobs.put_with_key(&JsValue::from_f64(now as f64), &JsValue::from_str(&blob_meta_key(id))).ok();
        web.borrow_mut().touched.insert(id.clone(), now);
    }
    rows.put_with_key(&JsValue::from_str(&outbox_json(&put.row)), &key(&put.row.server, &put.row.id)).ok();
    settle(web, &tx, Written::Put(put.row), done);
}

pub(crate) fn handle(web: &Rc<RefCell<Web>>, op: OutboxOp, done: Option<Done>) {
    let unavailable = |done: Option<Done>| {
        if let Some(done) = done {
            done(Err(StorageError("IndexedDB is unavailable".into())));
        }
    };
    match op {
        OutboxOp::Put(build) => handle_put(web, build(), done),
        OutboxOp::Update { server, id, update } => {
            let Some(tx) = transaction(web, &["outbox"], IdbTransactionMode::Readwrite) else { return unavailable(done) };
            let Ok(rows) = tx.object_store("outbox") else { return unavailable(done) };
            let Ok(req) = rows.get(&key(&server, &id)) else { return unavailable(done) };
            let (u, k, t) = (update.clone(), key(&server, &id), tx.clone());
            on_success(&req, move |v| match v.as_string().as_deref().and_then(outbox_from) {
                Some(mut row) => {
                    row.state = u.state;
                    row.why = u.why;
                    row.after_check = u.after_check;
                    row.restored = u.restored;
                    row.operation_json = u.operation_json;
                    rows.put_with_key(&JsValue::from_str(&outbox_json(&row)), &k).ok();
                }
                None => {
                    t.abort().ok();
                }
            });
            settle(web, &tx, Written::Update { server, id, update }, done);
        }
        OutboxOp::Delete { server, id } => {
            let Some(tx) = transaction(web, &["outbox"], IdbTransactionMode::Readwrite) else { return unavailable(done) };
            let Ok(rows) = tx.object_store("outbox") else { return unavailable(done) };
            rows.delete(&key(&server, &id)).ok();
            settle(web, &tx, Written::Delete { server, id }, done);
        }
        OutboxOp::Read { server, adopt, done } => read(web, server, adopt, done),
    }
}

/// Once `tx` completes: the rows in memory follow, then `done`.
fn settle(web: &Rc<RefCell<Web>>, tx: &IdbTransaction, written: Written, done: Option<Done>) {
    let cache = web.borrow().cache.clone();
    on_complete(tx, move |result| {
        if result.is_ok() {
            super::cached(&mut cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).outbox, &written);
        }
        if let Some(done) = done {
            done(result);
        }
    });
}

fn read(web: &Rc<RefCell<Web>>, server: String, adopt: Vec<String>, done: super::OutboxRead) {
    let Some(tx) = transaction(web, &["outbox"], IdbTransactionMode::Readwrite) else {
        return done(Err(StorageError("IndexedDB is unavailable".into())));
    };
    let Ok(store) = tx.object_store("outbox") else { return done(Err(StorageError("IndexedDB is unavailable".into()))) };
    let Ok(req) = store.get_all() else { return done(Err(StorageError("IndexedDB is unavailable".into()))) };
    let found: Rc<RefCell<Vec<OutboxRow>>> = Rc::default();
    let into = found.clone();
    let target = server.clone();
    on_success(&req, move |all| {
        let rows: Vec<OutboxRow> = js_sys::Array::from(&all).iter().filter_map(|v| v.as_string()).filter_map(|t| outbox_from(&t)).collect();
        let mine: Vec<String> = rows.iter().filter(|r| r.server == target).map(|r| r.id.clone()).collect();
        for mut row in rows {
            if adopt.contains(&row.server) {
                store.delete(&key(&row.server, &row.id)).ok();
                if mine.contains(&row.id) {
                    continue;
                }
                row.server.clone_from(&target);
                store.put_with_key(&JsValue::from_str(&outbox_json(&row)), &key(&target, &row.id)).ok();
            }
            if row.server == target {
                into.borrow_mut().push(row);
            }
        }
    });
    let web = web.clone();
    on_complete(&tx, move |result| {
        if let Err(e) = result {
            return done(Err(e));
        }
        let mut rows = std::mem::take(&mut *found.borrow_mut());
        rows.sort_unstable_by(|a, b| a.seq.cmp(&b.seq).then_with(|| a.id.cmp(&b.id)));
        with_blobs(&web, rows, done);
    });
}

fn with_blobs(web: &Rc<RefCell<Web>>, rows: Vec<OutboxRow>, done: super::OutboxRead) {
    let mut ids: Vec<String> = Vec::new();
    for row in &rows {
        ids.extend(row.attachments.iter().filter_map(|a| a.blob.clone()));
        if let Some(p) = row.prompt_json.as_deref().and_then(|t| serde_json::from_str::<serde_json::Value>(t).ok()) {
            ids.extend(p["files"].as_array().into_iter().flatten().filter_map(|f| f["uri"].as_str()?.strip_prefix("blob:").map(str::to_owned)));
        }
    }
    ids.sort_unstable();
    ids.dedup();
    let finish = move |loaded: Vec<(String, Arc<[u8]>)>| {
        let entries = rows
            .into_iter()
            .map(|row| {
                let blobs = loaded
                    .iter()
                    .filter(|(id, _)| {
                        row.attachments.iter().any(|a| a.blob.as_deref() == Some(id))
                            || row.prompt_json.as_deref().is_some_and(|p| p.contains(&format!("blob:{id}")))
                    })
                    .cloned()
                    .collect();
                OutboxEntry { row, blobs }
            })
            .collect();
        done(Ok(entries));
    };
    if ids.is_empty() {
        return finish(Vec::new());
    }
    let Some(tx) = transaction(web, &["blobs"], IdbTransactionMode::Readonly) else { return finish(Vec::new()) };
    let Ok(store) = tx.object_store("blobs") else { return finish(Vec::new()) };
    let loaded: Rc<RefCell<Vec<(String, Arc<[u8]>)>>> = Rc::default();
    for id in ids {
        let Ok(req) = store.get(&JsValue::from_str(&id)) else { continue };
        let into = loaded.clone();
        on_success(&req, move |v| {
            if let Some(b) = bytes(&v) {
                into.borrow_mut().push((id, Arc::from(b)));
            }
        });
    }
    on_complete(&tx, move |_| finish(std::mem::take(&mut *loaded.borrow_mut())));
}
