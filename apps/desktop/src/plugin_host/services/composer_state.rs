//! Kernel-registered state for plugin composer ghost text (explicit state machine per plugin)
//! and plugin composer attachments (file and note cards unified with `features/annotations`).

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};

use opencode_kernel::Slot;
use opencode_kit::model::{CommentOrigin, FileComment, NoteComment, PromptComment};
use opencode_plugin_spec as spec;
use rune::Tx;

use crate::App;

#[derive(Clone, Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GhostTextOptions {
    pub kind: Option<spec::GhostTextKind>,
}

#[derive(Clone, Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComposerFileAttachmentSpec {
    pub path: String,
    pub start_line: Option<i64>,
    pub stop_line: Option<i64>,
    pub comment: Option<String>,
    pub preview: Option<String>,
    pub origin: Option<String>,
}

#[derive(Clone, Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComposerNoteAttachmentSpec {
    pub text: String,
    pub title: Option<String>,
    pub href: Option<String>,
    pub origin: Option<String>,
}

#[derive(Clone, Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComposerAttachmentPatch {
    pub comment: Option<String>,
    pub preview: Option<String>,
}

/// Monotonic id generator for plugin-created composer attachments.
static NEXT_ATTACHMENT_ID: AtomicU64 = AtomicU64::new(1);

/// Explicit state machine for one plugin's composer ghost text entry.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum GhostPhase {
    #[default]
    Empty,
    Active {
        vm: u64,
        text: String,
        kind: spec::GhostTextKind,
        seq: u64,
    },
}

pub enum GhostEvent {
    Set {
        plugin: String,
        vm: u64,
        text: String,
        kind: spec::GhostTextKind,
    },
    Clear {
        plugin: String,
    },
    ClearAllOnEdit,
    ReapPlugin {
        plugin: String,
        keep_vm: Option<u64>,
    },
}

#[derive(Default)]
pub struct GhostTextStore {
    seq: u64,
    version: u64,
    entries: BTreeMap<String, GhostPhase>,
}

impl GhostTextStore {
    /// Steps the ghost-text store; returns `true` when visible ghost text changed.
    pub fn step(&mut self, event: GhostEvent) -> bool {
        let before = self.active().map(|(t, k)| (t.to_owned(), k));
        match event {
            GhostEvent::Set { plugin, vm, text, kind } => {
                if text.trim().is_empty() {
                    self.entries.remove(&plugin);
                } else {
                    self.seq = self.seq.wrapping_add(1);
                    self.entries.insert(plugin, GhostPhase::Active { vm, text, kind, seq: self.seq });
                }
            }
            GhostEvent::Clear { plugin } => {
                self.entries.remove(&plugin);
            }
            GhostEvent::ClearAllOnEdit => {
                self.entries.clear();
            }
            GhostEvent::ReapPlugin { plugin, keep_vm } => {
                let drop_it = matches!(
                    self.entries.get(&plugin),
                    Some(GhostPhase::Active { vm, .. }) if Some(*vm) != keep_vm
                );
                if drop_it {
                    self.entries.remove(&plugin);
                }
            }
        }
        let after = self.active().map(|(t, k)| (t.to_owned(), k));
        if before != after {
            self.version = self.version.wrapping_add(1);
            true
        } else {
            false
        }
    }

    /// Most recently set active ghost text `(text, kind)`, if any.
    pub fn active(&self) -> Option<(&str, &'static str)> {
        self.entries
            .values()
            .filter_map(|p| match p {
                GhostPhase::Active { text, kind, seq, .. } => Some((*seq, text.as_str(), kind.as_str())),
                GhostPhase::Empty => None,
            })
            .max_by_key(|(seq, _, _)| *seq)
            .map(|(_, text, kind)| (text, kind))
    }

    pub fn version(&self) -> u64 {
        self.version
    }
}

/// Kernel-registered slot storing per-plugin inline composer ghost text.
pub(crate) static COMPOSER_GHOST: Slot<GhostTextStore> = Slot::new();

/// Clears all plugin ghost text when the user edits composer text.
pub fn on_composer_edit(app: &mut App) {
    if app.kernel.slots.untracked(&COMPOSER_GHOST).active().is_some() {
        app.kernel.slots.get_mut(&COMPOSER_GHOST).step(GhostEvent::ClearAllOnEdit);
    }
}

/// Reaps a plugin's ghost text on stop or hot reload.
pub fn reap_plugin(app: &mut App, plugin: &str, keep_vm: Option<u64>) {
    if app.kernel.slots.untracked(&COMPOSER_GHOST).entries.contains_key(plugin) {
        app.kernel.slots.get_mut(&COMPOSER_GHOST).step(GhostEvent::ReapPlugin {
            plugin: plugin.to_owned(),
            keep_vm,
        });
    }
}

