//! The window's rows, read once as the window opens, in Desktop's mixed-server shape. A window
//! from before that shape was migrated once, as the database took the files in
//! (`opencode_storage::native::import`, MS-1's `migration::window`).

use std::collections::HashSet;

use opencode_kit::servers::TabKey;
use opencode_servers::tabs::WindowDoc;
use opencode_storage::Lookup;
use serde_json::{Map, Value};

use crate::RestoreHost;

/// What window `host` saved, in Desktop's mixed-server shape (`WindowDoc`): every row of its
/// namespace, and the shown draft if it is already in memory (before storage is ready, only the
/// shown one; [`window_drafts`] brings the rest).
pub fn load_window_raw(host: &dyn RestoreHost) -> Value {
    let window_id = host.window_id();
    if window_id.is_empty() {
        return Value::Object(Map::new());
    }
    let mut doc: Map<String, Value> = host
        .storage_window_rows(window_id)
        .into_iter()
        .filter_map(|(k, v)| Some((k, serde_json::from_str(&v).ok()?)))
        .collect();
    let mut drafts = Map::new();
    if let Some(key) = doc.get("tabs.recent").and_then(|r| r["key"].as_str()).and_then(TabKey::parse)
        && let Lookup::Ready(Some(text)) = host.storage_doc(&opencode_storage::draft_document(window_id, &key.encode()))
        && let Ok(v) = serde_json::from_str(&text)
    {
        drafts.insert(key.encode(), v);
    }
    doc.insert("drafts".into(), Value::Object(drafts));
    Value::Object(doc)
}

/// Window `host`'s saved tabs, page, shown draft and panes (its closed tabs and other drafts come
/// in once the storage is ready, [`crate::hydrate_restore`]).
pub fn read_window(host: &dyn RestoreHost) -> WindowDoc {
    WindowDoc::from_json(&load_window_raw(host))
}

/// Window `host`'s drafts the storage holds: `(tab key, draft)` for each in memory, and the
/// document keys still on disk to load via [`RestoreHost::storage_load_docs`].
pub fn window_drafts(host: &dyn RestoreHost) -> (Vec<(TabKey, Value)>, Vec<String>) {
    let prefix = format!("{}:draft:", opencode_storage::window_namespace(host.window_id()));
    let (mut ready, mut pending) = (Vec::new(), Vec::new());
    for doc in host.storage_doc_keys(&prefix) {
        let Some(key) = doc.strip_prefix(&prefix).and_then(TabKey::parse) else { continue };
        match host.storage_doc(&doc) {
            Lookup::Ready(Some(text)) => ready.extend(serde_json::from_str(&text).ok().map(|v| (key, v))),
            Lookup::Ready(None) => {}
            Lookup::Pending => pending.push(doc),
        }
    }
    (ready, pending)
}

/// Window drafts partitioned between hot tabs (open tabs / active route) and cold persisted keys.
pub(crate) struct WindowDrafts {
    /// Hot drafts already resident in `opencode-storage`'s cache.
    pub(crate) ready: Vec<(TabKey, Value)>,
    /// Hot draft document keys still on disk to load via [`RestoreHost::storage_load_docs`].
    pub(crate) pending: Vec<String>,
    /// Cold (non-open, non-active) encoded `TabKey`s kept on disk until opened or window-copied.
    pub(crate) cold: Vec<String>,
}

/// Like [`window_drafts`], but reads or queues only drafts whose [`TabKey`] is in `hot`; all
/// other persisted drafts stay untouched on disk and are returned as encoded tab keys in `cold`.
pub(crate) fn window_drafts_partitioned(host: &dyn RestoreHost, hot: &HashSet<TabKey>) -> WindowDrafts {
    let window_id = host.window_id();
    if window_id.is_empty() {
        return WindowDrafts { ready: Vec::new(), pending: Vec::new(), cold: Vec::new() };
    }
    let prefix = format!("{}:draft:", opencode_storage::window_namespace(window_id));
    let (mut ready, mut pending, mut cold) = (Vec::new(), Vec::new(), Vec::new());
    for doc in host.storage_doc_keys(&prefix) {
        let Some(encoded) = doc.strip_prefix(&prefix) else { continue };
        let Some(key) = TabKey::parse(encoded) else { continue };
        if hot.contains(&key) {
            match host.storage_doc(&doc) {
                Lookup::Ready(Some(text)) => ready.extend(serde_json::from_str(&text).ok().map(|v| (key, v))),
                Lookup::Ready(None) => {}
                Lookup::Pending => pending.push(doc),
            }
        } else {
            cold.push(encoded.to_owned());
        }
    }
    WindowDrafts { ready, pending, cold }
}

/// Sets `key` of window `host`'s namespace (`Null` removes it). An unchanged value writes nothing.
pub fn save_window_key(host: &mut dyn RestoreHost, key: &str, value: &Value) {
    let window_id = host.window_id();
    if window_id.is_empty() {
        return;
    }
    let ns = opencode_storage::window_namespace(window_id);
    match value {
        Value::Null => host.storage_delete(&ns, key),
        v => host.storage_set_json(&ns, key, v),
    }
}

/// Sets (`Some`) or removes (`None`) tab `key`'s draft in window `host`.
pub fn save_window_draft(host: &mut dyn RestoreHost, key: &TabKey, draft: Option<String>) {
    let window_id = host.window_id();
    if !window_id.is_empty() {
        let doc = opencode_storage::draft_document(window_id, &key.encode());
        host.storage_set_doc(&doc, draft);
    }
}
