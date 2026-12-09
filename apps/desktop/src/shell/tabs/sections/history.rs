//! Bounded undo/redo stack for sidebar section mutations (section creation, dissolve, ungroup),
//! routed through window-level ⌘Z / ⇧⌘Z (`crate::undo::key`).

use super::model::Doc;

/// Maximum snapshots kept on each of the undo and redo stacks.
pub const MAX_DEPTH: usize = 20;

/// What kind of section mutation produced a snapshot, so the quiet toast describes what happened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Created,
    Changed,
}

/// Sections document and full tab UID order captured immediately before a mutation.
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub doc: Doc,
    pub order: Vec<String>,
    pub at: f64,
    pub kind: Kind,
    /// Undo toast id offered alongside this mutation (e.g. `remove_section`), dismissed if ⌘Z
    /// runs before the toast expires.
    pub toast: Option<u64>,
}

#[derive(Default)]
pub struct History {
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
}

impl History {
    pub fn push(&mut self, snap: Snapshot) {
        self.redo.clear();
        self.undo.push(snap);
        let over = self.undo.len().saturating_sub(MAX_DEPTH);
        self.undo.drain(..over);
    }

    pub fn latest_at(&self, redo: bool) -> Option<f64> {
        let stack = if redo { &self.redo } else { &self.undo };
        stack.last().map(|s| s.at)
    }

    pub fn take(&mut self, redo: bool, current: Snapshot) -> Option<Snapshot> {
        let (from, to) = if redo { (&mut self.redo, &mut self.undo) } else { (&mut self.undo, &mut self.redo) };
        let snap = from.pop()?;
        to.push(Snapshot { kind: snap.kind, ..current });
        let over = to.len().saturating_sub(MAX_DEPTH);
        to.drain(..over);
        Some(snap)
    }

    /// Drops the matching toast-backed entry when the toast's own Undo button already ran.
    pub fn forget_toast(&mut self, toast: u64) {
        if let Some(at) = self.undo.iter().rposition(|s| s.toast == Some(toast)) {
            self.undo.remove(at);
        }
    }
}