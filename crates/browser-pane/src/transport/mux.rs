//! In-process ref-counted multiplexer sharing one CEF sidecar socket across sibling `BrowserHost`s.
//!
//! `opencode-browser-engine` serves one active socket client at a time (a second raw connect drops
//! the first client's writer). Keying one shared [`MuxSession`] per normalized
//! `(socket_path, profile_dir)` lets sibling windows share one sidecar, isolate owned tabs and
//! requests, union visible tabs, and shut down the sidecar only once the last host detaches.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use rune::Waker;

use super::{
    Link, MuxKey, Route, SharedCpuSlots, SidecarId, Surfaces, apply_lost_effect,
    classify_engine_msg, host_request_id, kill_sidecar, proc, shutdown_raw_tx, signal_tx_done,
    wait_exit_or_kill,
};
use crate::engine_log;
use crate::frame::TabSurface;
use crate::installer::{Ended, Fault};
use crate::machine::{ConnectOrigin, EarlyOpensMap, EngineEffect, EngineEvent, SharedEngine, TxDone, TxState};
use crate::protocol::{EngineMsg, ExtensionActionSnapshot, HostMsg, TabSnapshot};

static REGISTRY: OnceLock<Mutex<HashMap<MuxKey, Arc<MuxSession>>>> = OnceLock::new();
static NEXT_CLIENT_ID: AtomicU64 = AtomicU64::new(1);
#[cfg(target_os = "macos")]
static NEXT_RECEIVER_TAG: AtomicU64 = AtomicU64::new(1);

fn registry() -> &'static Mutex<HashMap<MuxKey, Arc<MuxSession>>> {
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(target_os = "macos")]
pub(super) fn next_receiver_tag() -> u64 {
    NEXT_RECEIVER_TAG.fetch_add(1, Ordering::Relaxed)
}

pub(super) fn has_live_session(key: &MuxKey) -> bool {
    registry().lock().unwrap_or_else(PoisonError::into_inner).get(key).cloned().is_some_and(|s| s.is_live())
}

/// Attaches `link` to an existing live [`MuxSession`] for `link.mux_key` if one exists.
pub(crate) fn try_attach_existing(link: &Link) -> bool {
    let Some(session) = registry().lock().unwrap_or_else(PoisonError::into_inner).get(&link.mux_key).cloned() else {
        return false;
    };
    match session.attach_client(link, ConnectOrigin::Reused) {
        AttachOutcome::Attached | AttachOutcome::Stale => true,
        AttachOutcome::Closed => {
            remove_if_same(&session);
            false
        }
    }
}

pub(super) fn register_session(session: &Arc<MuxSession>) {
    registry().lock().unwrap_or_else(PoisonError::into_inner).insert(session.key.clone(), session.clone());
}

fn remove_if_same(session: &Arc<MuxSession>) {
    let mut reg = registry().lock().unwrap_or_else(PoisonError::into_inner);
    if reg.get(&session.key).is_some_and(|cur| Arc::ptr_eq(cur, session)) {
        reg.remove(&session.key);
    }
}

/// Live attachment of one [`crate::BrowserHost`] to a shared [`MuxSession`].
#[derive(Clone)]
pub(crate) struct MuxBinding {
    session: Arc<MuxSession>,
    client_id: u64,
}

impl MuxBinding {
    pub(crate) fn detach_shutdown(self) { self.session.detach_client(self.client_id, true); }
    pub(crate) fn detach_unprepare(self) { self.session.detach_client(self.client_id, false); }
    pub(crate) fn end_hung(self) { self.session.end_hung(); }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum AttachOutcome { Attached, Stale, Closed }

#[derive(Clone)]
struct LostClient(u64, Arc<Mutex<SharedEngine>>, Option<Waker>, Option<PathBuf>);

#[derive(Clone)]
struct ClientTarget(u64, Sender<(u64, EngineMsg)>, Option<Waker>);

impl ClientTarget {
    fn deliver(&self, msg: EngineMsg) {
        if self.1.send((self.0, msg)).is_ok() && let Some(w) = &self.2 { w(); }
    }
}

struct ClientEntry {
    id: u64,
    generation: u64,
    shared: Arc<Mutex<SharedEngine>>,
    inbox_tx: Sender<(u64, EngineMsg)>,
    surfaces: Surfaces,
    waker: Option<Waker>,
    profile: Option<PathBuf>,
    preview_chunk_budget: Arc<crate::preview::PreviewChunkBudget>,
    cpu_pixels_mode: Arc<AtomicBool>,
    #[cfg(target_os = "linux")]
    dmabuf_pools: Arc<Mutex<Option<Arc<crate::dmabuf::SharedPools>>>>,
    cpu_slots: Arc<Mutex<Option<Arc<SharedCpuSlots>>>>,
    tx_done: TxDone,
    owned_tabs: HashSet<u64>,
    visible_tabs: Vec<u64>,
}

impl ClientEntry {
    fn from_link(id: u64, link: &Link, tx_done: TxDone, owned_tabs: HashSet<u64>) -> Self {
        Self {
            id, generation: link.generation, shared: link.shared.clone(), inbox_tx: link.inbox_tx.clone(),
            surfaces: link.surfaces.clone(), waker: link.waker.clone(), profile: link.profile.clone(),
            preview_chunk_budget: link.preview_chunk_budget.clone(), cpu_pixels_mode: link.cpu_pixels_mode.clone(),
            #[cfg(target_os = "linux")] dmabuf_pools: link.dmabuf_pools.clone(),
            cpu_slots: link.cpu_slots.clone(), tx_done, owned_tabs, visible_tabs: Vec::new(),
        }
    }

