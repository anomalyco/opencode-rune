//! Window/tab persistence and multi-tab `localStorage` isolation helpers extracted from `storage.rs`.

use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

use opencode_storage::Lookup;
#[cfg(not(target_arch = "wasm32"))]
use opencode_storage::WindowFrame;
use serde_json::Value;

#[cfg(not(target_arch = "wasm32"))]
use super::json_writer;
use super::{set_json_owned, text, with};
#[cfg(target_arch = "wasm32")]
use super::text_fresh;

/// Changes part of a JSON value shared by several owners (`layout`, `server`, `settings.v3`): `f`
/// edits the stored value in place (an object when absent) without deep-cloning the tree, and
/// hands changed objects directly to [`set_json_owned`] (off-UI `json_writer` on native).
/// On `wasm32`, reads `before` via [`text_fresh`] so concurrent browser tabs merge rather than
/// clobber each other's `opencode.global.dat` keys.
pub fn update(name: &str, key: &str, f: impl FnOnce(&mut serde_json::Map<String, Value>)) {
    #[cfg(target_arch = "wasm32")]
    let mut value = text_fresh(name, key)
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| Value::Object(Default::default()));
    #[cfg(not(target_arch = "wasm32"))]
    let mut value = super::json(name, key)
        .filter(Value::is_object)
        .unwrap_or_else(|| Value::Object(Default::default()));
    let before = json_digest(&value);
    if let Some(map) = value.as_object_mut() {
        f(map);
    }
    if json_digest(&value) != before {
        set_json_owned(name, key, value);
    }
}

struct JsonDigestWriter {
    len: usize,
    h1: DefaultHasher,
    h2: DefaultHasher,
}

impl JsonDigestWriter {
    fn new() -> Self {
        let mut h2 = DefaultHasher::new();
        h2.write(&[0x5a, 0xa5, 0x3c, 0xc3, 0x96, 0x69, 0xf0, 0x0f]);
        Self { len: 0, h1: DefaultHasher::new(), h2 }
    }

    fn finish_digest(self) -> (usize, u64, u64) {
        (self.len, self.h1.finish(), self.h2.finish())
    }
}

impl Hasher for JsonDigestWriter {
    fn write(&mut self, bytes: &[u8]) {
        self.len = self.len.saturating_add(bytes.len());
        self.h1.write(bytes);
        self.h2.write(bytes);
    }

    fn finish(&self) -> u64 {
        self.h1.finish()
    }
}

