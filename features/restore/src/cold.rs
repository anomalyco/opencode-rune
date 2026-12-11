//! Lazy cold-draft hydration state machine and `Maintenance` / `FullRest` draft, blob, and editor
//! memory reclamation (`trim_drafts_and_edits`).

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use opencode_runtime::composer_mode::Mode;
use opencode_storage::Lookup;
use serde_json::Value;

use crate::state::{digest_str, shrink_map_2x, shrink_set_2x};
use crate::{Restore, RestoreHost, draft_doc, draft_tab_key, parked, undo};

/// Explicit state machine for one lazy cold-draft hydration request.
#[derive(Debug)]
pub(crate) enum ColdLoadState {
    /// Disk load requested via [`RestoreHost::storage_load_docs`]; `ready` flips to `true` on the
    /// storage thread once the document is resident in `opencode-storage`'s cache.
    Loading {
        draft_key: String,
        encoded: String,
        doc: String,
        ready: Arc<AtomicBool>,
    },
    /// Completed or cancelled; pruned from `Restore::cold_loads`.
    Done,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum ColdLoadEvent {
    Poll,
    Cancel,
}

#[derive(Debug)]
pub(crate) enum ColdLoadEffect {
    None,
    Ready {
        draft_key: String,
        encoded: String,
        doc: String,
    },
}

impl ColdLoadState {
    pub(crate) fn step(&mut self, event: ColdLoadEvent) -> ColdLoadEffect {
        match (self, event) {
            (state @ ColdLoadState::Loading { .. }, ColdLoadEvent::Cancel) => {
                *state = ColdLoadState::Done;
                ColdLoadEffect::None
            }
            (state @ ColdLoadState::Loading { .. }, ColdLoadEvent::Poll) => {
                let is_ready = matches!(state, ColdLoadState::Loading { ready, .. } if ready.load(Ordering::Acquire));
                if !is_ready {
                    return ColdLoadEffect::None;
                }
                let ColdLoadState::Loading {
                    draft_key,
                    encoded,
                    doc,
                    ..
                } = std::mem::replace(state, ColdLoadState::Done)
                else {
                    return ColdLoadEffect::None;
                };
                ColdLoadEffect::Ready {
                    draft_key,
                    encoded,
                    doc,
                }
            }
            (ColdLoadState::Done, _) => ColdLoadEffect::None,
        }
    }

    pub(crate) fn is_ready(&self) -> bool {
        matches!(self, ColdLoadState::Loading { ready, .. } if ready.load(Ordering::Acquire))
    }

    pub(crate) fn is_done(&self) -> bool {
        matches!(self, ColdLoadState::Done)
    }

    pub(crate) fn matches_draft(&self, key: &str) -> bool {
        matches!(self, ColdLoadState::Loading { draft_key, .. } if draft_key == key)
    }

