//! Narrow untracked session/transcript/subagent stamps for the session page regions.

use crate::App;

/// Per-session stamp of running shells owned by `shown` (or its descendants) and their followed
/// shell console output version so shell activity in Session B changes zero bits for Session A.
pub(super) fn running_shells_stamp(s: &App, shown: &str) -> (bool, u64) {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let on = s.settings.timeline_tiles();
    let shells = s.kernel.slots.untracked(&crate::subagents::SHELLS);
    let _paused = rune::tracked::Paused::new();
    let mut sum = 0u64;
    let mut followed = false;
    for sh in shells.running() {
        if sh.session != shown && !s.descends(&sh.session, shown) {
            continue;
        }
        if shells.follow.output(&sh.id).is_some() {
            followed = true;
        }
        if on {
            let mut h = DefaultHasher::new();
            sh.id.hash(&mut h);
            sum = sum.wrapping_add(h.finish());
        }
    }
    if on
        && let Some(tracker) = shells.jobs.get(opencode_feature_subagents::SubagentsHost::server_scope(s))
    {
        for j in tracker.running() {
            if let opencode_kit::model::JobKind::Shell { shell_id, .. } = &j.kind
                && (j.session_id == shown || s.descends(&j.session_id, shown))
                && !shells.running().iter().any(|sh| sh.id == *shell_id)
            {
                if shells.follow.output(shell_id).is_some() {
                    followed = true;
                }
                let mut h = DefaultHasher::new();
                shell_id.hash(&mut h);
                sum = sum.wrapping_add(h.finish());
            }
        }
    }
    if followed {
        let mut h = DefaultHasher::new();
        (sum, shells.follow.version()).hash(&mut h);
        sum = h.finish();
    }
    (on, sum)
}

/// Narrow structural session stamp covering everything rendered by `timeline-area`,
/// `timeline-fade`, `composer-dock`, and non-cost `session-header` chrome for `id`, explicitly
/// excluding `SessionInfo.cost` and token usage (and excluding `updated` for root sessions) so
/// `session.usage.updated` ticks invalidate only `session-header-context`.
pub(crate) fn session_chrome_stamp(s: &App, id: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::hash::DefaultHasher::new();
    let info = s.session_untracked(id);
    let busy = s.session_busy(id);
    let executing = s.session_executing(id);
    let dir = s.queue.starts.directory(id).or_else(|| info.map(|i| i.directory.as_str()));
    let generating = s
        .kernel
        .slots
        .get(&crate::session_menu::MENUS)
        .generating(crate::servers::runtime::active(s), id);
    (id, info.is_some(), dir, busy, executing, generating).hash(&mut h);
    if let Some(i) = info {
        let model = i.model.as_deref();
        let proj_id = crate::plugin_host::services::session::session_project_id(s, i);
        // Subagent status bar (`subagents::reply::status_line`) displays outcome, elapsed duration
        // (`busy`/`idle`/`created`/`updated`), and fallback transcript model when `info.model` is unset.
        let subagent_dock = i.parent.is_some().then(|| {
            (
                s.subtree_running(&i.id),
                i.outcome_str(),
                i.busy,
                i.idle,
                i.created,
                i.updated,
                model.is_none_or(|m| m.id.is_empty()).then(|| s.own_transcript_version(&i.id)),
            )
        });
        (
            &*i.title,
            i.parent.as_deref(),
            i.project.as_str(),
            proj_id,
            i.revert(),
            i.archived(),
            i.agent.as_str(),
            model.map(|m| (m.provider.as_str(), m.id.as_str(), m.variant.as_str())),
            subagent_dock,
        )
            .hash(&mut h);
        super::super::header::hash_ancestors(s, i, &mut h);
    }
    h.finish()
}