    fn target(&self) -> ClientTarget { ClientTarget(self.generation, self.inbox_tx.clone(), self.waker.clone()) }
    fn to_lost(&self) -> LostClient { LostClient(self.generation, self.shared.clone(), self.waker.clone(), self.profile.clone()) }
}

struct TabOwner { client_id: u64, open_count: u32 }

#[derive(Default)]
struct RoutingTables {
    tab_owners: HashMap<u64, TabOwner>,
    req_owners: HashMap<u64, u64>,
    preview_req_owners: HashMap<u64, u64>,
    pending_ext_clicks: HashMap<String, VecDeque<u64>>,
    ext_popup_owner: HashMap<String, u64>,
}

impl RoutingTables {
    fn record_open(&mut self, tab_id: u64, client_id: u64) {
        self.tab_owners
            .entry(tab_id)
            .and_modify(|o| { o.client_id = client_id; o.open_count = o.open_count.saturating_add(1); })
            .or_insert(TabOwner { client_id, open_count: 1 });
    }

    fn remove_client(&mut self, client_id: u64, owned_tabs: &[u64]) {
        for &tab_id in owned_tabs {
            if self.tab_owners.get(&tab_id).is_some_and(|o| o.client_id == client_id) {
                self.tab_owners.remove(&tab_id);
            }
        }
        self.req_owners.retain(|_, owner| *owner != client_id);
        self.preview_req_owners.retain(|_, owner| *owner != client_id);
        self.ext_popup_owner.retain(|_, owner| *owner != client_id);
        self.pending_ext_clicks.retain(|_, q| { q.retain(|&id| id != client_id); !q.is_empty() });
    }
}

#[derive(Default)]
struct CachedHandshake {
    ready: Option<EngineMsg>,
    tab_lifecycle: bool,
    preview_credit: bool,
    extensions: Option<Vec<ExtensionActionSnapshot>>,
    filters_ready: bool,
}

enum MuxPhase {
    Live { raw_tx: Sender<HostMsg>, sidecar: Option<SidecarId>, handshake: CachedHandshake },
    Lost { lost_clients: Vec<LostClient> },
    Closed,
}

struct MuxState {
    phase: MuxPhase,
    clients: Vec<ClientEntry>,
    active_client: Option<u64>,
    reused_owner: Option<u64>,
    routes: RoutingTables,
}

impl MuxState {
    fn client(&self, cid: u64) -> Option<&ClientEntry> { self.clients.iter().find(|c| c.id == cid) }
    fn target(&self, cid: u64) -> Option<ClientTarget> { self.client(cid).map(ClientEntry::target) }
    fn all_targets(&self) -> Vec<ClientTarget> { self.clients.iter().map(ClientEntry::target).collect() }

    fn active_id(&self) -> Option<u64> {
        self.active_client.filter(|id| self.client(*id).is_some()).or_else(|| self.clients.last().map(|c| c.id))
    }

    fn visible_union(&self) -> Vec<u64> {
        let mut union = Vec::new();
        for c in &self.clients {
            for &id in &c.visible_tabs {
                if !union.contains(&id) { union.push(id); }
            }
        }
        union
    }