    pub(crate) fn matches_encoded(&self, enc: &str) -> bool {
        matches!(self, ColdLoadState::Loading { encoded, .. } if encoded == enc)
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        match self {
            ColdLoadState::Loading {
                draft_key,
                encoded,
                doc,
                ..
            } => draft_key
                .capacity()
                .saturating_add(encoded.capacity())
                .saturating_add(doc.capacity()),
            ColdLoadState::Done => 0,
        }
    }
}

fn start_load(host: &mut dyn RestoreHost, draft_key: String, encoded: String, doc: String) {
    if !host.storage_is_ready() {
        return;
    }
    let ready = Arc::new(AtomicBool::new(false));
    let signal = ready.clone();
    let waker = host.waker();
    host.restore_mut().cold_loads.push(ColdLoadState::Loading {
        draft_key,
        encoded,
        doc: doc.clone(),
        ready,
    });
    host.storage_load_docs(
        &[doc.as_str()],
        Box::new(move || {
            signal.store(true, Ordering::Release);
            if let Some(w) = waker {
                w();
            }
        }),
    );
}

fn store_decoded_parked(
    host: &mut dyn RestoreHost,
    key: &str,
    decoded: draft_doc::Decoded,
) -> bool {
    let skip = {
        let r = host.restore();
        r.drafts.contains_key(key) || r.parked.contains_key(key)
    };
    if skip {
        return false;
    }
    let mut changed = false;
    {
        let r = host.restore_mut();
        if !decoded.text.is_empty() {
            r.drafts.insert(key.to_owned(), decoded.text.clone());
            changed = true;
        }
        if decoded.parked.worth_keeping(&decoded.text) {
            r.parked.insert(key.to_owned(), decoded.parked);
            changed = true;
        }
        r.trimmed_drafts_sig.set(None);
    }
    if decoded.shell {
        host.park_composer_mode(key.to_owned(), Mode::Shell);
        changed = true;
    }
    changed
}

fn apply_loaded_cold_draft(
    host: &mut dyn RestoreHost,
    key: &str,
    mut decoded: draft_doc::Decoded,
) -> bool {
    if parked::composer_holds(host, key) {
        let untouched = host.composer().text.is_empty()
            && host.attach_files().is_empty()
            && host.attach_paths().is_empty()
            && host.attach_context().is_empty()
            && !host.quote_any()
            && host.composer_mode() == Mode::Normal
            && host.active_queue_edit_stash(key).is_none();
        if !untouched {
            return false;
        }
        let dehydrated = std::mem::take(&mut decoded.parked.dehydrated);
        let composer = host.composer_mut();
        let focused = composer.focused;
        *composer = decoded.parked.edit(&decoded.text);
        composer.focused = focused;
        host.set_attach_files(decoded.parked.files);
        host.set_attach_paths(decoded.parked.paths);
        host.set_attach_context(decoded.parked.context);
        for q in decoded.parked.quotes {
            host.push_quote(q);
        }
        if decoded.shell {
            host.park_composer_mode(key.to_owned(), Mode::Shell);
            host.swap_composer_mode_draft(None, Some(key));
        }
        if !dehydrated.is_empty() {
            draft_doc::hydrate_draft_files(host, key, dehydrated);
        }
        return true;
    }
    store_decoded_parked(host, key, decoded)
}

/// Hydrates cold draft `key` when [`parked::put_composer_draft`] activates it: decodes
/// synchronously if already in `opencode-storage`'s cache, else requests an async load that
/// lands via [`poll_cold_drafts`].
pub(crate) fn activate_cold_draft(host: &mut dyn RestoreHost, key: &str) {
    if host.restore().cold_drafts.is_empty() {
        return;
    }
    let encoded = draft_tab_key(host, key).encode();
    {
        let r = host.restore();
        if !r.cold_drafts.contains(&encoded) || r.is_cold_loading_encoded(&encoded) {
            return;
        }
    }
    let window_id = host.window_id();
    if window_id.is_empty() {
        return;
    }
    let doc = opencode_storage::draft_document(window_id, &encoded);
    match host.storage_doc(&doc) {
        Lookup::Ready(Some(text)) => {
            host.restore_mut().cold_drafts.remove(&encoded);
            host.restore()
                .written
                .borrow_mut()
                .drafts
                .insert(encoded, digest_str(&text));
            if let Ok(val) = serde_json::from_str::<Value>(&text) {
                let decoded = draft_doc::decode(&val);
                let shell = decoded.shell;
                let r = host.restore_mut();
                if !decoded.text.is_empty() {
                    r.drafts.insert(key.to_owned(), decoded.text.clone());
                }
                if decoded.parked.worth_keeping(&decoded.text) {
                    r.parked.insert(key.to_owned(), decoded.parked);
                }
                r.trimmed_drafts_sig.set(None);
                if shell {
                    // `show_draft` already ran `swap_composer_mode_draft` before `put_composer_draft`.
                    host.park_composer_mode(key.to_owned(), Mode::Shell);
                    host.swap_composer_mode_draft(None, Some(key));
                }
            }
        }
        Lookup::Ready(None) => {
            host.restore_mut().cold_drafts.remove(&encoded);
        }
        Lookup::Pending => {
            start_load(host, key.to_owned(), encoded, doc);
        }
    }
}

/// Drains completed lazy cold-draft loads into the composer or parked drafts, and ensures any
/// newly reopened open tab whose draft is still cold begins hydrating. Returns `true` when state
/// visible to the window changed.
pub fn poll_cold_drafts(host: &mut dyn RestoreHost) -> bool {
    let tabs_ver = host.restore_versions().map(|v| v.tabs);
    let (has_ready, check_tabs) = {
        let r = host.restore();
        let has_ready = r.cold_loads.iter().any(ColdLoadState::is_ready);
        let check_tabs =
            !r.cold_drafts.is_empty() && (tabs_ver.is_none() || r.cold_tabs_ver.get() != tabs_ver);
        (has_ready, check_tabs)
    };
    if !has_ready && !check_tabs {
        return false;
    }
    let mut changed = false;
    if check_tabs {
        host.restore().cold_tabs_ver.set(tabs_ver);
        let window_id = host.window_id().to_owned();
        if !window_id.is_empty() {
            let cold_open: Vec<(String, String)> = {
                let r = host.restore();
                host.tabs()
                    .into_iter()
                    .filter_map(|t| {
                        let enc = t.key().encode();
                        (r.cold_drafts.contains(&enc) && !r.is_cold_loading_encoded(&enc))
                            .then_some((t.id, enc))
                    })
                    .collect()
            };
            for (draft_key, encoded) in cold_open {
                let doc = opencode_storage::draft_document(&window_id, &encoded);
                match host.storage_doc(&doc) {
                    Lookup::Ready(Some(text)) => {
                        host.restore_mut().cold_drafts.remove(&encoded);
                        host.restore()
                            .written
                            .borrow_mut()
                            .drafts
                            .insert(encoded, digest_str(&text));
                        if let Ok(val) = serde_json::from_str::<Value>(&text) {
                            changed |=
                                apply_loaded_cold_draft(host, &draft_key, draft_doc::decode(&val));
                        }
                    }
                    Lookup::Ready(None) => {
                        host.restore_mut().cold_drafts.remove(&encoded);
                    }
                    Lookup::Pending => start_load(host, draft_key, encoded, doc),
                }
            }
        }
    }
    if !has_ready {
        return changed;
    }
    let ready_items: Vec<(String, String, String)> = {
        let r = host.restore_mut();
        let mut items = Vec::new();
        for load in &mut r.cold_loads {
            if let ColdLoadEffect::Ready {
                draft_key,
                encoded,
                doc,
            } = load.step(ColdLoadEvent::Poll)
            {
                items.push((draft_key, encoded, doc));
            }
        }
        r.cold_loads.retain(|l| !l.is_done());
        if r.cold_loads.is_empty() {
            r.cold_loads.shrink_to_fit();
        }
        items
    };
    for (draft_key, encoded, doc) in ready_items {
        if !host.restore_mut().cold_drafts.remove(&encoded) {
            continue;
        }
        if let Lookup::Ready(Some(text)) = host.storage_doc(&doc) {
            host.restore()
                .written
                .borrow_mut()
                .drafts
                .insert(encoded, digest_str(&text));
            if let Ok(val) = serde_json::from_str::<Value>(&text) {
                changed |= apply_loaded_cold_draft(host, &draft_key, draft_doc::decode(&val));
            }
        }
    }
    changed
}

/// Maintenance / FullRest trim for drafts, parked blobs, parked editors, and collection slack.
/// Performs a read-only planning pass first so clean windows never bump the `RESTORE` slot.
pub(crate) fn trim_drafts_and_edits(host: &mut dyn RestoreHost) {
    let persists = host.persists();
    let window_id = host.window_id().to_owned();
    let can_persist = persists && !window_id.is_empty();
    let tabs = host.tabs();
    let route = host.route();
    let parked_modes = host.parked_composer_modes();
    let mut shell_keys: HashSet<String> = HashSet::new();
    for (k, m) in &parked_modes {
        if *m == Mode::Shell {
            shell_keys.insert(k.clone());
        } else {
            shell_keys.remove(k);
        }
    }

    let mut open_ids: HashSet<String> = tabs.into_iter().map(|t| t.id).collect();
    if let Some(k) = route.draft_key() {
        open_ids.insert(k);
    }

    let mut all_settled = true;
    let mut has_dehydratable = false;
    let mut demote: Vec<(String, String, bool)> = Vec::new();
    let mut drop_empty: Vec<(String, bool)> = Vec::new();
    let mut drop_edits: Vec<(String, Option<String>)> = Vec::new();
    let has_slack;

    {
        let r = host.restore();
        if let Some(shown) = &r.shown {
            open_ids.insert(shown.clone());
        }
        for (k, p) in &r.parked {
            if r.shown.as_deref() == Some(k.as_str()) {
                continue;
            }
            for f in &p.files {
                if f.media.is_none() && !f.bytes.is_empty() {
                    if r.blobs.id(&f.bytes).is_some() {
                        has_dehydratable = true;
                    } else if can_persist {
                        all_settled = false;
                    }
                }
            }
        }

        if can_persist && r.hydrated() {
            let mut closed_keys: HashSet<&str> = HashSet::new();
            for k in r
                .drafts
                .keys()
                .chain(r.parked.keys())
                .chain(shell_keys.iter())
            {
                if !open_ids.contains(k) {
                    closed_keys.insert(k.as_str());
                }
            }
            let written = r.written.borrow();
            for k in closed_keys {
                if r.blobs.pending_for(k).is_some() {
                    all_settled = false;
                    continue;
                }
                let has_unstored_file = r.parked.get(k).is_some_and(|p| {
                    p.files.iter().any(|f| {
                        f.media.is_none() && !f.bytes.is_empty() && r.blobs.id(&f.bytes).is_none()
                    })
                });
                if has_unstored_file {
                    all_settled = false;
                    continue;
                }
                let encoded = draft_tab_key(host, k).encode();
                let text = r.drafts.get(k).map_or("", String::as_str);
                let is_shell = shell_keys.contains(k);
                let parts = r.parked.get(k).map(draft_doc::Parts::of);
                match draft_doc::encode(text, is_shell, parts, &r.blobs, None) {
                    Some(doc_str) => {
                        if written.drafts.get(&encoded) == Some(&digest_str(&doc_str)) {
                            demote.push((k.to_owned(), encoded, is_shell));
                        } else {
                            all_settled = false;
                        }
                    }
                    None => {
                        if !written.drafts.contains_key(&encoded) {
                            drop_empty.push((k.to_owned(), is_shell));
                        } else {
                            all_settled = false;
                        }
                    }
                }
            }
        }

        for (k, edit) in &r.edits {
            if r.shown.as_deref() == Some(k.as_str()) {
                continue;
            }
            if r.undo.is_candidate(k) {
                all_settled = false;
                continue;
            }
            let undo_doc =
                can_persist.then(|| undo::undo_document(&window_id, &draft_tab_key(host, k)));
            if undo_doc.as_deref().is_some_and(|d| r.undo.has_sent(d)) {
                all_settled = false;
                continue;
            }
            if edit.history_len() == (0, 0) {
                let evict = undo_doc.filter(|d| r.undo.is_persisted_idle(k, d));
                drop_edits.push((k.clone(), evict));
            } else if let Some(doc) = undo_doc
                && r.undo.is_persisted_idle(k, &doc)
            {
                drop_edits.push((k.clone(), Some(doc)));
            }
        }

        has_slack = r.has_collection_slack();
    }

    if !has_dehydratable
        && demote.is_empty()
        && drop_empty.is_empty()
        && drop_edits.is_empty()
        && !has_slack
    {
        let r = host.restore();
        r.trimmed_drafts_sig
            .set(all_settled.then(|| r.draft_trim_sig()));
        return;
    }

    let mut clear_modes: Vec<String> = Vec::new();
    {
        let r = host.restore_mut();
        {
            let mut written = r.written.borrow_mut();
            for (k, encoded, is_shell) in demote {
                r.drafts.remove(&k);
                r.parked.remove(&k);
                written.drafts.remove(&encoded);
                r.cold_drafts.insert(encoded);
                if is_shell {
                    clear_modes.push(k);
                }
            }
            for (k, is_shell) in drop_empty {
                r.drafts.remove(&k);
                r.parked.remove(&k);
                if is_shell {
                    clear_modes.push(k);
                }
            }
            shrink_map_2x(&mut written.drafts);
        }
        {
            let Restore {
                parked,
                blobs,
                shown,
                ..
            } = r;
            for (k, p) in parked.iter_mut() {
                if shown.as_deref() == Some(k.as_str()) {
                    continue;
                }
                p.dehydrate_persisted(blobs);
                p.shrink_slack();
            }
        }
        for (k, undo_doc) in drop_edits {
            r.edits.remove(&k);
            if let Some(doc) = undo_doc {
                r.undo.evict_draft(&k, &doc);
            }
        }
        // Prune dead `Weak` entries after dehydration drops `Arc<[u8]>` buffers.
        r.blobs.trim_slack();
        r.undo.shrink_slack();
        shrink_map_2x(&mut r.drafts);
        shrink_map_2x(&mut r.parked);
        shrink_map_2x(&mut r.edits);
        shrink_set_2x(&mut r.cold_drafts);
        if r.cold_loads.is_empty() && r.cold_loads.capacity() > 0 {
            r.cold_loads.shrink_to_fit();
        }
    }
    for k in clear_modes {
        host.park_composer_mode(k, Mode::Normal);
    }
    let r = host.restore();
    r.trimmed_drafts_sig
        .set(all_settled.then(|| r.draft_trim_sig()));
}
