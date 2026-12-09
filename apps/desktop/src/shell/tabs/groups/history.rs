//! Bounded undo/redo history and ⇧⌘T closed-tab membership restoration for Experimental › Tab
//! groups (`tabs::groups`).

use opencode_kernel::Slot;
use rune::Tx;

use super::{Color, Doc, LAYOUT, ManualGroup, Rename, canonicalize_now, model, on, reorder, state, state_mut, tab_key, update};
use crate::App;
use crate::tabs::{ClosedGroup, Tab};

const MAX_UNDO: usize = 20;

#[derive(Clone)]
struct GroupSnap {
    doc: Doc,
    order: Vec<String>,
    at: f64,
    created: bool,
}

#[derive(Default)]
pub(super) struct GroupHistory {
    undo: Vec<GroupSnap>,
    redo: Vec<GroupSnap>,
}

pub(super) static HISTORY: Slot<GroupHistory> = Slot::new();

fn capture_snap(s: &App, created: bool) -> GroupSnap {
    GroupSnap { doc: state(s).doc.clone(), order: s.tabs.iter().map(tab_key).collect(), at: *s.clock, created }
}

pub(super) fn push_undo(s: &mut App, created: bool) {
    let snap = capture_snap(s, created);
    let h = s.kernel.slots.get_mut(&HISTORY);
    h.redo.clear();
    h.undo.push(snap);
    let over = h.undo.len().saturating_sub(MAX_UNDO);
    h.undo.drain(..over);
}

pub fn undo_at(s: &App, redo: bool) -> Option<f64> {
    if !on(s) {
        return None;
    }
    let h = s.kernel.slots.get(&HISTORY);
    (if redo { &h.redo } else { &h.undo }).last().map(|x| x.at)
}

pub fn run_undo(s: &mut App, redo: bool, tx: &mut Tx) -> bool {
    if !on(s) {
        return false;
    }
    let current = capture_snap(s, false);
    let snap = {
        let h = s.kernel.slots.get_mut(&HISTORY);
        let (from, to) = if redo { (&mut h.redo, &mut h.undo) } else { (&mut h.undo, &mut h.redo) };
        let Some(p) = from.pop() else { return false };
        to.push(GroupSnap { created: p.created, ..current });
        let over = to.len().saturating_sub(MAX_UNDO);
        to.drain(..over);
        p
    };
    if !matches!(state(s).rename, Rename::Idle) {
        state_mut(s).rename = Rename::Idle;
        tx.blur();
    }
    let open: Vec<String> = s.tabs.iter().map(tab_key).collect();
    let mut doc = snap.doc;
    doc.manual_assignments.retain(|k, _| open.contains(k));
    doc.manual_groups = model::prune_empty(&doc.manual_groups, &doc.manual_assignments);
    update(s, |d| *d = doc);
    reorder(s, &snap.order);
    let keys: Vec<String> = s.tabs.iter().map(tab_key).collect();
    state_mut(s).seen_tabs = keys;
    s.kernel.slots.untracked(&LAYOUT).seen_tabs_ver.set(Some(rune::Tracked::version(&s.tabs)));
    if *s.appearance_state.reduced_motion {
        tx.instant();
    } else {
        tx.animated();
    }
    let title = if snap.created && !redo {
        opencode_i18n::t!("rune.undo.groupUndone")
    } else {
        opencode_i18n::t!("rune.undo.groupRestored")
    };
    crate::status_toast::say(s, title, "");
    true
}

pub fn closed_membership(s: &App, tab: &Tab) -> Option<ClosedGroup> {
    let doc = &state(s).doc;
    let id = doc.manual_assignments.get(&tab_key(tab))?;
    let g = doc.manual_groups.iter().find(|g| g.id == *id)?;
    Some(ClosedGroup::ManualGroup { id: g.id.clone(), name: g.name.clone(), color: g.color.name() })
}

pub fn on_tab_closed(s: &mut App, tab: &Tab) {
    let key = tab_key(tab);
    if state(s).doc.manual_assignments.contains_key(&key) {
        update(s, |d| {
            d.manual_assignments.remove(&key);
            d.manual_groups = model::prune_empty(&d.manual_groups, &d.manual_assignments);
        });
    }
    state_mut(s).seen_tabs = s.tabs.iter().map(tab_key).collect();
    s.kernel.slots.untracked(&LAYOUT).seen_tabs_ver.set(Some(rune::Tracked::version(&s.tabs)));
}

pub fn reopen_tab_index(s: &App, group_id: &str, fallback_index: usize) -> usize {
    let doc = &state(s).doc;
    let mut range: Option<(usize, usize)> = None;
    for (i, t) in s.tabs.iter().enumerate() {
        if doc.manual_assignments.get(&tab_key(t)).map(String::as_str) == Some(group_id) {
            range = Some(match range {
                None => (i, i),
                Some((lo, _)) => (lo, i),
            });
        }
    }
    match range {
        Some((lo, hi)) => fallback_index.clamp(lo, (hi + 1).min(s.tabs.len())),
        None => fallback_index.min(s.tabs.len()),
    }
}

pub fn restore_closed(s: &mut App, tab: &Tab, id: &str, name: &str, color: &str, activate: bool) {
    let key = tab_key(tab);
    update(s, |d| {
        if !d.manual_groups.iter().any(|g| g.id == id) {
            d.manual_groups.push(ManualGroup {
                id: id.to_owned(),
                name: name.to_owned(),
                color: Color::parse(Some(color)).unwrap_or_else(|| model::next_manual_color(&d.manual_groups)),
            });
        }
        d.manual_assignments.insert(key, id.to_owned());
        if activate {
            d.collapsed.insert(format!("manual:{id}"), false);
        }
    });
    canonicalize_now(s);
    state_mut(s).seen_tabs = s.tabs.iter().map(tab_key).collect();
    s.kernel.slots.untracked(&LAYOUT).seen_tabs_ver.set(Some(rune::Tracked::version(&s.tabs)));
}