    fn claim_reused_tab(&mut self, tab_id: u64, allow_multi: bool) -> Option<u64> {
        let claimer = self.reused_owner.filter(|id| self.client(*id).is_some())
            .or_else(|| (self.clients.len() == 1).then(|| self.clients[0].id))?;
        if !allow_multi && self.clients.len() != 1 { return None; }
        self.routes.tab_owners.insert(tab_id, TabOwner { client_id: claimer, open_count: 1 });
        if let Some(c) = self.clients.iter_mut().find(|c| c.id == claimer) {
            c.owned_tabs.insert(tab_id);
        }
        Some(claimer)
    }
}

/// Shared ref-counted transport state for one live CEF sidecar socket connection.
pub(crate) struct MuxSession {
    key: MuxKey,
    active_sock: PathBuf,
    profile: Option<PathBuf>,
    stderr: Option<engine_log::StderrTail>,
    real_tx_done: TxDone,
    shared_surfaces: Surfaces,
    #[cfg(target_os = "linux")]
    dmabuf_pools: Arc<Mutex<Option<Arc<crate::dmabuf::SharedPools>>>>,
    cpu_slots: Arc<Mutex<Option<Arc<SharedCpuSlots>>>>,
    state: Mutex<MuxState>,
}

impl MuxSession {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        link: &Link, raw_tx: Sender<HostMsg>, real_tx_done: TxDone, sidecar: Option<SidecarId>,
        shared_surfaces: Surfaces, cpu_slots: Arc<SharedCpuSlots>,
        #[cfg(target_os = "linux")] dmabuf_pools: Arc<crate::dmabuf::SharedPools>,
    ) -> Arc<Self> {
        let phase = MuxPhase::Live { raw_tx, sidecar, handshake: CachedHandshake::default() };
        let state = MuxState { phase, clients: Vec::new(), active_client: None, reused_owner: None, routes: RoutingTables::default() };
        Arc::new(Self {
            key: link.mux_key.clone(), active_sock: link.sock.clone(),
            profile: link.profile.clone(), stderr: link.stderr.clone(),
            real_tx_done, shared_surfaces,
            #[cfg(target_os = "linux")] dmabuf_pools: Arc::new(Mutex::new(Some(dmabuf_pools))),
            cpu_slots: Arc::new(Mutex::new(Some(cpu_slots))),
            state: Mutex::new(state),
        })
    }

    fn lock(&self) -> MutexGuard<'_, MuxState> { self.state.lock().unwrap_or_else(PoisonError::into_inner) }
    pub(super) fn is_live(&self) -> bool { matches!(self.lock().phase, MuxPhase::Live { .. }) }

    pub(super) fn attach_client(self: &Arc<Self>, link: &Link, origin: ConnectOrigin) -> AttachOutcome {
        let client_id = NEXT_CLIENT_ID.fetch_add(1, Ordering::Relaxed);
        let (client_tx, client_rx) = mpsc::channel::<HostMsg>();
        let client_tx_done: TxDone = Arc::new((Mutex::new(TxState::Running), Condvar::new()));
        let early: EarlyOpensMap = link.opens.iter().filter_map(|(id, open)| {
            let HostMsg::OpenTab { url, width_pt, height_pt, scale, .. } = open else { return None };
            Some((*id, (url.clone(), (*width_pt, *height_pt, *scale))))
        }).collect();
        let attached = link.shared.lock().unwrap_or_else(PoisonError::into_inner).step(EngineEvent::Attach {
            generation: link.generation, origin, sock: self.active_sock.clone(),
            outbox: client_tx, tx_done: client_tx_done.clone(), sidecar: None, early,
        });
        if matches!(attached, EngineEffect::Rejected) { return AttachOutcome::Stale; }
        mirror_surfaces(&link.surfaces, &self.shared_surfaces, link.opens.iter().map(|(id, _)| *id));

        let (raw_tx, replay) = {
            let mut st = self.lock();
            let MuxPhase::Live { raw_tx, handshake, .. } = &st.phase else { return AttachOutcome::Closed };
            let out = (
                raw_tx.clone(),
                (handshake.ready.clone(), handshake.preview_credit, handshake.extensions.clone(), handshake.filters_ready),
            );
            let mut owned_tabs = HashSet::new();
            for (id, _) in &link.opens {
                owned_tabs.insert(*id);
                st.routes.record_open(*id, client_id);
            }
            if st.clients.is_empty() && origin == ConnectOrigin::Reused { st.reused_owner = Some(client_id); }
            st.active_client = Some(client_id);
            st.clients.push(ClientEntry::from_link(client_id, link, client_tx_done, owned_tabs));
            out
        };

        #[cfg(target_os = "linux")]
        if let Some(pools) = self.dmabuf_pools.lock().unwrap_or_else(PoisonError::into_inner).clone() {
            replace_slot(&link.dmabuf_pools, Some(pools));
        }
        if let Some(slots) = self.cpu_slots.lock().unwrap_or_else(PoisonError::into_inner).clone() {
            replace_slot(&link.cpu_slots, Some(slots));
        }
        let old = link.mux_binding.lock().unwrap_or_else(PoisonError::into_inner).replace(MuxBinding { session: self.clone(), client_id });
        if let Some(old) = old && (!Arc::ptr_eq(&old.session, self) || old.client_id != client_id) {
            old.session.detach_client(old.client_id, false);
        }

        for (id, open) in &link.opens {
            raw_tx.send(open.clone()).ok();
            if matches!(open, HostMsg::OpenTab { agent_driven: true, .. }) {
                raw_tx.send(HostMsg::SetAgentDriven { tab_id: *id, agent_driven: true }).ok();
            }
        }
        if let Some(ready_msg) = replay.0 {
            link.preview_chunk_budget.set_credit_enabled(link.generation, replay.1);
            link.inbox_tx.send((link.generation, ready_msg)).ok();
            if let Some(extensions) = replay.2 {
                link.inbox_tx.send((link.generation, EngineMsg::ExtensionsState { request_id: None, extensions })).ok();
            }
            if replay.3 { link.inbox_tx.send((link.generation, EngineMsg::ExtensionFiltersReady)).ok(); }
        }
        link.wake();
        let session = self.clone();
        if std::thread::Builder::new().name("rune-browser-mux-tx".into()).spawn(move || session.run_client_forwarder(client_id, client_rx)).is_err() {
            self.detach_client(client_id, false);
            return AttachOutcome::Closed;
        }
        AttachOutcome::Attached
    }