#[inline]
fn splitmix64(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// Zero-alloc order-independent structural fingerprint matching `serde_json::Value` equality.
fn json_digest(value: &Value) -> (usize, u64, u64) {
    let mut writer = JsonDigestWriter::new();
    hash_json_value(value, &mut writer);
    writer.finish_digest()
}

fn hash_json_value(value: &Value, writer: &mut JsonDigestWriter) {
    std::mem::discriminant(value).hash(writer);
    match value {
        Value::Null => {}
        Value::Bool(v) => v.hash(writer),
        Value::Number(v) => {
            let tag = if v.is_u64() { b'u' } else if v.is_i64() { b'i' } else { b'f' };
            tag.hash(writer);
            v.hash(writer);
        }
        Value::String(v) => v.hash(writer),
        Value::Array(values) => {
            values.len().hash(writer);
            for item in values {
                hash_json_value(item, writer);
            }
        }
        Value::Object(map) => {
            map.len().hash(writer);
            let (mut xor1, mut sum1, mut xor2, mut sum2, mut len_sum) = (0u64, 0u64, 0u64, 0u64, 0u64);
            for (k, v) in map {
                let mut entry = JsonDigestWriter::new();
                k.hash(&mut entry);
                hash_json_value(v, &mut entry);
                let (elen, e1, e2) = entry.finish_digest();
                let m1 = splitmix64(e1 ^ splitmix64((elen as u64).wrapping_add(0x9e37_79b9_7f4a_7c15)));
                let m2 = splitmix64(e2 ^ splitmix64(e1.wrapping_add(0x517c_c1b7_2722_0a95)));
                xor1 ^= m1;
                sum1 = sum1.wrapping_add(m1);
                xor2 ^= m2;
                sum2 = sum2.wrapping_add(m2);
                len_sum = len_sum.wrapping_add(elen as u64);
            }
            len_sum.hash(writer);
            xor1.hash(writer);
            sum1.hash(writer);
            xor2.hash(writer);
            sum2.hash(writer);
        }
    }
}

/// A document's JSON text (drafts, prompt history); `None` when absent, `Pending` while it waits
/// on disk ([`load_docs`]).
pub fn doc(key: &str) -> Lookup {
    with(
        |s| s.documents().get(key),
        |boot, queued| match queued.doc(key) {
            Some(v) => Lookup::Ready(v.map(Arc::from)),
            // The packet holds each window's shown draft; any other waits for stage B.
            None => boot.document(key).map_or(Lookup::Pending, |v| Lookup::Ready(Some(Arc::from(v)))),
        },
    )
}

/// Sets or removes a document (unchanged writes nothing). Drafts use the mmap journal first and
/// only `commit_soon` when unjournaled; non-draft docs coalesce under `DOCS_MS` write-behind.
pub fn set_doc(key: &str, value: Option<String>) {
    let (rev, journaled) = opencode_storage::journal::record_journaled(key, value.as_deref());
    put_doc(key, value, rev, opencode_storage::journal::is_draft_key(key) && !journaled);
}

/// A draft whose words a prompt takes (`send_failed`): removed without a journal record, since
/// until the prompt's row is committed the words are only there. Returns the revision the row
/// settles ([`opencode_storage::OutboxPut::clear_documents`]).
pub fn hand_off_doc(key: &str) -> u64 {
    let rev = opencode_storage::journal::latest(key);
    put_doc(key, None, 0, true);
    rev
}

fn put_doc(key: &str, value: Option<String>, rev: u64, commit: bool) {
    with(
        |s| { if s.documents().set_rev(key, value.clone(), rev) && commit { s.commit_soon(); } },
        |boot, queued| {
            let current = queued.doc(key).unwrap_or_else(|| boot.document(key).map(str::to_owned));
            if current != value { queued.docs.push((key.to_owned(), value.clone(), rev)); }
        },
    );
}

/// The documents stored under `prefix`; empty until the storage is ready.
pub fn doc_keys(prefix: &str) -> Vec<String> { with(|s| s.documents().keys(prefix), |_, _| Vec::new()) }

/// Reads documents into memory on the storage thread; `done` runs there once they're in (at
/// once when they are, or when nothing is stored).
pub fn load_docs(keys: &[&str], done: Box<dyn FnOnce() + Send>) { with(|s| s.documents().load(keys, Some(done)), |_, _| {}); }

/// The window ids saved at the last quit, in order; none when no list was ever saved.
pub fn window_ids() -> Option<Vec<String>> {
    let ids: Vec<String> = serde_json::from_str(&text("opencode.settings", "windowIds")?).ok()?;
    Some(ids.into_iter().filter(|id| !id.is_empty()).collect())
}

pub fn save_window_ids(ids: &[String]) {
    set_json_owned("opencode.settings", "windowIds", serde_json::json!(ids));
}

/// Window `id`'s frame as last saved.
#[cfg(not(target_arch = "wasm32"))]
pub fn frame(id: &str) -> Option<WindowFrame> {
    with(|s| s.windows().frame(id), |boot, queued| queued.frame(boot, id))
}

/// Records window `id`'s frame (coalesced under `WINDOWS_MS`; call when a move or resize settles and on close).
#[cfg(not(target_arch = "wasm32"))]
pub fn set_frame(id: &str, frame: WindowFrame) {
    with(
        |s| { s.windows().set_frame(id, frame); },
        |boot, queued| { if queued.frame(boot, id) != Some(frame) { queued.frames.push((id.to_owned(), frame)); } },
    );
}

/// Window `id` closed for good: its frame, tabs, panes and drafts go (Desktop's `registry.closed`).
#[cfg(not(target_arch = "wasm32"))]
pub fn forget_window(id: &str) {
    let _ = json_writer::drain();
    with(|s| { s.windows().forget(id); s.commit_soon(); }, |_, queued| queued.forgotten.push(id.to_owned()));
}

/// Removes an expired inactive browser sub-tab window's `localStorage` namespace AND its
/// obsolete IndexedDB draft documents.
#[cfg(target_arch = "wasm32")]
pub fn forget_web_window(id: &str) {
    let name = opencode_storage::window_namespace(id);
    let prefix = format!("{name}:");
    with(
        |s| {
            let drafts = s.documents().keys(&prefix);
            s.state().clear(&name);
            for key in drafts {
                s.documents().set(&key, None);
            }
        },
        |_, _| {},
    );
}

/// Records the most recently written browser tab window ID (both primary `browser.<hash>` and
/// sibling `browser.<hash>.<sub8>`) under `opencode.settings` using fresh `localStorage` reads
/// so switching focus back from Tab 2 to Tab 1 always updates `browserLastWindow.<hash>`.
#[cfg(target_arch = "wasm32")]
pub(super) fn note_web_window_write(namespace: &str) {
    let Some(rest) = namespace.strip_prefix("opencode.window.") else { return };
    let Some(id) = rest.strip_suffix(".dat") else { return };
    let Some(after_browser) = id.strip_prefix("browser.") else { return };
    let hash = match after_browser.split_once('.') {
        Some((h, sub)) if !sub.is_empty() => h,
        None => after_browser,
        _ => return,
    };
    if hash.len() != 16 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return;
    }
    let last_key = format!("browserLastWindow.{hash}");
    let encoded = serde_json::to_string(id).unwrap_or_default();
    if encoded.is_empty() {
        return;
    }
    with(
        |s| {
            if s.state().text_fresh("opencode.settings", &last_key).as_deref() != Some(encoded.as_str()) {
                s.state().set("opencode.settings", &last_key, encoded);
            }
        },
        |_, _| {},
    );
}

/// Window `id`'s own namespace (`opencode.window.<id>.dat`), every row of it: what the packet
/// holds before stage B, everything after.
pub fn window_rows(id: &str) -> BTreeMap<String, Arc<str>> {
    #[cfg(not(target_arch = "wasm32"))]
    let _ = json_writer::drain();
    let name = opencode_storage::window_namespace(id);
    with(
        |s| s.state().items(&name).unwrap_or_default().into_iter().collect(),
        |boot, queued| {
            let mut rows: BTreeMap<String, Arc<str>> = boot.namespace(&name).map(|(k, v)| (k.to_owned(), Arc::from(v))).collect();
            for (n, k, v) in &queued.state {
                if *n == name {
                    match v {
                        Some(v) => { rows.insert(k.clone(), v.clone()); }
                        None => { rows.remove(k); }
                    }
                }
            }
            rows
        },
    )
}
