//! Per-server inbox session cutoffs (`packages/app/src/shell/titlebar/inbox-cutoff.ts`,
//! `opencode#67442`): existing servers start at `0` (no cutoff) on first initialization, while
//! newly added servers start at `now_ms` so their older history does not flood the inbox.

use std::collections::BTreeMap;

use opencode_kit::model::SessionInfo;
use opencode_kit::servers::ServerKey;

use crate::App;
use crate::layout_state::TabLayout;

/// Reconciles persisted per-server inbox cutoffs against the currently known server scopes
/// (`reconcileInboxServerCutoffs`, `inbox-cutoff.ts:13-33`).
///
/// - On first initialization (`current.is_none()`), every known server starts at `0` (no cutoff).
/// - Once initialized, any newly added server starts at `now_ms`.
/// - Returns `None` when nothing changed or when no servers are known yet.
pub fn reconcile(
    current: Option<&BTreeMap<String, i64>>,
    scopes: &[String],
    now_ms: i64,
) -> Option<BTreeMap<String, i64>> {
    if scopes.is_empty() {
        return None;
    }
    let Some(existing) = current else {
        return Some(scopes.iter().map(|s| (s.clone(), 0)).collect());
    };
    let mut next: Option<BTreeMap<String, i64>> = None;
    for scope in scopes {
        if existing.contains_key(scope) {
            continue;
        }
        next.get_or_insert_with(|| existing.clone()).insert(scope.clone(), now_ms);
    }
    next
}

/// Whether a settled session passes its server's inbox cutoff (`inboxPassesCutoff`,
/// `inbox-cutoff.ts:39-49`). A cutoff of `0` or `None` means no cutoff.
pub fn passes_cutoff(session: &SessionInfo, since: Option<i64>, cutoff: Option<i64>) -> bool {
    let Some(cutoff) = cutoff.filter(|&c| c > 0) else {
        return true;
    };
    let activity = since.unwrap_or(0).max(session.updated).max(session.created);
    activity >= cutoff
}

/// Whether an archived session passes its server's inbox cutoff (`inboxArchivedPassesCutoff`,
/// `inbox-cutoff.ts:55-59`). A cutoff of `0` or `None` means no cutoff.
pub fn archived_passes_cutoff(session: &SessionInfo, cutoff: Option<i64>) -> bool {
    let Some(cutoff) = cutoff.filter(|&c| c > 0) else {
        return true;
    };
    session.archived.unwrap_or(0) >= cutoff
}

/// Reconciles cutoffs once restore storage has hydrated and at least one server is listed.
pub fn sync(s: &mut App) -> bool {
    if !s.live() {
        return false;
    }
    let hydrated = s.kernel.slots.get(&crate::restore::RESTORE).hydrated();
    if !hydrated {
        return false;
    }
    let scopes: Vec<String> = crate::servers::runtime::listed()
        .into_iter()
        .map(|l| l.key.as_str().to_owned())
        .collect();
    let now_ms = *s.now_ms;
    let next = {
        let r = s.kernel.slots.get(&crate::restore::RESTORE);
        reconcile(r.inbox_server_cutoffs.as_ref(), &scopes, now_ms)
    };
    if let Some(map) = next {
        s.kernel.slots.get_mut(&crate::restore::RESTORE).inbox_server_cutoffs = Some(map);
        return true;
    }
    false
}

/// Headless verification scene for `UP-365` (`opencode#67442`): sets a cutoff on the active
/// server so older settled sessions before the cutoff are hidden while a newer settled session
/// after the cutoff remains visible in Recent.
fn cutoff_scene(s: &mut App) {
    *s.layout = crate::layout_state::Shell::at_rest(TabLayout::Inbox);
    s.settings.tab_layout = TabLayout::Inbox;
    let now = *s.now_ms;
    let cutoff_at = now - 60_000;
    for (idx, info) in s.sessions.iter_mut().enumerate() {
        if idx == 0 {
            info.created = now - 30_000;
            info.updated = now - 10_000;
            info.idle = Some(now - 10_000);
        } else {
            info.created = now - 7_200_000;
            info.updated = now - 3_600_000;
            info.idle = Some(now - 3_600_000);
        }
    }
    let active = crate::servers::runtime::active(s).as_str().to_owned();
    let mut map = BTreeMap::new();
    map.insert(active, cutoff_at);
    map.insert(ServerKey::new("http://older.example:4096").as_str().to_owned(), 0);
    s.kernel.slots.get_mut(&crate::restore::RESTORE).inbox_server_cutoffs = Some(map);
}

/// The layout's test scene: Home with the fixture's sessions in the Inbox, one in each state.
fn layout_inbox_scene(s: &mut App) {
    *s.layout = crate::layout_state::Shell::at_rest(TabLayout::Inbox);
    s.settings.tab_layout = TabLayout::Inbox;
    let now = *s.now_ms;
    s.requests.insert(("ses_fx0003aaaaaaaaaaaaaaaaaa".into(), "que_fx0001".into()));
    for (id, busy) in [("ses_fx0006aaaaaaaaaaaaaaaaaa", 95_000), ("ses_fx0018aaaaaaaaaaaaaaaaaa", 12_000)] {
        if let Some(info) = s.sessions.iter_mut().find(|i| i.id == id) {
            info.busy = Some(now - busy);
        }
    }
    if let Some(info) = s.sessions.iter_mut().find(|i| i.id == "ses_fx0007aaaaaaaaaaaaaaaaaa") {
        info.outcome = Some("failed".into());
    }
}

rune_register::register!(crate::scenes::SCENE_LIST: crate::scenes::Scene = [
    ("layout-inbox", layout_inbox_scene),
    ("inbox-server-cutoff", cutoff_scene),
]);