    fn run_client_forwarder(self: Arc<Self>, client_id: u64, client_rx: Receiver<HostMsg>) {
        while let Ok(msg) = client_rx.recv() {
            if matches!(msg, HostMsg::Shutdown) {
                self.detach_client(client_id, true);
                return;
            }
            self.forward_from_client(client_id, msg);
        }
        self.detach_client(client_id, false);
    }

    fn forward_from_client(&self, client_id: u64, msg: HostMsg) {
        if matches!(msg, HostMsg::Hello { .. }) { return; }
        let mut mirror_src: Option<(u64, Surfaces)> = None;
        let outgoing = {
            let mut st = self.lock();
            let MuxPhase::Live { raw_tx, .. } = &st.phase else { return };
            let raw_tx = raw_tx.clone();
            let Some(pos) = st.clients.iter().position(|c| c.id == client_id) else { return };
            if let Some(req_id) = host_request_id(&msg) { st.routes.req_owners.insert(req_id, client_id); }
            let forwarded = match msg {
                HostMsg::SetVisibleTabs { tab_ids } => {
                    st.clients[pos].visible_tabs = tab_ids;
                    HostMsg::SetVisibleTabs { tab_ids: st.visible_union() }
                }
                other => {
                    match &other {
                        HostMsg::OpenTab { tab_id, .. } => {
                            st.active_client = Some(client_id);
                            st.clients[pos].owned_tabs.insert(*tab_id);
                            mirror_src = Some((*tab_id, st.clients[pos].surfaces.clone()));
                            st.routes.record_open(*tab_id, client_id);
                        }
                        HostMsg::CloseTab { tab_id } => st.clients[pos].visible_tabs.retain(|&id| id != *tab_id),
                        HostMsg::FocusTab { .. } => st.active_client = Some(client_id),
                        HostMsg::ClickExtension { ext_id } => {
                            st.active_client = Some(client_id);
                            let q = st.routes.pending_ext_clicks.entry(ext_id.clone()).or_default();
                            if q.len() < 32 { q.push_back(client_id); }
                        }
                        HostMsg::PreviewResponseEnd { req_id, .. } => { st.routes.preview_req_owners.remove(req_id); }
                        _ => {}
                    }
                    other
                }
            };
            (raw_tx, forwarded)
        };
        if let Some((tab_id, surfaces)) = mirror_src {
            mirror_surfaces(&surfaces, &self.shared_surfaces, std::iter::once(tab_id));
        }
        outgoing.0.send(outgoing.1).ok();
    }