/// Narrow stamp of descendant subagent `SessionInfo` fields read by `AgentRowsHost::session_info`
/// and subagent rows (`title`, `agent`, `revert`, `outcome_str`, `busy`, `idle`, `created`,
/// `updated`) for `shown`. Caches descendant indices per `(sessions_cell_id, lineage, shown)` so
/// sessions without subagents return `0` in O(1) and unrelated background session metadata ticks
/// never rebuild `timeline-area` or `timeline-fade`.
pub(super) fn subagent_children_stamp(s: &App, shown: &str, lineage: (u64, u64)) -> u64 {
    use std::hash::{Hash, Hasher};
    struct CacheEntry {
        lineage: (u64, u64),
        shown: String,
        indices: Vec<usize>,
    }
    const CAP: usize = 4;
    thread_local! {
        static CACHE: std::cell::RefCell<std::collections::VecDeque<CacheEntry>> =
            const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
    }
    let sessions = rune::Tracked::untracked(&s.sessions);
    CACHE.with_borrow_mut(|entries| {
        let pos = entries.iter().position(|e| e.shown == shown && e.lineage.0 == lineage.0);
        let idx = match pos {
            Some(i) if entries[i].lineage == lineage => i,
            existing => {
                let mut indices = Vec::new();
                for (i, info) in sessions.iter().enumerate() {
                    if info.parent.is_some()
                        && info.id.as_str() != shown
                        && (info.parent.as_deref() == Some(shown) || s.descends(&info.id, shown))
                    {
                        indices.push(i);
                    }
                }
                indices.shrink_to_fit();
                if let Some(i) = existing {
                    entries[i].lineage = lineage;
                    entries[i].indices = indices;
                    i
                } else {
                    if entries.len() >= CAP {
                        entries.pop_front();
                    }
                    entries.push_back(CacheEntry { lineage, shown: shown.to_owned(), indices });
                    entries.len() - 1
                }
            }
        };
        let kids = &entries[idx].indices;
        if kids.is_empty() {
            return 0;
        }
        let agent_rows = s.kernel.slots.untracked(&crate::agent_rows::AGENT_ROWS);
        let mut h = std::hash::DefaultHasher::new();
        kids.len().hash(&mut h);
        for &i in kids {
            if let Some(info) = sessions.get(i) {
                (
                    info.id.as_str(),
                    &*info.title,
                    info.agent.as_str(),
                    info.revert(),
                    info.outcome_str(),
                    info.busy,
                    info.idle,
                    info.created,
                    info.updated,
                    agent_rows.child_stamp(&info.id),
                    agent_rows.is_child_running(&info.id).then(|| agent_rows.polled_ms()),
                )
                    .hash(&mut h);
            }
        }
        h.finish()
    })
}

