//! Export-time heap byte attribution for desktop stores, HTTP/TLS pools, and rewind recording
//! (`app.diag.rewind`, `app.restore`, `app.catalog`, `app.switcher`, `app.mentions`,
//! `app.search`, `app.add_menu`, `app.subagents.shells`, `app.panels.side`,
//! `app.panels.root_cache`, `app.browser.rpc_reconcile_scratch`, `app.net_trust.pools`,
//! `app.servers.http_agents`, `app.servers.snaps`, `app.session.flags`, `app.session.meta`,
//! `app.timeline.fx`, and `app.composer.attachments`).
//!
//! - Runs strictly on demand inside [`super::collect`] without touching `Tracked` cells.
//! - Reuses the parent `seen_bytes` pointer set so shared `Arc<str>` / `Arc<ModelRef>` /
//!   `Arc<[u8]>` / `Arc<OnceLock<...>>` handles never double-count against `app.sessions`,
//!   `app.projects`, `app.inbox`, `app.model.user_files`, `app.media.ref_bytes`,
//!   `app.net_trust`, `app.diagrams`, or `app.transcripts`.
//! - Emits `"app.diag.rewind"` only when the capture's own `memory_breakdown()` does not already
//!   report a positive `"rune.runtime.rewind"` gauge, keeping live and frozen exports consistent
//!   and preventing double-counting once upstream Rune adds a native rewind gauge.

use std::collections::HashSet;

use rune::Tracked;

use super::{
    attachment_heap_bytes, sat_sum, session_heap_bytes, string_set_bytes, table_bytes, vec_bytes,
};
use crate::App;