    pub(super) fn detach_client(self: &Arc<Self>, client_id: u64, wait_shutdown: bool) {
        enum Outcome {
            KeepAlive { raw_tx: Sender<HostMsg>, owned_tabs: Vec<u64>, visible_union: Option<Vec<u64>> },
            ShutdownLast { raw_tx: Sender<HostMsg>, sidecar: Option<SidecarId> },
            AlreadyDead,
        }

        let (removed, outcome) = {
            let mut st = self.lock();
            let Some(pos) = st.clients.iter().position(|c| c.id == client_id) else { return };
            let removed = st.clients.swap_remove(pos);
            let owned_tabs: Vec<u64> = removed.owned_tabs.iter().copied().collect();
            st.routes.remove_client(client_id, &owned_tabs);
            if st.active_client == Some(client_id) { st.active_client = st.clients.last().map(|c| c.id); }
            if st.reused_owner == Some(client_id) { st.reused_owner = None; }
            let outcome = if st.clients.is_empty() {
                match std::mem::replace(&mut st.phase, MuxPhase::Closed) {
                    MuxPhase::Live { raw_tx, sidecar, .. } => Outcome::ShutdownLast { raw_tx, sidecar },
                    MuxPhase::Lost { .. } | MuxPhase::Closed => Outcome::AlreadyDead,
                }
            } else {
                match &st.phase {
                    MuxPhase::Live { raw_tx, handshake, .. } => Outcome::KeepAlive {
                        raw_tx: raw_tx.clone(),
                        owned_tabs,
                        visible_union: handshake.tab_lifecycle.then(|| st.visible_union()),
                    },
                    MuxPhase::Lost { .. } | MuxPhase::Closed => Outcome::AlreadyDead,
                }
            };
            (removed, outcome)
        };

        let shared_slots = self.cpu_slots.lock().unwrap_or_else(PoisonError::into_inner).clone();
        clear_slot_if_same(&removed.cpu_slots, shared_slots.as_ref());
        #[cfg(target_os = "linux")]
        let shared_pools = {
            let pools = self.dmabuf_pools.lock().unwrap_or_else(PoisonError::into_inner).clone();
            clear_slot_if_same(&removed.dmabuf_pools, pools.as_ref());
            pools
        };

        match outcome {
            Outcome::AlreadyDead => {}
            Outcome::KeepAlive { raw_tx, owned_tabs, visible_union } => {
                if !owned_tabs.is_empty() {
                    let mut shared = self.shared_surfaces.lock().unwrap_or_else(PoisonError::into_inner);
                    for &id in &owned_tabs { shared.remove(&id); }
                }
                for &id in &owned_tabs {
                    if let Some(slots) = &shared_slots { slots.release_tab(id); }
                    #[cfg(target_os = "linux")]
                    if let Some(pools) = &shared_pools { pools.request(id, crate::dmabuf::PoolOp::Close); }
                    raw_tx.send(HostMsg::CloseTab { tab_id: id }).ok();
                }
                if let Some(tab_ids) = visible_union { raw_tx.send(HostMsg::SetVisibleTabs { tab_ids }).ok(); }
                signal_tx_done(&removed.tx_done, TxState::ShutdownSent);
            }
            Outcome::ShutdownLast { raw_tx, sidecar } => {
                remove_if_same(self);
                std::fs::remove_file(&self.active_sock).ok();
                if wait_shutdown {
                    shutdown_raw_tx(Some(raw_tx), Some(self.real_tx_done.clone()), sidecar);
                } else {
                    raw_tx.send(HostMsg::Shutdown).ok();
                    drop(raw_tx);
                    if let Some(sidecar) = sidecar { wait_exit_or_kill(sidecar, Duration::from_millis(200)); }
                }
                signal_tx_done(&removed.tx_done, TxState::ShutdownSent);
            }
        }
    }

    pub(super) fn end_hung(self: &Arc<Self>) {
        remove_if_same(self);
        if let MuxPhase::Live { raw_tx, sidecar, .. } = std::mem::replace(&mut self.lock().phase, MuxPhase::Closed) {
            if let Some(sidecar) = sidecar { kill_sidecar(sidecar); } else { raw_tx.send(HostMsg::Shutdown).ok(); }
            std::fs::remove_file(&self.active_sock).ok();
        }
    }

    pub(super) fn mark_hung(&self) { self.step_all_clients(|generation| EngineEvent::Hung { generation }); }
    pub(super) fn recover_hung(&self) { self.step_all_clients(|generation| EngineEvent::Recovered { generation }); }

    fn step_all_clients(&self, make_event: impl Fn(u64) -> EngineEvent) {
        let targets: Vec<_> = self.lock().clients.iter().map(|c| (c.generation, c.shared.clone(), c.waker.clone())).collect();
        for (generation, shared, waker) in targets {
            if matches!(shared.lock().unwrap_or_else(PoisonError::into_inner).step(make_event(generation)), EngineEffect::Wake)
                && let Some(w) = waker
            {
                w();
            }
        }
    }

    pub(super) fn reset_all_preview_budgets(&self) {
        let budgets: Vec<_> = self.lock().clients.iter().map(|c| (c.generation, c.preview_chunk_budget.clone())).collect();
        for (generation, budget) in budgets { budget.reset_generation(generation); }
    }

    pub(super) fn surfaces_for_tab(&self, tab_id: u64) -> Surfaces {
        let st = self.lock();
        if let Some(owner) = st.routes.tab_owners.get(&tab_id) && let Some(c) = st.client(owner.client_id) {
            return c.surfaces.clone();
        }
        self.shared_surfaces.clone()
    }

    #[cfg(target_os = "linux")]
    pub(super) fn surface_for_tab(&self, tab_id: u64) -> Option<TabSurface> {
        self.surfaces_for_tab(tab_id).lock().unwrap_or_else(PoisonError::into_inner).get(&tab_id).cloned()
    }

    pub(super) fn on_preview_credit(&self, req_id: u64, bytes: usize, cancel: bool) {
        let target = {
            let mut st = self.lock();
            let owner = if cancel { st.routes.preview_req_owners.remove(&req_id) } else { st.routes.preview_req_owners.get(&req_id).copied() };
            owner.and_then(|id| st.client(id).map(|c| (c.generation, c.preview_chunk_budget.clone())))
        };
        if let Some((generation, budget)) = target { budget.on_credit(generation, req_id, bytes, cancel); }
    }