/// Narrow stamp of non-descendant sessions referenced directly by `shown`'s transcript or pending
/// inbox items (`@session:ses_…` mentions, inline `ses_…` chips, fork-copied subagent tool call
/// `subagent_session()` IDs, and finished-notice child IDs). Incrementally scans changed messages
/// via `transcript_changed_from` and tracks per-part append cursors on the trailing streaming
/// assistant step so steady deltas inspect only the newly appended suffix (+48 B boundary overlap);
/// returns `0` in O(1) when no cross-session links exist and falls back on >64 refs.
pub(super) fn transcript_refs_stamp(s: &App, shown: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    use opencode_kit::model::{Message, NoticeKind, Part};
    #[derive(Clone, Copy)]
    struct TailCursor {
        part_idx: u32,
        part_gen: u64,
        append_epoch: u64,
        scanned_bytes: usize,
    }
    struct RefCacheEntry {
        t_cell_id: u64,
        shown: String,
        own_ver: u64,
        msg_len: usize,
        overflow: bool,
        ids: Vec<String>,
        tail_msg_id: String,
        tail_cursors: Vec<TailCursor>,
    }
    const CAP: usize = 4;
    const MAX_IDS: usize = 64;
    // Covers `@session:ses_` (13 B) + max 32 B id body + preceding UTF-8 boundary char.
    const OVERLAP_BYTES: usize = 48;
    thread_local! {
        static REF_CACHE: std::cell::RefCell<std::collections::VecDeque<RefCacheEntry>> =
            const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
    }
    fn scan_window_start(text: &str, prev_len: usize) -> usize {
        let mut win = text.floor_char_boundary(prev_len.saturating_sub(OVERLAP_BYTES));
        // Walk back past any ASCII alphanumeric run and `@session:` / `ses_` prefix so an
        // arbitrarily long `@session:ses_<alnum+>` mention is never split across a delta.
        let bytes = text.as_bytes();
        while win > 0 && bytes[win - 1].is_ascii_alphanumeric() {
            win -= 1;
        }
        text.floor_char_boundary(win.saturating_sub(16))
    }
    fn push_id(ids: &mut Vec<String>, overflow: &mut bool, shown: &str, sid: &str) {
        if *overflow || sid.is_empty() || sid == shown || ids.iter().any(|x| x == sid) {
            return;
        }
        if ids.len() >= MAX_IDS {
            *overflow = true;
            ids.clear();
            ids.shrink_to_fit();
        } else {
            ids.push(sid.to_owned());
        }
    }
    fn scan_text(ids: &mut Vec<String>, overflow: &mut bool, shown: &str, text: &str) {
        if *overflow || !text.contains("ses_") {
            return;
        }
        for (_, sid) in opencode_kit::mention::session_tokens(text) {
            push_id(ids, overflow, shown, sid);
        }
        for (_, sid) in opencode_kit::mention::find_session_ids(text) {
            push_id(ids, overflow, shown, sid);
        }
    }
    fn hash_ref(s: &App, sid: &str, h: &mut std::hash::DefaultHasher) {
        let agent_rows = s.kernel.slots.untracked(&crate::agent_rows::AGENT_ROWS);
        (sid, agent_rows.child_stamp(sid), agent_rows.is_child_running(sid).then(|| agent_rows.polled_ms())).hash(h);
        if let Some(i) = s.session_untracked(sid) {
            (
                true,
                &*i.title,
                i.agent.as_str(),
                i.revert(),
                i.archived(),
                i.outcome_str(),
                (i.busy, i.idle, i.created, i.updated, i.directory.as_str(), i.project.as_str()),
            )
                .hash(h);
        } else {
            false.hash(h);
        }
    }
    let t_cell_id = rune::Tracked::id(&s.transcripts);
    let own_ver = s.own_transcript_version(shown);
    let transcript = rune::Tracked::untracked(&s.transcripts).get(shown);
    let inbox = rune::Tracked::untracked(&s.inboxes).get(shown);
    let mut inbox_ids: Vec<&str> = Vec::new();
    if let Some(ib) = inbox {
        for item in &ib.items {
            if item.text.contains("ses_") {
                for (_, sid) in opencode_kit::mention::session_tokens(&item.text) {
                    if sid != shown && !inbox_ids.contains(&sid) {
                        inbox_ids.push(sid);
                    }
                }
                for (_, sid) in opencode_kit::mention::find_session_ids(&item.text) {
                    if sid != shown && !inbox_ids.contains(&sid) {
                        inbox_ids.push(sid);
                    }
                }
            }
        }
        for notice in ib.waiting_notices() {
            if let NoticeKind::Finished(f) = &notice.kind
                && let Some(cid) = f.child.as_deref()
                && cid != shown
                && !inbox_ids.contains(&cid)
            {
                inbox_ids.push(cid);
            }
        }
    }
    REF_CACHE.with_borrow_mut(|entries| {
        let (overflow, ids_ref): (bool, &[String]) = if let Some(t) = transcript {
            let pos = entries.iter().position(|e| e.shown == shown && e.t_cell_id == t_cell_id);
            let idx = match pos {
                Some(i) if entries[i].own_ver == own_ver && entries[i].msg_len == t.messages.len() => i,
                existing => {
                    let from = existing
                        .filter(|&i| t.messages.len() >= entries[i].msg_len)
                        .and_then(|i| s.transcript_changed_from(shown, entries[i].own_ver))
                        .unwrap_or(0);
                    let idx = match existing {
                        Some(i) => {
                            if from == 0 {
                                entries[i].ids.clear();
                                entries[i].overflow = false;
                                entries[i].tail_msg_id.clear();
                                entries[i].tail_cursors.clear();
                            }
                            i
                        }
                        None => {
                            if entries.len() >= CAP {
                                entries.pop_front();
                            }
                            entries.push_back(RefCacheEntry {
                                t_cell_id,
                                shown: shown.to_owned(),
                                own_ver: 0,
                                msg_len: 0,
                                overflow: false,
                                ids: Vec::new(),
                                tail_msg_id: String::new(),
                                tail_cursors: Vec::new(),
                            });
                            entries.len() - 1
                        }
                    };
                    let entry = &mut entries[idx];
                    let last_mi = t.messages.len().checked_sub(1);
                    let start = from.min(t.messages.len());
                    let reuse_tail = last_mi.is_some_and(|tail| {
                        start == tail
                            && t.messages.len() == entry.msg_len
                            && !entry.tail_msg_id.is_empty()
                            && t.messages[tail].id() == entry.tail_msg_id
                    });
                    if !reuse_tail && start < t.messages.len() {
                        entry.tail_msg_id.clear();
                        entry.tail_cursors.clear();
                    }
                    for (off, msg) in t.messages[start..].iter().enumerate() {
                        if entry.overflow {
                            entry.tail_cursors.clear();
                            break;
                        }
                        let mi = start + off;
                        match msg {
                            Message::User { text, .. } => { if text.may_have_session_id() { text.with_str(|s| scan_text(&mut entry.ids, &mut entry.overflow, shown, s)); } }
                            Message::Assistant(a) if last_mi == Some(mi) => {
                                if !reuse_tail || a.parts.len() < entry.tail_cursors.len() {
                                    entry.tail_msg_id.clear();
                                    entry.tail_msg_id.push_str(&a.id);
                                    entry.tail_cursors.clear();
                                }
                                for (pi, part) in a.parts.iter().enumerate() {
                                    if entry.overflow {
                                        entry.tail_cursors.clear();
                                        break;
                                    }
                                    let part_gen = a.part_gen(pi).map_or(0, std::num::NonZeroU64::get);
                                    let prev = entry.tail_cursors.get(pi).copied().filter(|c| c.part_idx == pi as u32);
                                    if let Some(c) = prev
                                        && part_gen != 0
                                        && c.part_gen == part_gen
                                    {
                                        continue;
                                    }
                                    let next_cursor = match part {
                                        Part::Text { text } => {
                                            let epoch = t.text_append_proof(mi, pi).map_or(0, |p| p.epoch.get());
                                            if let Some(live) = text.as_live_str() {
                                                if let Some(c) = prev
                                                    && epoch != 0
                                                    && c.append_epoch == epoch
                                                    && live.len() >= c.scanned_bytes
                                                {
                                                    let win = scan_window_start(live, c.scanned_bytes);
                                                    if live[win..].contains("ses_") {
                                                        scan_text(&mut entry.ids, &mut entry.overflow, shown, live);
                                                    }
                                                } else {
                                                    scan_text(&mut entry.ids, &mut entry.overflow, shown, live);
                                                }
                                                TailCursor { part_idx: pi as u32, part_gen, append_epoch: epoch, scanned_bytes: live.len() }
                                            } else {
                                                if text.may_have_session_id() {
                                                    scan_text(&mut entry.ids, &mut entry.overflow, shown, &text.as_cow());
                                                }
                                                TailCursor { part_idx: pi as u32, part_gen, append_epoch: 0, scanned_bytes: 0 }
                                            }
                                        }
                                        Part::Reasoning { text, .. } => {
                                            let epoch = t.reasoning_append_proof(mi, pi).map_or(0, |p| p.epoch.get());
                                            if let Some(live) = text.as_live_str() {
                                                if let Some(c) = prev
                                                    && epoch != 0
                                                    && c.append_epoch == epoch
                                                    && live.len() >= c.scanned_bytes
                                                {
                                                    let win = scan_window_start(live, c.scanned_bytes);
                                                    if live[win..].contains("ses_") {
                                                        scan_text(&mut entry.ids, &mut entry.overflow, shown, live);
                                                    }
                                                } else {
                                                    scan_text(&mut entry.ids, &mut entry.overflow, shown, live);
                                                }
                                                TailCursor { part_idx: pi as u32, part_gen, append_epoch: epoch, scanned_bytes: live.len() }
                                            } else {
                                                if text.may_have_session_id() {
                                                    scan_text(&mut entry.ids, &mut entry.overflow, shown, &text.as_cow());
                                                }
                                                TailCursor { part_idx: pi as u32, part_gen, append_epoch: 0, scanned_bytes: 0 }
                                            }
                                        }
                                        Part::Tool(tool) => {
                                            if let Some(sid) = tool.payload.summary().subagent_session() {
                                                push_id(&mut entry.ids, &mut entry.overflow, shown, sid);
                                            }
                                            TailCursor { part_idx: pi as u32, part_gen, append_epoch: 0, scanned_bytes: 0 }
                                        }
                                    };
                                    if pi < entry.tail_cursors.len() {
                                        entry.tail_cursors[pi] = next_cursor;
                                    } else {
                                        entry.tail_cursors.push(next_cursor);
                                    }
                                }
                            }
                            Message::Assistant(a) => {
                                for part in &a.parts {
                                    match part {
                                        Part::Text { text } => {
                                            if text.may_have_session_id() {
                                                scan_text(&mut entry.ids, &mut entry.overflow, shown, &text.as_cow());
                                            }
                                        }
                                        Part::Reasoning { text, .. } => {
                                            if text.may_have_session_id() {
                                                scan_text(&mut entry.ids, &mut entry.overflow, shown, &text.as_cow());
                                            }
                                        }
                                        Part::Tool(tool) => {
                                            if let Some(sid) = tool.payload.summary().subagent_session() {
                                                push_id(&mut entry.ids, &mut entry.overflow, shown, sid);
                                            }
                                        }
                                    }
                                }
                            }
                            Message::Note { step, .. } => {
                                for part in &step.parts {
                                    if let Part::Tool(tool) = part
                                        && let Some(sid) = tool.payload.summary().subagent_session()
                                    {
                                        push_id(&mut entry.ids, &mut entry.overflow, shown, sid);
                                    }
                                }
                            }
                            Message::Notice(n) => {
                                if let NoticeKind::Finished(f) = &n.kind
                                    && let Some(cid) = f.child.as_deref()
                                {
                                    push_id(&mut entry.ids, &mut entry.overflow, shown, cid);
                                }
                            }
                            Message::Compaction(_) => {}
                        }
                    }
                    entry.own_ver = own_ver;
                    entry.msg_len = t.messages.len();
                    idx
                }
            };
            (entries[idx].overflow, entries[idx].ids.as_slice())
        } else {
            (false, &[])
        };
        if overflow {
            let mut h = std::hash::DefaultHasher::new();
            (true, crate::session_cost::sessions_structural_version(s)).hash(&mut h);
            return h.finish();
        }
        if ids_ref.is_empty() && inbox_ids.is_empty() {
            return 0;
        }
        let mut h = std::hash::DefaultHasher::new();
        false.hash(&mut h);
        for sid in ids_ref {
            hash_ref(s, sid, &mut h);
        }
        for sid in inbox_ids {
            if !ids_ref.iter().any(|x| x == sid) {
                hash_ref(s, sid, &mut h);
            }
        }
        h.finish()
    })
}