/// Active ghost text for `ComposerHost::composer_ghost_text`.
pub fn active_ghost_text(app: &App) -> Option<(&str, &str)> {
    app.kernel.slots.get(&COMPOSER_GHOST).active()
}

/// Version stamp for `composer_dock` memoization.
pub fn ghost_version(app: &App) -> u64 {
    app.kernel.slots.untracked(&COMPOSER_GHOST).version()
}

/// Maps plugin attachment string ids to `features/annotations::quote::Pending.key` and tracks
/// same-turn queued attach/detach requests so chained Luau calls return accurate booleans.
#[derive(Default)]
pub struct ComposerAttachmentStore {
    pub id_to_key: HashMap<String, u64>,
    pub in_flight_added: RefCell<HashSet<String>>,
    pub in_flight_removed: RefCell<HashSet<String>>,
}

/// Kernel-registered slot tracking plugin composer attachment ids.
pub(crate) static COMPOSER_ATTACHMENTS: Slot<ComposerAttachmentStore> = Slot::new();

pub fn next_attachment_id() -> String {
    let n = NEXT_ATTACHMENT_ID.fetch_add(1, Ordering::Relaxed);
    format!("att-{n}")
}

/// True when attachment `id` exists in the composer or was queued for attachment in this turn.
pub fn attachment_exists(app: &App, id: &str) -> bool {
    let store = app.kernel.slots.untracked(&COMPOSER_ATTACHMENTS);
    if store.in_flight_removed.borrow().contains(id) {
        return false;
    }
    if store.in_flight_added.borrow().contains(id) {
        return true;
    }
    find_quote_key(app, id).is_some()
}

pub fn note_in_flight_add(app: &App, id: &str) {
    let store = app.kernel.slots.untracked(&COMPOSER_ATTACHMENTS);
    store.in_flight_removed.borrow_mut().remove(id);
    store.in_flight_added.borrow_mut().insert(id.to_owned());
}

pub fn note_in_flight_remove(app: &App, id: &str) {
    let store = app.kernel.slots.untracked(&COMPOSER_ATTACHMENTS);
    store.in_flight_added.borrow_mut().remove(id);
    store.in_flight_removed.borrow_mut().insert(id.to_owned());
}

pub fn clear_in_flight(app: &App) {
    let store = app.kernel.slots.untracked(&COMPOSER_ATTACHMENTS);
    store.in_flight_added.borrow_mut().clear();
    store.in_flight_removed.borrow_mut().clear();
}

fn find_quote_key(app: &App, id: &str) -> Option<u64> {
    let quotes = app.kernel.slots.get(&crate::quote::QUOTE);
    if let Some(&key) = app.kernel.slots.untracked(&COMPOSER_ATTACHMENTS).id_to_key.get(id)
        && quotes.items.iter().any(|q| q.key == key)
    {
        return Some(key);
    }
    if let Some(q) = quotes
        .items
        .iter()
        .find(|q| q.comment.file().is_some_and(|f| f.id.as_deref() == Some(id)))
    {
        return Some(q.key);
    }
    id.parse::<u64>()
        .ok()
        .filter(|&k| quotes.items.iter().any(|q| q.key == k))
}

pub fn apply_attach_file(app: &mut App, id: String, spec: ComposerFileAttachmentSpec, tx: &mut Tx) {
    app.kernel.slots.untracked(&COMPOSER_ATTACHMENTS).in_flight_added.borrow_mut().remove(&id);
    if !app.has_composer() || app.settings_open() || spec.path.trim().is_empty() {
        return;
    }
    let lines = match (spec.start_line, spec.stop_line) {
        (Some(a), Some(b)) if a >= 1 && b >= 1 => {
            let (a, b) = (a as u32, b as u32);
            Some((a.min(b), a.max(b)))
        }
        (Some(a), None) if a >= 1 => Some((a as u32, a as u32)),
        (None, Some(b)) if b >= 1 => Some((b as u32, b as u32)),
        _ => None,
    };
    let origin = match spec.origin.as_deref() {
        Some("review") => Some(CommentOrigin::Review),
        Some("file") => Some(CommentOrigin::File),
        _ => Some(CommentOrigin::File),
    };
    tx.instant();
    let key = app.kernel.slots.get_mut(&crate::quote::QUOTE).push(FileComment {
        path: spec.path,
        lines,
        comment: spec.comment.unwrap_or_default(),
        preview: spec.preview,
        origin,
        id: Some(id.clone()),
    });
    let live_keys: HashSet<u64> = app.kernel.slots.get(&crate::quote::QUOTE).items.iter().map(|q| q.key).collect();
    let att = app.kernel.slots.get_mut(&COMPOSER_ATTACHMENTS);
    att.id_to_key.retain(|_, k| live_keys.contains(k));
    att.id_to_key.insert(id, key);
}