    pub(super) fn dispatch_engine_msg(&self, msg: EngineMsg) {
        match msg {
            msg @ EngineMsg::Ready { .. } => {
                let EngineMsg::Ready { preview_credit, os_sandbox, cpu_shm_version, tab_lifecycle, .. } = &msg else {
                    return;
                };
                let (preview_credit, os_sandbox, cpu_shm_version, tab_lifecycle) =
                    (*preview_credit, *os_sandbox, *cpu_shm_version, *tab_lifecycle);
                engine_log::log(self.profile.as_deref(), &format!("mux ready os_sandbox={os_sandbox} cpu_shm_v={cpu_shm_version}"));
                let targets: Vec<_> = {
                    let mut st = self.lock();
                    if let MuxPhase::Live { handshake, .. } = &mut st.phase {
                        handshake.ready = Some(msg.clone());
                        handshake.tab_lifecycle = tab_lifecycle;
                        handshake.preview_credit = preview_credit;
                    }
                    st.clients.iter().map(|c| (c.target(), c.preview_chunk_budget.clone())).collect()
                };
                for (target, budget) in targets {
                    budget.set_credit_enabled(target.0, preview_credit);
                    target.deliver(msg.clone());
                }
            }
            EngineMsg::TabList { tabs } => self.dispatch_tab_list(tabs),
            EngineMsg::TabUpdate { tab } => self.dispatch_tab_update(tab),
            EngineMsg::TabClosed { tab_id } => self.dispatch_tab_closed(tab_id),
            EngineMsg::PreviewFetch { req_id, tab_id, kind, path, method, range } => {
                let target = {
                    let mut st = self.lock();
                    st.routes.tab_owners.get(&tab_id).map(|o| o.client_id).and_then(|cid| {
                        st.routes.preview_req_owners.insert(req_id, cid);
                        st.client(cid).map(|c| (c.target(), c.preview_chunk_budget.clone()))
                    })
                };
                if let Some((target, budget)) = target {
                    budget.on_fetch(target.0, req_id, tab_id);
                    target.deliver(EngineMsg::PreviewFetch { req_id, tab_id, kind, path, method, range });
                }
            }
            EngineMsg::ExtensionsState { request_id, extensions } => {
                let (owner, others) = {
                    let mut st = self.lock();
                    if let MuxPhase::Live { handshake, .. } = &mut st.phase { handshake.extensions = Some(extensions.clone()); }
                    let owner_id = request_id.and_then(|rid| st.routes.req_owners.remove(&rid));
                    let owner = owner_id.and_then(|cid| st.target(cid));
                    let others: Vec<_> = st.clients.iter().filter(|c| Some(c.id) != owner_id).map(ClientEntry::target).collect();
                    (owner, others)
                };
                if let Some(target) = owner {
                    let copy = EngineMsg::ExtensionsState { request_id: None, extensions: extensions.clone() };
                    target.deliver(EngineMsg::ExtensionsState { request_id, extensions });
                    deliver_all(&others, copy);
                } else {
                    deliver_all(&others, EngineMsg::ExtensionsState { request_id, extensions });
                }
            }
            EngineMsg::ExtensionAction { action } => {
                let targets = self.update_handshake_and_targets(|h| {
                    if let Some(exts) = &mut h.extensions {
                        if let Some(slot) = exts.iter_mut().find(|a| a.ext_id == action.ext_id) { *slot = action.clone(); }
                        else { exts.push(action.clone()); }
                    }
                });
                deliver_all(&targets, EngineMsg::ExtensionAction { action });
            }
            EngineMsg::ExtensionFiltersReady => {
                let targets = self.update_handshake_and_targets(|h| h.filters_ready = true);
                deliver_all(&targets, EngineMsg::ExtensionFiltersReady);
            }
            EngineMsg::ExtensionUninstalled { ext_id, ok, error } => {
                let targets = self.update_handshake_and_targets(|h| {
                    if ok && let Some(exts) = &mut h.extensions { exts.retain(|a| a.ext_id != ext_id); }
                });
                deliver_all(&targets, EngineMsg::ExtensionUninstalled { ext_id, ok, error });
            }
            EngineMsg::ExtensionPopupRequested { ext_id, url } => {
                if let Some(t) = self.resolve_ext_popup(&ext_id, true) {
                    t.deliver(EngineMsg::ExtensionPopupRequested { ext_id, url });
                }
            }
            EngineMsg::ExtensionPopupResized { ext_id, width, height } => {
                if let Some(t) = self.resolve_ext_popup(&ext_id, false) {
                    t.deliver(EngineMsg::ExtensionPopupResized { ext_id, width, height });
                }
            }
            other => match classify_engine_msg(&other) {
                Route::Broadcast => deliver_all(&self.lock().all_targets(), other),
                Route::Ignore => {}
                Route::Tab(tab_id) => {
                    let target = { let st = self.lock(); st.routes.tab_owners.get(&tab_id).and_then(|o| st.target(o.client_id)) };
                    if let Some(t) = target { t.deliver(other); }
                }
                Route::Request(req_id, fallback_tab) => {
                    let target = {
                        let mut st = self.lock();
                        st.routes.req_owners.remove(&req_id)
                            .or_else(|| fallback_tab.and_then(|tid| st.routes.tab_owners.get(&tid).map(|o| o.client_id)))
                            .and_then(|cid| st.target(cid))
                    };
                    if let Some(t) = target { t.deliver(other); }
                }
                Route::SingleActive => {
                    let target = { let st = self.lock(); st.active_id().and_then(|cid| st.target(cid)) };
                    if let Some(t) = target { t.deliver(other); }
                }
            },
        }
    }