/// Narrow per-session stamp covering every untracked `TimelineHost` state read inside
/// `timeline-fade-{shown}` and its memoized virtual rows (`expanded`, `copied`, `working`,
/// `line_hold`, `diagram`, `media_store`, `ends` `at_end`/`due`, `stops`, `starts`, liveness,
/// `pending`, `inboxes`, `turn_diffs`, `opening` partial output, `CODE_WRAP`, `FIND`, `REWIND`,
/// `QUOTE`, `AGENT_HOVER`, `tool_open`, `background`, `unsent`, and `QUESTION` secret drafts).
///
/// Computed outside `session-content-*`, `timeline-area`, and `timeline-fade-*` so toggling a
/// disclosure, copying, streaming, or scrolling in Tab B changes zero bits for resident Tab A
/// while any change in the displayed session immediately invalidates its own region.
pub(super) fn timeline_fx_stamp(s: &App, shown: &str) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut h = DefaultHasher::new();

    let expanded = rune::Tracked::untracked(&s.timeline_fx.expanded).session_stamp(shown);
    let copied = rune::Tracked::untracked(&s.timeline_fx.copied).session_stamp(shown);
    let working = rune::Tracked::untracked(&s.timeline_fx.working).session_stamp(shown);
    let line_hold = rune::Tracked::untracked(&s.timeline_fx.line_hold).session_stamp(shown);
    let diagram_open = rune::Tracked::untracked(&s.timeline_fx.diagram).open_id();
    let (media_id, media_content) = session_media_content_stamp(s, shown);
    let ends = rune::Tracked::untracked(&s.timeline_fx.ends);
    let due = ends.due(shown);

    let stops = rune::Tracked::untracked(&s.stops);
    let (stopped, stop_pending) = (stops.has(shown), stops.pending(shown));
    let start_label = rune::Tracked::untracked(&s.queue.starts).status(shown);

    let (live, executing, waiting, awaited, pending_stamp, has_secret_form) = {
        let _paused = rune::tracked::Paused::new();
        let family = s.pending_for(shown);
        let mut ph = DefaultHasher::new();
        family.len().hash(&mut ph);
        let mut secret = false;
        for p in &family {
            (p.id(), p.session(), std::mem::discriminant(*p)).hash(&mut ph);
            if matches!(p, opencode_kit::model::Pending::Form { .. }) {
                secret = true;
            }
        }
        (
            session_view::TimelineHost::is_session_live(s, shown),
            session_view::TimelineHost::is_session_executing(s, shown),
            session_view::TimelineHost::session_waiting(s, shown),
            session_view::TimelineHost::subagents_awaited(s, shown),
            if family.is_empty() { 0 } else { ph.finish() },
            secret,
        )
    };
    // `timeline-fade` only depends on `at_end` during unprojected tail slicing or active `Working`;
    // gating to `live || !fully_projected` keeps 1 px bottom crossings on settled transcripts at 0
    // invalidated `fade_inputs` bits.
    let fully_projected = session_view::timeline::is_fully_projected(s, shown);
    let at_end = (live || !fully_projected) && ends.at_end(shown);

    let inbox_stamp = match rune::Tracked::untracked(&s.inboxes).get(shown) {
        None => 0u64,
        Some(ib) => {
            let mut ih = DefaultHasher::new();
            (ib.synced, ib.compaction.as_deref(), ib.items.len()).hash(&mut ih);
            for item in &ib.items {
                (&item.id, &item.text, std::mem::discriminant(&item.delivery), item.files.len()).hash(&mut ih);
            }
            for n in ib.waiting_notices() {
                (n.id.as_str(), std::mem::discriminant(&n.kind)).hash(&mut ih);
            }
            ih.finish()
        }
    };

    let turn_diffs = rune::Tracked::untracked(&s.turn_diffs).session_stamp(shown);
    let partial_len = rune::Tracked::untracked(&s.opening)
        .as_ref()
        .filter(|o| o.id == shown)
        .and_then(|o| o.partial())
        .map(str::len);
    let code_wrap = s.kernel.slots.untracked(&crate::app::CODE_WRAP).session_stamp(shown);
    let find_ver = match &s.kernel.slots.untracked(&crate::find::FIND).state {
        crate::find::State::Open(open) if open.session == shown => s.kernel.slots.version(&crate::find::FIND),
        _ => 0,
    };
    let tool_open_stamp = rune::Tracked::untracked(&s.workspace_panes.tool_open)
        .as_ref()
        .filter(|o| o.session == shown)
        .map(|o| {
            let _paused = rune::tracked::Paused::new();
            (o.step.as_str(), o.tab.as_str(), s.tool_step_showing(&o.step))
        });
    let rewind_menu = s
        .kernel
        .slots
        .untracked(&crate::rewind::REWIND)
        .menu
        .as_ref()
        .filter(|(sid, _)| sid == shown)
        .map(|(_, mid)| mid.as_str());
    let quote_more = crate::quote::more_session_stamp(s, shown);
    let agent_hover = s
        .kernel
        .slots
        .untracked(&crate::app::AGENT_HOVER)
        .as_ref()
        .filter(|(sid, _)| sid.is_empty() || sid == shown)
        .map(|(_, call)| call.as_str());
    let bg_hint = session_view::TimelineHost::turn_tail_extra_version(s, shown);
    let unsent = {
        let log = rune::Tracked::untracked(&s.unsent);
        if log.has_unresolved_for_session(shown) || log.latest_for_session(shown).is_some() {
            rune::Tracked::version(&s.unsent)
        } else {
            0
        }
    };
    let secret_ver = if has_secret_form {
        s.kernel.slots.version(&crate::question::QUESTION)
    } else {
        0
    };
    let agent_rows_live = live.then(|| {
        let ar = s.kernel.slots.untracked(&crate::agent_rows::AGENT_ROWS);
        (ar.polled_ms(), ar.called.len())
    });

    (
        (expanded, copied, working, line_hold, diagram_open),
        (media_id, media_content, at_end, due),
        (stopped, stop_pending, start_label, live, executing, waiting, awaited, pending_stamp),
        (inbox_stamp, turn_diffs, partial_len, code_wrap, find_ver),
        (tool_open_stamp, rewind_menu, quote_more, agent_hover, bg_hint, unsent, secret_ver, agent_rows_live),
    )
        .hash(&mut h);
    h.finish()
}