/// Appends disjoint, non-zero byte rows for unattributed desktop stores, HTTP/TLS pools, and
/// rewind recording.
pub(super) fn collect(
    app: &App,
    has_rune_rewind: bool,
    seen_bytes: &mut HashSet<usize>,
    push: &mut impl FnMut(&'static str, usize),
) {
    if !has_rune_rewind {
        push("app.diag.rewind", Tracked::untracked(&app.diag.glitch).estimated_bytes());
    }
    if let Some(restore) = app.kernel.slots.try_untracked(&crate::restore::RESTORE) {
        push("app.restore", restore.estimated_bytes_dedup(seen_bytes));
    }
    if let Some(catalog) = app.kernel.slots.try_untracked(&crate::session_catalog::CATALOG) {
        push("app.catalog", catalog.estimated_bytes());
    }
    if let Some(switcher) = app.kernel.slots.try_untracked(&crate::switcher::SWITCHER) {
        push("app.switcher", switcher.estimated_bytes(seen_bytes, session_heap_bytes));
    }
    push("app.mentions", crate::mentions::estimated_bytes(app, seen_bytes, session_heap_bytes));
    let search = crate::home_search::estimated_bytes(app, seen_bytes, session_heap_bytes)
        .saturating_add(crate::fulltext::estimated_bytes(app, seen_bytes, session_heap_bytes));
    push("app.search", search);
    if let Some(add_menu) = app.kernel.slots.try_untracked(&crate::add_menu::ADD_MENU) {
        push("app.add_menu", add_menu.estimated_bytes());
    }
    if let Some(shells) = app.kernel.slots.try_untracked(&crate::subagents::SHELLS) {
        push("app.subagents.shells", shells.heap_bytes());
    }
    if let Some(side) = app.kernel.slots.try_untracked(&crate::panels::SIDE) {
        push("app.panels.side", side_panel_bytes(side));
    }
    if let Some(root_cache) = app.kernel.slots.try_untracked(&crate::panels::PANEL_ROOT_CACHE) {
        push("app.panels.root_cache", root_cache.retained_bytes());
    }
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(rpc) = app.kernel.slots.try_untracked(&crate::browser::rpc::BROWSER_RPC) {
        push("app.browser.rpc_reconcile_scratch", rpc.reconcile_scratch_bytes());
    }
    push("app.net_trust.pools", net_trust::estimated_pool_bytes());
    push("app.servers.http_agents", server_http_agents_bytes(app, seen_bytes));
    push("app.servers.snaps", checkout_snaps_bytes(app, seen_bytes));
    if let Some(flags) = app.kernel.slots.try_untracked(&crate::session::meta::flags::FLAGS) {
        push("app.session.flags", flags.estimated_bytes());
    }
    push("app.session.meta", session_meta_bytes(app));
    push("app.timeline.fx", timeline_fx_bytes(app));
    push("app.composer.attachments", composer_attachments_bytes(app, seen_bytes));
}

fn server_http_agents_bytes(app: &App, seen_bytes: &mut HashSet<usize>) -> usize {
    let mut total = 0usize;
    for listed in crate::servers::runtime::listed() {
        total = total.saturating_add(listed.server.estimated_agent_bytes(seen_bytes));
    }
    if let Some(own) = crate::servers::runtime::own_server() {
        total = total.saturating_add(own.estimated_agent_bytes(seen_bytes));
    }
    if let crate::Source::Live { server, .. } = Tracked::untracked(&app.source) {
        total = total.saturating_add(server.estimated_agent_bytes(seen_bytes));
    }
    total
}

/// Approximate heap allocation backing one `rune::Live<T>` cell (`Rc<RefCell<LiveState<T>>>`).
const LIVE_ALLOC_BYTES: usize = 128;

/// Estimates heap bytes owned by `CheckoutState::snaps` across open tabs without subscribing any
/// reactive `Tracked` cells, deduplicating shared `Project` strings against `seen_bytes`.
fn checkout_snaps_bytes(app: &App, seen_bytes: &mut HashSet<usize>) -> usize {
    let _paused = rune::tracked::Paused::new();
    let mut seen_keys: HashSet<(&opencode_kit::servers::ServerKey, &str)> = HashSet::new();
    let mut snap_count = 0usize;
    let mut payload = 0usize;
    for tab in Tracked::untracked(&app.tabs) {
        if !seen_keys.insert((&tab.server, tab.id.as_str())) {
            continue;
        }
        let proj = app.checkout.project(&tab.server, &tab.id);
        let has_snap = proj.is_some()
            || app.checkout.known(&tab.server, &tab.id)
            || app.checkout.snap(&tab.server, &tab.id).is_some()
            || app.checkout.read_menu(&tab.server, &tab.id).is_some();
        if !has_snap {
            continue;
        }
        snap_count += 1;
        payload = payload.saturating_add(tab.id.len());
        if let Some(p) = proj {
            payload = payload.saturating_add(crate::inbox_model::project_heap_bytes(p, seen_bytes));
        }
    }
    if snap_count == 0 {
        return 0;
    }
    table_bytes::<(opencode_kit::servers::ServerKey, String), [usize; 12]>(
        snap_count.next_power_of_two(),
    )
    .saturating_add(payload)
}

/// Estimates heap bytes owned by `viewed::REPORTS` / `VIEWED_BUMPS` and active `RequestReads`.
fn session_meta_bytes(app: &App) -> usize {
    crate::session_viewed::estimated_bytes()
        .saturating_add(Tracked::untracked(&app.request_reads).estimated_bytes())
}

/// Estimates heap bytes owned by `app.timeline_fx` (excluding `app.timeline_fx.diagram`, already
/// reported under `"app.diagrams"`) plus `CODE_WRAP`: `Disclosures`, `Ends::{looks, follow,
/// far_sessions, saved, held}`, `Marks::{rows, sticky}`, `Working`, `LineReveal`, and
/// `CodeWrapState`.
fn timeline_fx_bytes(app: &App) -> usize {
    let expanded = Tracked::untracked(&app.timeline_fx.expanded);
    let mut disc_count = 0usize;
    let mut disc_keys = 0usize;
    let mut touched_keys: Vec<&str> = Vec::new();
    for (k, _) in expanded.touched() {
        disc_count += 1;
        disc_keys = disc_keys.saturating_add(k.capacity());
        touched_keys.push(k.as_str());
    }
    let disc_bytes = if disc_count > 0 {
        table_bytes::<String, [u64; 3]>(disc_count.next_power_of_two()).saturating_add(disc_keys)
    } else {
        0
    };

    let ends = Tracked::untracked(&app.timeline_fx.ends);
    let recall_sessions = ends.recall.sessions();
    let mut recall_bytes = if recall_sessions.is_empty() {
        0
    } else {
        // `Recall::marks` map plus `Ends::looks` (`5 * Live + 2 * Rc<Cell>` per recalled session).
        table_bytes::<String, std::rc::Rc<session_view::recall::Marks>>(
            recall_sessions.len().next_power_of_two(),
        )
        .saturating_add(table_bytes::<String, [usize; 7]>(
            recall_sessions.len().next_power_of_two(),
        ))
    };
    let mut recall_set: HashSet<&str> = HashSet::with_capacity(recall_sessions.len());
    for sid in &recall_sessions {
        recall_set.insert(sid.as_str());
        let marks = ends.recall.marks(sid);
        let visible = marks.visible();
        let mut drawn_rows = 0usize;
        let mut drawn_row_keys = 0usize;
        for k in &visible {
            if marks.drawn_and_target(k).is_some() {
                drawn_rows += 1;
                drawn_row_keys = drawn_row_keys.saturating_add(k.len());
            }
        }
        let rows_bytes = if drawn_rows > 0 {
            table_bytes::<String, [u64; 7]>(drawn_rows.next_power_of_two())
                .saturating_add(drawn_row_keys)
                .saturating_add(drawn_rows.saturating_mul(2 * LIVE_ALLOC_BYTES))
        } else {
            0
        };
        let mut sticky_count = 0usize;
        let mut sticky_keys = 0usize;
        for &k in &touched_keys {
            if k.strip_prefix(sid.as_str()).is_some_and(|r| r.starts_with(':'))
                || marks.is_header_stuck(k)
            {
                sticky_count += 1;
                sticky_keys = sticky_keys.saturating_add(k.len());
            }
        }
        let sticky_bytes = if sticky_count > 0 {
            table_bytes::<String, [u64; 5]>(sticky_count.next_power_of_two())
                .saturating_add(sticky_keys)
                .saturating_add(sticky_count.saturating_mul(2 * LIVE_ALLOC_BYTES))
        } else {
            0
        };
        // `Look` (`5 * Live + 2 * Rc<Cell>`) + `Marks` (`2 * Live + Rc<Cell>`).
        let look_bytes = sid.len().saturating_add(5 * LIVE_ALLOC_BYTES + 64);
        recall_bytes = recall_bytes
            .saturating_add(sid.len())
            .saturating_add(size_of::<session_view::recall::Marks>())
            .saturating_add(2 * LIVE_ALLOC_BYTES + 24)
            .saturating_add(visible.len().saturating_mul(size_of::<String>()))
            .saturating_add(sat_sum(visible.iter().map(String::len)))
            .saturating_add(rows_bytes)
            .saturating_add(sticky_bytes)
            .saturating_add(look_bytes);
    }

    // Deduplicated candidate sessions across recall, tabs, transcripts, running, and sessions list
    // for `Ends::{follow, far_sessions, saved, held}`, `Working`, and `LineReveal`.
    let mut cand_ids: HashSet<&str> = recall_set.clone();
    for tab in Tracked::untracked(&app.tabs) {
        if !tab.is_draft() {
            cand_ids.insert(tab.id.as_str());
        }
    }
    for sid in Tracked::untracked(&app.transcripts).keys() {
        cand_ids.insert(sid.as_str());
    }
    for sid in Tracked::untracked(&app.running) {
        cand_ids.insert(sid.as_str());
    }
    for info in Tracked::untracked(&app.sessions) {
        cand_ids.insert(info.id.as_str());
    }

    let working = Tracked::untracked(&app.timeline_fx.working);
    let line_hold = Tracked::untracked(&app.timeline_fx.line_hold);
    let drip_active = !line_hold.is_empty();

    let (mut follow_n, mut follow_k) = (0usize, 0usize);
    let (mut far_n, mut far_k) = (0usize, 0usize);
    let (mut saved_n, mut saved_k) = (0usize, 0usize);
    let (mut held_n, mut held_k) = (0usize, 0usize);
    let (mut since_n, mut since_k) = (0usize, 0usize);
    let (mut trans_n, mut trans_k) = (0usize, 0usize);
    let mut handoff_bytes = 0usize;
    let (mut drip_n, mut drip_k) = (0usize, 0usize);

    for &sid in &cand_ids {
        if !ends.at_end(sid) {
            follow_n += 1;
            follow_k = follow_k.saturating_add(sid.len());
        }
        if ends.is_far_untracked(sid) {
            far_n += 1;
            far_k = far_k.saturating_add(sid.len());
        }
        if let Some((row_key, _)) = ends.place(sid) {
            if ends.recall.place(sid).is_none() {
                saved_n += 1;
                saved_k = saved_k.saturating_add(sid.len()).saturating_add(row_key.len());
            } else if recall_set.contains(sid) {
                held_n += 1;
                held_k = held_k.saturating_add(sid.len()).saturating_add(row_key.len());
            }
        }
        if working.since(sid).is_some() {
            since_n += 1;
            since_k = since_k.saturating_add(sid.len());
        }
        if working.has_session_state(sid) {
            trans_n += 1;
            trans_k = trans_k.saturating_add(sid.len());
        }
        if let Some(rk) = working.settling_row_key(sid) {
            handoff_bytes = handoff_bytes.saturating_add(sid.len()).saturating_add(rk.len());
        }
        if drip_active && line_hold.session_stamp(sid) != 0 {
            drip_n += 1;
            drip_k = drip_k.saturating_add(sid.len());
        }
    }

    let ends_maps = (if follow_n > 0 {
        table_bytes::<String, [u64; 2]>(follow_n.next_power_of_two()).saturating_add(follow_k)
    } else {
        0
    })
    .saturating_add(if far_n > 0 {
        table_bytes::<String, ()>(far_n.next_power_of_two()).saturating_add(far_k)
    } else {
        0
    })
    .saturating_add(if saved_n > 0 {
        table_bytes::<String, (String, f32)>(saved_n.next_power_of_two()).saturating_add(saved_k)
    } else {
        0
    })
    .saturating_add(if held_n > 0 {
        table_bytes::<String, (String, f32)>(held_n.next_power_of_two()).saturating_add(held_k)
    } else {
        0
    });

    let working_bytes = size_of::<session_view::working::Working>()
        .saturating_add(4 * LIVE_ALLOC_BYTES)
        .saturating_add(handoff_bytes)
        .saturating_add(if since_n > 0 {
            table_bytes::<String, f64>(since_n.next_power_of_two()).saturating_add(since_k)
        } else {
            0
        })
        .saturating_add(if trans_n > 0 {
            table_bytes::<String, u64>(trans_n.next_power_of_two()).saturating_add(trans_k)
        } else {
            0
        });

    let line_reveal_bytes = size_of::<session_view::line_reveal::Hold>().saturating_add(
        if drip_n > 0 {
            table_bytes::<String, usize>(drip_n.next_power_of_two())
                .saturating_add(drip_k)
                .saturating_add(drip_n.saturating_mul(256))
        } else {
            0
        },
    );

    let code_wrap_bytes = app
        .kernel
        .slots
        .try_untracked(&crate::app::CODE_WRAP)
        .map_or(0, |cw| cw.estimated_bytes());

    disc_bytes
        .saturating_add(recall_bytes)
        .saturating_add(ends_maps)
        .saturating_add(working_bytes)
        .saturating_add(line_reveal_bytes)
        .saturating_add(code_wrap_bytes)
}

/// Estimates heap bytes owned by the composer attachment queue and plugin attachment registry,
/// excluding `attach.store` (`MediaStore`, already reported under `app.media.*`) and deduplicating
/// inline `Arc<[u8]>` blobs against `seen_bytes`.
fn composer_attachments_bytes(app: &App, seen_bytes: &mut HashSet<usize>) -> usize {
    let queue = Tracked::untracked(app.composer_ext.attach.queue_tracked());
    let mut total = vec_bytes(&queue.files)
        .saturating_add(sat_sum(
            queue.files.iter().map(|att| attachment_heap_bytes(att, seen_bytes)),
        ))
        .saturating_add(vec_bytes(&queue.paths))
        .saturating_add(vec_bytes(&queue.context))
        .saturating_add(vec_bytes(&queue.echoes));
    for p in &queue.paths {
        total = total
            .saturating_add(p.name.capacity())
            .saturating_add(p.mime.capacity())
            .saturating_add(p.path.capacity())
            .saturating_add(vec_bytes(&p.mentions))
            .saturating_add(sat_sum(p.mentions.iter().map(|m| m.text.capacity())));
    }
    for c in &queue.context {
        total = total.saturating_add(c.path.capacity());
    }
    if let crate::attachments::uploads::Uploads::Uploading(list) = &queue.uploads {
        total = total.saturating_add(vec_bytes(list));
        for u in list {
            total = total
                .saturating_add(u.id.capacity())
                .saturating_add(u.name.capacity())
                .saturating_add(u.mime.capacity());
        }
    }
    for (s, id, text) in &queue.echoes {
        total = total
            .saturating_add(s.capacity())
            .saturating_add(id.capacity())
            .saturating_add(text.capacity());
    }
    if let Some(store) = app
        .kernel
        .slots
        .try_untracked(&crate::plugin_host::services::composer_state::COMPOSER_ATTACHMENTS)
    {
        total = total
            .saturating_add(table_bytes::<String, (String, u64)>(store.id_to_entry.capacity()))
            .saturating_add(sat_sum(
                store
                    .id_to_entry
                    .iter()
                    .map(|(id, (owner, _))| id.capacity().saturating_add(owner.capacity())),
            ));
        if let Ok(added) = store.in_flight_added.try_borrow() {
            total = total
                .saturating_add(table_bytes::<String, String>(added.capacity()))
                .saturating_add(sat_sum(
                    added.iter().map(|(k, v)| k.capacity().saturating_add(v.capacity())),
                ));
        }
        if let Ok(removed) = store.in_flight_removed.try_borrow() {
            total = total
                .saturating_add(table_bytes::<(String, String), ()>(removed.capacity()))
                .saturating_add(sat_sum(
                    removed.iter().map(|(p, id)| p.capacity().saturating_add(id.capacity())),
                ));
        }
    }
    total
}

fn opt_cap(s: Option<&String>) -> usize {
    s.map_or(0, String::capacity)
}

fn compact_drag_bytes(drag: &crate::panels::width::CompactDrag) -> usize {
    use crate::panels::width::CompactDrag;
    match drag {
        CompactDrag::Idle => 0,
        CompactDrag::Armed { session_id, panel_key } | CompactDrag::Promoted { session_id, panel_key } => {
            session_id.capacity().saturating_add(panel_key.capacity())
        }
    }
}

fn side_panel_bytes(side: &crate::panels::SideState) -> usize {
    use crate::panels::{EmptySpan, SessionPane, SessionSideState, SideMenu};
    let mut total = table_bytes::<String, SessionSideState>(side.sessions.capacity())
        .saturating_add(vec_bytes(&side.closed_order))
        .saturating_add(sat_sum(side.closed_order.iter().map(String::capacity)))
        .saturating_add(string_set_bytes(&side.shared_mounted))
        .saturating_add(vec_bytes(&side.adding))
        .saturating_add(table_bytes::<SessionPane, String>(side.chosen_new_tab.capacity()))
        .saturating_add(sat_sum(side.chosen_new_tab.values().map(String::capacity)))
        .saturating_add(table_bytes::<(String, String), ()>(side.compact.active.capacity()))
        .saturating_add(sat_sum(side.compact.active.iter().map(|(s, k)| s.capacity().saturating_add(k.capacity()))))
        .saturating_add(compact_drag_bytes(&side.compact.bottom_drag))
        .saturating_add(compact_drag_bytes(&side.compact.chat_drag));
    if let EmptySpan::Within { session } = &side.empty_span {
        total = total.saturating_add(session.capacity());
    }
    if let SideMenu::Tab { key, .. } = &side.menu {
        total = total.saturating_add(key.capacity());
    }
    for e in &side.adding {
        total = total
            .saturating_add(e.id.capacity())
            .saturating_add(e.session_id.capacity())
            .saturating_add(opt_cap(e.over.as_ref()));
    }
    for (sid, st) in &side.sessions {
        let tabs = &st.tab_state.tabs;
        total = total
            .saturating_add(sid.capacity())
            .saturating_add(opt_cap(st.tab_state.preview.as_ref()))
            .saturating_add(opt_cap(tabs.active.as_ref()))
            .saturating_add(vec_bytes(&tabs.all))
            .saturating_add(sat_sum(tabs.all.iter().map(String::capacity)))
            .saturating_add(table_bytes::<String, SessionPane>(tabs.panes.capacity()))
            .saturating_add(sat_sum(tabs.panes.keys().map(String::capacity)))
            .saturating_add(table_bytes::<SessionPane, String>(tabs.selected.capacity()))
            .saturating_add(sat_sum(tabs.selected.values().map(String::capacity)))
            .saturating_add(vec_bytes(&st.closed));
        for c in &st.closed {
            total = total
                .saturating_add(c.key.capacity())
                .saturating_add(c.title.capacity())
                .saturating_add(opt_cap(c.icon_name.as_ref()))
                .saturating_add(opt_cap(c.file.as_ref()))
                .saturating_add(opt_cap(c.detail.as_ref()))
                .saturating_add(opt_cap(c.data.as_ref()));
        }
    }
    total
}