    fn update_handshake_and_targets(&self, update: impl FnOnce(&mut CachedHandshake)) -> Vec<ClientTarget> {
        let mut st = self.lock();
        if let MuxPhase::Live { handshake, .. } = &mut st.phase { update(handshake); }
        st.all_targets()
    }

    fn resolve_ext_popup(&self, ext_id: &str, pop_click: bool) -> Option<ClientTarget> {
        let mut st = self.lock();
        let prev = if pop_click {
            st.routes.pending_ext_clicks.get_mut(ext_id).and_then(VecDeque::pop_front)
        } else {
            st.routes.ext_popup_owner.get(ext_id).copied()
        };
        let cid = prev.filter(|id| st.client(*id).is_some()).or_else(|| st.active_id())?;
        if pop_click { st.routes.ext_popup_owner.insert(ext_id.to_owned(), cid); }
        st.target(cid)
    }

    fn dispatch_tab_update(&self, tab: TabSnapshot) {
        let tab_id = tab.tab_id;
        crate::client::bump_global_tab_id(tab_id.saturating_add(1));
        let target = {
            let mut st = self.lock();
            let owner_id = st.routes.tab_owners.get(&tab_id).map(|o| o.client_id)
                .or_else(|| st.claim_reused_tab(tab_id, false));
            owner_id.and_then(|id| st.client(id).map(|c| (c.target(), c.surfaces.clone())))
        };
        if let Some((target, surfaces)) = target {
            if !self.shared_surfaces.lock().unwrap_or_else(PoisonError::into_inner).contains_key(&tab_id) {
                mirror_surfaces(&surfaces, &self.shared_surfaces, std::iter::once(tab_id));
            }
            target.deliver(EngineMsg::TabUpdate { tab });
        }
    }

    fn dispatch_tab_closed(&self, tab_id: u64) {
        let (target, remove_shared) = {
            let mut st = self.lock();
            let mut remove_shared = false;
            let owner_id = st.routes.tab_owners.get_mut(&tab_id).map(|o| {
                o.open_count = o.open_count.saturating_sub(1);
                remove_shared = o.open_count == 0;
                o.client_id
            });
            if remove_shared {
                st.routes.tab_owners.remove(&tab_id);
                if let Some(cid) = owner_id && let Some(c) = st.clients.iter_mut().find(|c| c.id == cid) {
                    c.owned_tabs.remove(&tab_id);
                    c.visible_tabs.retain(|&id| id != tab_id);
                }
            }
            (owner_id.and_then(|id| st.client(id).map(|c| (c.target(), c.preview_chunk_budget.clone()))), remove_shared)
        };
        if remove_shared { self.shared_surfaces.lock().unwrap_or_else(PoisonError::into_inner).remove(&tab_id); }
        if let Some((target, budget)) = target {
            budget.cancel_tab(tab_id);
            target.deliver(EngineMsg::TabClosed { tab_id });
        }
    }

    fn dispatch_tab_list(&self, tabs: Vec<TabSnapshot>) {
        if let Some(max_id) = tabs.iter().map(|t| t.tab_id).max() {
            crate::client::bump_global_tab_id(max_id.saturating_add(1));
        }
        let grouped: Vec<_> = {
            let mut st = self.lock();
            let mut by_client: HashMap<u64, Vec<TabSnapshot>> = HashMap::new();
            for snap in tabs {
                let owner_id = st.routes.tab_owners.get(&snap.tab_id).map(|o| o.client_id)
                    .or_else(|| st.claim_reused_tab(snap.tab_id, true));
                if let Some(id) = owner_id { by_client.entry(id).or_default().push(snap); }
            }
            by_client.into_iter().filter_map(|(id, list)| {
                st.client(id).map(|c| (c.target(), c.surfaces.clone(), c.cpu_pixels_mode.clone(), list))
            }).collect()
        };
        for (target, surfaces, cpu_pixels_mode, client_tabs) in grouped {
            let created: Vec<(u64, TabSurface)> = {
                let mut map = surfaces.lock().unwrap_or_else(PoisonError::into_inner);
                client_tabs.iter().map(|t| {
                    let s = map.entry(t.tab_id).or_insert_with(|| TabSurface::with_cpu_pixels_mode(cpu_pixels_mode.clone())).clone();
                    (t.tab_id, s)
                }).collect()
            };
            let mut shared = self.shared_surfaces.lock().unwrap_or_else(PoisonError::into_inner);
            for (id, surface) in created { shared.insert(id, surface); }
            drop(shared);
            target.deliver(EngineMsg::TabList { tabs: client_tabs });
        }
    }