pub fn apply_attach_note(app: &mut App, plugin: &str, id: String, spec: ComposerNoteAttachmentSpec, tx: &mut Tx) {
    app.kernel.slots.untracked(&COMPOSER_ATTACHMENTS).in_flight_added.borrow_mut().remove(&id);
    if !app.has_composer() || app.settings_open() || spec.text.trim().is_empty() {
        return;
    }
    let origin = spec.origin.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| plugin.to_owned());
    let title = spec.title.filter(|s| !s.trim().is_empty());
    let label = title.clone().unwrap_or_else(|| origin.clone());
    let subject = title
        .clone()
        .or_else(|| spec.href.clone().filter(|h| !h.trim().is_empty()))
        .unwrap_or_else(|| origin.clone());
    tx.instant();
    let key = app.kernel.slots.get_mut(&crate::quote::QUOTE).push(NoteComment {
        origin,
        label,
        title,
        subtitle: None,
        icon: None,
        subject,
        comment: spec.text,
        href: spec.href,
        live_subject: None,
        live_href: None,
    });
    let live_keys: HashSet<u64> = app.kernel.slots.get(&crate::quote::QUOTE).items.iter().map(|q| q.key).collect();
    let att = app.kernel.slots.get_mut(&COMPOSER_ATTACHMENTS);
    att.id_to_key.retain(|_, k| live_keys.contains(k));
    att.id_to_key.insert(id, key);
}

pub fn apply_update_attachment(app: &mut App, id: String, patch: ComposerAttachmentPatch, tx: &mut Tx) {
    let Some(key) = find_quote_key(app, &id) else {
        return;
    };
    let mut linked_lc_id = None;
    let mut new_comment = None;
    {
        let quotes = app.kernel.slots.get_mut(&crate::quote::QUOTE);
        if let Some(item) = quotes.items.iter_mut().find(|q| q.key == key) {
            tx.instant();
            match &mut item.comment {
                PromptComment::File(f) => {
                    if let Some(c) = patch.comment {
                        f.comment = c.clone();
                        linked_lc_id = f.id.clone();
                        new_comment = Some(c);
                    }
                    if let Some(p) = patch.preview {
                        f.preview = Some(p);
                    }
                }
                PromptComment::Note(n) => {
                    if let Some(c) = patch.comment {
                        n.comment = c;
                    }
                    if let Some(p) = patch.preview {
                        n.subtitle = Some(p);
                    }
                }
                PromptComment::Quote(q) => {
                    if let Some(c) = patch.comment {
                        q.comment = Some(c);
                    }
                }
            }
        }
    }
    if let (Some(lc_id), Some(comment), Some(sid)) = (linked_lc_id, new_comment, app.active_session_id().map(str::to_owned)) {
        crate::line_comments::update_comment_by_id(app, &sid, &lc_id, comment);
    }
}

pub fn apply_detach_attachment(app: &mut App, id: String, tx: &mut Tx) {
    app.kernel.slots.untracked(&COMPOSER_ATTACHMENTS).in_flight_removed.borrow_mut().remove(&id);
    let Some(key) = find_quote_key(app, &id) else {
        return;
    };
    tx.instant();
    let linked_lc_id = app
        .kernel
        .slots
        .get(&crate::quote::QUOTE)
        .items
        .iter()
        .find(|q| q.key == key)
        .and_then(|q| q.comment.file())
        .and_then(|f| f.id.clone());
    if let (Some(lc_id), Some(sid)) = (linked_lc_id, app.active_session_id().map(str::to_owned)) {
        crate::line_comments::remove_line_comment(app, &sid, &lc_id);
    }
    app.kernel.slots.get_mut(&crate::quote::QUOTE).remove(key);
    app.kernel.slots.get_mut(&COMPOSER_ATTACHMENTS).id_to_key.retain(|k, v| k != &id && *v != key);
}

pub fn apply_send_attachment(app: &mut App, id: String, tx: &mut Tx) {
    let Some(key) = find_quote_key(app, &id) else {
        return;
    };
    if !crate::quote::QuoteHost::can_send_comment(app) {
        return;
    }
    let linked_lc_id = app
        .kernel
        .slots
        .get(&crate::quote::QUOTE)
        .items
        .iter()
        .find(|q| q.key == key)
        .and_then(|q| q.comment.file())
        .and_then(|f| f.id.clone());
    tx.instant();
    if app.send_comment(key, false, tx).is_some() {
        if let (Some(lc_id), Some(sid)) = (linked_lc_id, app.active_session_id().map(str::to_owned)) {
            crate::line_comments::remove_line_comment(app, &sid, &lc_id);
        }
        app.kernel.slots.get_mut(&crate::quote::QUOTE).remove(key);
        app.kernel.slots.get_mut(&COMPOSER_ATTACHMENTS).id_to_key.retain(|k, v| k != &id && *v != key);
    }
}