const MEDIA_FILES: u8 = 1 << 0;
const MEDIA_MD: u8 = 1 << 1;
const MEDIA_RICH: u8 = 1 << 2;

/// Per-session `MediaStore` content stamp: classifies which media channels `shown` can read
/// (cached per `(transcripts_cell_id, shown, own_ver, prompt_extras_gen, transcript_media)`) and
/// returns `(0, 0)` when `shown` has no media candidates so unrelated media loads, playback, or
/// lightbox toggles in Session B change zero bits in Session A.
fn session_media_content_stamp(s: &App, shown: &str) -> (u64, u64) {
    use opencode_kit::model::{Message, Part, prompt_extras_generation, user_files};
    use std::hash::{DefaultHasher, Hash, Hasher};

    struct CacheEntry {
        transcripts_id: u64,
        shown: String,
        own_ver: u64,
        extras_gen: u64,
        transcript_media: bool,
        kinds: u8,
    }
    const CAP: usize = 8;
    thread_local! {
        static CACHE: std::cell::RefCell<std::collections::VecDeque<CacheEntry>> =
            const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
    }

    let transcripts_id = rune::Tracked::id(&s.transcripts);
    let own_ver = s.own_transcript_version(shown);
    let extras_gen = prompt_extras_generation();
    let transcript_media = s.settings.transcript_media();
    let mut kinds = CACHE.with_borrow_mut(|entries| {
        if let Some(pos) = entries.iter().position(|e| {
            e.transcripts_id == transcripts_id
                && e.shown == shown
                && e.own_ver == own_ver
                && e.extras_gen == extras_gen
                && e.transcript_media == transcript_media
        }) {
            return entries[pos].kinds;
        }
        let mut flags = 0u8;
        if let Some(t) = rune::Tracked::untracked(&s.transcripts).get(shown) {
            for m in &t.messages {
                match m {
                    Message::User { id, text } => {
                        if !user_files(id).is_empty() {
                            flags |= MEDIA_FILES;
                        }
                        if text.may_have_image()
                            || text.may_have_url()
                            || text.with_str(|b| b.contains("www."))
                        {
                            flags |= MEDIA_MD;
                        }
                    }
                    Message::Assistant(a) => {
                        for part in &a.parts {
                            match part {
                                Part::Text { text } => {
                                    if text.may_have_image() || text.may_have_url() {
                                        flags |= MEDIA_MD;
                                    }
                                    if transcript_media
                                        && (flags & MEDIA_RICH == 0)
                                        && (text.may_have_url()
                                            || (text.may_have_tick()
                                                && text.with_str(|b| {
                                                    !session_view::media::parse::media_mentions(b)
                                                        .is_empty()
                                                })))
                                    {
                                        flags |= MEDIA_RICH;
                                    }
                                }
                                Part::Tool(tool) => {
                                    if !tool.files().is_empty() {
                                        flags |= MEDIA_FILES;
                                    }
                                    if tool.name == "websearch" || tool.name == "webfetch" {
                                        flags |= MEDIA_MD;
                                    }
                                }
                                Part::Reasoning { .. } => {}
                            }
                        }
                    }
                    Message::Note { step, .. } => {
                        for part in &step.parts {
                            if let Part::Tool(tool) = part && !tool.files().is_empty() {
                                flags |= MEDIA_FILES;
                            }
                        }
                    }
                    Message::Compaction(_) | Message::Notice(_) => {}
                }
                if flags == (MEDIA_FILES | MEDIA_MD | MEDIA_RICH) {
                    break;
                }
            }
        }
        if let Some(pos) = entries.iter().position(|e| e.shown == shown && e.transcripts_id == transcripts_id) {
            entries[pos].own_ver = own_ver;
            entries[pos].extras_gen = extras_gen;
            entries[pos].transcript_media = transcript_media;
            entries[pos].kinds = flags;
        } else {
            if entries.len() >= CAP {
                entries.pop_front();
            }
            entries.push_back(CacheEntry {
                transcripts_id,
                shown: shown.to_owned(),
                own_ver,
                extras_gen,
                transcript_media,
                kinds: flags,
            });
        }
        flags
    });
    if rune::Tracked::untracked(&s.inboxes)
        .get(shown)
        .is_some_and(|ib| ib.items.iter().any(|it| !it.files.is_empty()))
    {
        kinds |= MEDIA_FILES;
    }
    if kinds == 0 {
        return (0, 0);
    }
    let media_id = rune::Tracked::id(&s.composer_ext.attach.store);
    let store = rune::Tracked::untracked(&s.composer_ext.attach.store);
    let active_self = {
        let _paused = rune::tracked::Paused::new();
        matches!(
            rune::Tracked::untracked(&s.route),
            crate::Route::Session { id, .. } if s.displayed_session(id).unwrap_or(id.as_str()) == shown
        )
    };
    let mut h = DefaultHasher::new();
    kinds.hash(&mut h);
    if kinds & MEDIA_RICH != 0 {
        if active_self || store.viewing.is_none() {
            store.content_stamp().hash(&mut h);
        } else {
            (store.markdown.version(), store.media.version()).hash(&mut h);
        }
    } else {
        if kinds & MEDIA_FILES != 0 {
            store.media.version().hash(&mut h);
        }
        if kinds & MEDIA_MD != 0 {
            store.markdown.version().hash(&mut h);
        }
        if active_self && store.viewing.is_some() {
            store.content_stamp().hash(&mut h);
        }
    }
    (media_id, h.finish())
}