    pub(super) fn on_rx_exit(self: &Arc<Self>, #[cfg(target_os = "linux")] pools: &Arc<crate::dmabuf::SharedPools>, cpu_slots: &Arc<SharedCpuSlots>) {
        remove_if_same(self);
        #[cfg(target_os = "linux")]
        replace_slot(&self.dmabuf_pools, None);
        replace_slot(&self.cpu_slots, None);
        self.shared_surfaces.lock().unwrap_or_else(PoisonError::into_inner).clear();
        let (cleanup, lost) = {
            let mut st = self.lock();
            let taken = std::mem::take(&mut st.clients);
            st.routes = RoutingTables::default();
            if matches!(st.phase, MuxPhase::Live { .. }) {
                let lost: Vec<_> = taken.iter().map(ClientEntry::to_lost).collect();
                st.phase = MuxPhase::Lost { lost_clients: lost.clone() };
                (taken, lost)
            } else {
                (taken, Vec::new())
            }
        };
        for client in cleanup {
            #[cfg(target_os = "linux")]
            clear_slot_if_same(&client.dmabuf_pools, Some(pools));
            clear_slot_if_same(&client.cpu_slots, Some(cpu_slots));
            client.preview_chunk_budget.reset_generation(client.generation);
            signal_tx_done(&client.tx_done, TxState::Ended);
        }
        if !lost.is_empty() { self.fanout_lost(&lost, None); }
    }

    pub(super) fn on_process_exited(self: &Arc<Self>, ended: Option<Ended>) -> bool {
        remove_if_same(self);
        let targets = {
            let mut st = self.lock();
            match &mut st.phase {
                MuxPhase::Live { sidecar, .. } => { *sidecar = None; st.clients.iter().map(ClientEntry::to_lost).collect() }
                MuxPhase::Lost { lost_clients } => std::mem::take(lost_clients),
                MuxPhase::Closed => return false,
            }
        };
        self.fanout_lost(&targets, ended)
    }

    fn fanout_lost(&self, clients: &[LostClient], ended: Option<Ended>) -> bool {
        let (mut any_applied, mut remove_sock, mut logged_ended) = (false, false, false);
        let fault = if matches!(ended, Some(Ended::Code(c)) if proc::out_of_memory(c)) {
            Fault::OutOfMemory
        } else {
            Fault::Stopped { ended, stderr: self.stderr.as_ref().and_then(engine_log::StderrTail::brief) }
        };
        let suffix = self.stderr.as_ref().and_then(engine_log::StderrTail::snapshot).filter(|t| !t.is_empty()).map(|t| format!(" stderr={t}")).unwrap_or_default();
        let label = ended.map_or_else(|| "none".to_owned(), |e| e.to_string());
        for LostClient(gen_id, shared, waker, profile) in clients {
            let (applied, unlink) = apply_lost_effect(shared, *gen_id, profile.as_deref(), waker.as_ref(), &fault, ended, &label, &suffix, &mut logged_ended);
            any_applied |= applied;
            remove_sock |= unlink;
        }
        if remove_sock { std::fs::remove_file(&self.active_sock).ok(); }
        any_applied
    }
}

fn deliver_all(targets: &[ClientTarget], msg: EngineMsg) {
    for target in targets { target.deliver(msg.clone()); }
}

fn mirror_surfaces(src: &Surfaces, dst: &Surfaces, ids: impl IntoIterator<Item = u64>) {
    let items: Vec<(u64, TabSurface)> = {
        let map = src.lock().unwrap_or_else(PoisonError::into_inner);
        ids.into_iter().filter_map(|id| map.get(&id).cloned().map(|s| (id, s))).collect()
    };
    if !items.is_empty() {
        let mut shared = dst.lock().unwrap_or_else(PoisonError::into_inner);
        for (id, surface) in items { shared.insert(id, surface); }
    }
}



fn replace_slot<T>(slot: &Mutex<Option<T>>, val: Option<T>) {
    let mut guard = slot.lock().unwrap_or_else(PoisonError::into_inner);
    let prev = std::mem::replace(&mut *guard, val);
    drop(guard);
    drop(prev);
}

fn clear_slot_if_same<T>(slot: &Arc<Mutex<Option<Arc<T>>>>, target: Option<&Arc<T>>) {
    let Some(target) = target else { return };
    let mut guard = slot.lock().unwrap_or_else(PoisonError::into_inner);
    let retired = if guard.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, target)) { guard.take() } else { None };
    drop(guard);
    drop(retired);
}