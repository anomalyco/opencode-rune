//! `ctx:AddWindow` contribution and `Windows` service: floating / auxiliary Rune windows
//! owned by individual plugins (enabling Dynamic Island, floating status HUDs, and
//! mini-windows such as `opencode-island`).

mod host;
pub mod machine;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

use mlua::{FromLua, Lua, Table, Value};
use opencode_plugin_spec as spec;
use rune::{AppHandle, Tx, WindowHandle};
use rune_luau::Data;

pub use host::{AUX_HOST, aux_render_parent, forward_requests, is_aux, parent_app};
pub use machine::{AuxWindowEffect, AuxWindowEvent, AuxWindowPhase};
use crate::App;
use crate::palette::pal;
use crate::plugin_host::commands;
use crate::plugin_host::cx::{self, Dep, Request};
use crate::plugin_host::services::{lazy_signals, map, method, with_app};
use crate::plugin_host::surfaces;
use crate::plugin_host::vm::Vmx;

/// Mutation actions queued via `cx::Request::Window`.
pub enum WindowAction {
    Open { id: String, opts: spec::WindowOpenOptions },
    Close { id: String },
    SetTitle { id: String, title: String },
    SetAlwaysOnTop { id: String, always_on_top: bool },
    Focus { id: String },
    Withdraw { id: String },
}

/// Runtime record for one plugin-contributed auxiliary window owned by a parent window.
pub struct AuxEntry {
    pub vm_id: Option<u64>,
    pub phase: AuxWindowPhase,
    pub mailbox_key: u64,
    pub generation: u64,
    pub last_render_stamp: u64,
    pub os_handle: Option<WindowHandle>,
    pub app_handle: Option<AppHandle<App>>,
}

/// Kernel slot on the parent window managing all open/tracked auxiliary plugin windows
/// (zero fields added to `struct App`).
#[derive(Default)]
pub struct AuxWindowManager {
    pub next_mailbox: u64,
    pub entries: BTreeMap<(Rc<str>, String), AuxEntry>,
}

impl AuxWindowManager {
    fn alloc_mailbox(&mut self) -> u64 {
        self.next_mailbox += 1;
        self.next_mailbox
    }
}

/// Per-parent-window kernel state slot for auxiliary plugin windows.
pub static AUX_MANAGER: opencode_kernel::Slot<AuxWindowManager> = opencode_kernel::Slot::new();

/// Lightweight read-only mirror for queries (`Windows:IsOpen`, `Windows:List`) made from
/// callbacks running inside an auxiliary window itself.
#[derive(Clone, Debug)]
struct AuxMirrorEntry {
    title: String,
    open: bool,
    focused: bool,
}

thread_local! {
    static MIRROR: RefCell<BTreeMap<(String, String), AuxMirrorEntry>> = const { RefCell::new(BTreeMap::new()) };
}

fn update_mirror(plugin: &str, id: &str, title: String, open: bool, focused: bool) {
    MIRROR.with(|m| {
        m.borrow_mut().insert((plugin.to_owned(), id.to_owned()), AuxMirrorEntry { title, open, focused });
    });
}

fn remove_mirror(plugin: &str, id: &str) {
    MIRROR.with(|m| {
        m.borrow_mut().remove(&(plugin.to_owned(), id.to_owned()));
    });
}

fn clear_plugin_mirror(plugin: &str) {
    MIRROR.with(|m| {
        m.borrow_mut().retain(|(p, _), _| p != plugin);
    });
}

/// Builds the `Windows` Luau service table for VM `vmx`.
pub fn build(lua: &Lua, vmx: &Rc<Vmx>, t: &Table) -> mlua::Result<()> {
    let plugin = vmx.half.id.clone();
    let p_open = plugin.clone();
    method(lua, t, "Open", move |lua, (id, raw_opts): (String, Value)| {
        let opts: spec::WindowOpenOptions = if raw_opts.is_nil() {
            Default::default()
        } else {
            Data::from_lua(raw_opts, lua)?
                .decode()
                .map_err(|e| mlua::Error::runtime(format!("Windows:Open: {e}")))?
        };
        cx::ask(&p_open, Request::Window(WindowAction::Open { id, opts }));
        Ok(())
    })?;
    let p_close = plugin.clone();
    method(lua, t, "Close", move |_, id: String| {
        cx::ask(&p_close, Request::Window(WindowAction::Close { id }));
        Ok(())
    })?;
    let p_is_open = plugin.clone();
    method(lua, t, "IsOpen", move |_, id: String| {
        cx::read(Dep::AuxWindow(p_is_open.clone(), id.clone()));
        with_app("Windows:IsOpen", |app| {
            if host::is_aux(app) {
                return Ok(MIRROR.with(|m| {
                    m.borrow()
                        .get(&(p_is_open.to_string(), id.clone()))
                        .is_some_and(|e| e.open)
                }));
            }
            let mgr = app.kernel.slots.get(&AUX_MANAGER);
            Ok(mgr
                .entries
                .get(&(p_is_open.clone(), id))
                .is_some_and(|e| e.phase.is_open()))
        })
    })?;
    let p_title = plugin.clone();
    method(lua, t, "SetTitle", move |_, (id, title): (String, String)| {
        cx::ask(&p_title, Request::Window(WindowAction::SetTitle { id, title }));
        Ok(())
    })?;
    let p_top = plugin.clone();
    method(lua, t, "SetAlwaysOnTop", move |_, (id, always_on_top): (String, bool)| {
        cx::ask(&p_top, Request::Window(WindowAction::SetAlwaysOnTop { id, always_on_top }));
        Ok(())
    })?;
    let p_focus = plugin.clone();
    method(lua, t, "Focus", move |_, id: String| {
        cx::ask(&p_focus, Request::Window(WindowAction::Focus { id }));
        Ok(())
    })?;
    let p_list = plugin.clone();
    method(lua, t, "List", move |lua, ()| {
        cx::read(Dep::AuxWindows(p_list.clone()));
        let items: Vec<Data> = with_app("Windows:List", |app| {
            if host::is_aux(app) {
                return Ok(MIRROR.with(|m| {
                    m.borrow()
                        .iter()
                        .filter(|((p, _), _)| p == &*p_list)
                        .map(|((_, id), e)| {
                            map([
                                ("id", Data::String(id.clone())),
                                ("title", Data::String(e.title.clone())),
                                ("open", Data::Bool(e.open)),
                                ("focused", Data::Bool(e.focused)),
                            ])
                        })
                        .collect()
                }));
            }
            let mgr = app.kernel.slots.get(&AUX_MANAGER);
            let Some(half) = app.plugins.half(&p_list) else {
                return Ok(Vec::new());
            };
            let contribs = half.contribs.borrow();
            Ok(contribs
                .windows
                .iter()
                .map(|c| {
                    let entry = mgr.entries.get(&(p_list.clone(), c.spec.id.clone()));
                    let title = entry
                        .and_then(|e| e.phase.title())
                        .unwrap_or(&c.spec.title)
                        .to_owned();
                    let open = entry.is_some_and(|e| e.phase.is_open());
                    let focused = entry.is_some_and(|e| e.phase.is_focused());
                    map([
                        ("id", Data::String(c.spec.id.clone())),
                        ("title", Data::String(title)),
                        ("open", Data::Bool(open)),
                        ("focused", Data::Bool(focused)),
                    ])
                })
                .collect())
        })?;
        mlua::IntoLua::into_lua(Data::List(items), lua)
    })?;
    lazy_signals(lua, vmx, t, "Windows", &["Changed"])
}

/// Applies a queued `WindowAction` from plugin `plugin` onto the owning parent `app`.
pub fn apply_action(app: &mut App, plugin: &Rc<str>, action: WindowAction, tx: &mut Tx) {
    match action {
        WindowAction::Open { id, opts } => open_window(app, plugin, &id, opts, tx),
        WindowAction::Close { id } => handle_event(app, plugin, &id, AuxWindowEvent::RequestClose, tx),
        WindowAction::SetTitle { id, title } => handle_event(app, plugin, &id, AuxWindowEvent::SetTitle(title), tx),
        WindowAction::SetAlwaysOnTop { id, always_on_top } => {
            handle_event(app, plugin, &id, AuxWindowEvent::SetAlwaysOnTop(always_on_top), tx);
        }
        WindowAction::Focus { id } => handle_event(app, plugin, &id, AuxWindowEvent::RequestFocus, tx),
        WindowAction::Withdraw { id } => {
            handle_event(app, plugin, &id, AuxWindowEvent::RequestClose, tx);
            remove_mirror(plugin, &id);
        }
    }
}

fn find_window_spec(app: &App, plugin: &str, id: &str) -> Option<(usize, Option<u64>, spec::WindowSpec)> {
    let i = app.plugins.find(plugin)?;
    let p = &app.plugins.list[i];
    let vm_id = p.script().and_then(|s| s.vm_id());
    let spec = p
        .half
        .contribs
        .borrow()
        .windows
        .iter()
        .find(|c| c.spec.id == id)
        .map(|c| c.spec.clone())?;
    Some((i, vm_id, spec))
}

fn open_window(app: &mut App, plugin: &Rc<str>, id: &str, opts: spec::WindowOpenOptions, tx: &mut Tx) {
    let Some((_, vm_id, spec)) = find_window_spec(app, plugin, id) else {
        return;
    };
    let title = opts.title.unwrap_or_else(|| spec.title.clone());
    let width = opts.width.unwrap_or(spec.width).clamp(64.0, 4096.0) as f32;
    let height = opts.height.unwrap_or(spec.height).clamp(24.0, 4096.0) as f32;
    let always_on_top = opts.always_on_top.or(spec.always_on_top).unwrap_or(false);
    let key = (plugin.clone(), id.to_owned());
    {
        let mgr = app.kernel.slots.get_mut(&AUX_MANAGER);
        if !mgr.entries.contains_key(&key) {
            let mailbox_key = mgr.alloc_mailbox();
            mgr.entries.insert(
                key.clone(),
                AuxEntry {
                    vm_id,
                    phase: AuxWindowPhase::Closed,
                    mailbox_key,
                    generation: 0,
                    last_render_stamp: 0,
                    os_handle: None,
                    app_handle: None,
                },
            );
        } else if let Some(entry) = mgr.entries.get_mut(&key) {
            entry.vm_id = vm_id;
        }
    }
    handle_event(
        app,
        plugin,
        id,
        AuxWindowEvent::Open { title, always_on_top, x: opts.x, y: opts.y, width, height },
        tx,
    );
}

/// Steps one auxiliary window's explicit state machine and executes emitted effects.
pub(super) fn handle_event(app: &mut App, plugin: &str, id: &str, event: AuxWindowEvent, tx: &mut Tx) {
    let key = (Rc::<str>::from(plugin), id.to_owned());
    let effects = {
        let mgr = app.kernel.slots.get_mut(&AUX_MANAGER);
        let Some(entry) = mgr.entries.get_mut(&key) else {
            return;
        };
        let eff = machine::step(&mut entry.phase, event);
        let title = entry.phase.title().unwrap_or_default().to_owned();
        update_mirror(plugin, id, title, entry.phase.is_open(), entry.phase.is_focused());
        eff
    };
    run_effects(app, plugin, id, effects, tx);
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) fn on_os_created(app: &mut App, plugin: &str, id: &str, native: WindowHandle, tx: &mut Tx) {
    let key = (Rc::<str>::from(plugin), id.to_owned());
    if let Some(entry) = app.kernel.slots.get_mut(&AUX_MANAGER).entries.get_mut(&key) {
        entry.os_handle = Some(native);
    }
    handle_event(app, plugin, id, AuxWindowEvent::Created, tx);
}

fn run_effects(app: &mut App, plugin: &str, id: &str, effects: Vec<AuxWindowEffect>, tx: &mut Tx) {
    let key = (Rc::<str>::from(plugin), id.to_owned());
    let mut changed = false;
    for effect in effects {
        match effect {
            AuxWindowEffect::SpawnWindow { title, always_on_top, x, y, width, height } => {
                spawn_for_entry(app, plugin, id, title, always_on_top, x, y, width, height, tx);
                changed = true;
            }
            AuxWindowEffect::ApplyTitle(title) => {
                if let Some(app_h) = app.kernel.slots.get(&AUX_MANAGER).entries.get(&key).and_then(|e| e.app_handle.clone()) {
                    app_h.update(move |_, aux_tx| aux_tx.set_title(title));
                }
            }
            AuxWindowEffect::ApplyAlwaysOnTop(on) => {
                if let Some(os_h) = app.kernel.slots.get(&AUX_MANAGER).entries.get(&key).and_then(|e| e.os_handle.clone()) {
                    os_h.set_always_on_top(on);
                }
            }
            AuxWindowEffect::ApplyPosition(x, y) => {
                if let Some(os_h) = app.kernel.slots.get(&AUX_MANAGER).entries.get(&key).and_then(|e| e.os_handle.clone()) {
                    os_h.set_logical_position((x, y));
                }
            }
            AuxWindowEffect::ApplySize(w, h) => {
                if let Some(os_h) = app.kernel.slots.get(&AUX_MANAGER).entries.get(&key).and_then(|e| e.os_handle.clone()) {
                    os_h.resize_instant((w, h));
                }
            }
            AuxWindowEffect::ApplyFocus => {
                if let Some(os_h) = app.kernel.slots.get(&AUX_MANAGER).entries.get(&key).and_then(|e| e.os_handle.clone()) {
                    os_h.focus();
                } else if let Some(app_h) = app.kernel.slots.get(&AUX_MANAGER).entries.get(&key).and_then(|e| e.app_handle.clone()) {
                    app_h.focus();
                }
            }
            AuxWindowEffect::CloseOsWindow => {
                let handles = app
                    .kernel
                    .slots
                    .get_mut(&AUX_MANAGER)
                    .entries
                    .get_mut(&key)
                    .map(|e| (e.os_handle.take(), e.app_handle.take(), e.mailbox_key));
                if let Some((os_h, app_h, mailbox_key)) = handles {
                    host::clear_mailbox(mailbox_key);
                    if let Some(app_h) = app_h {
                        app_h.close();
                    } else if let Some(os_h) = os_h {
                        os_h.close();
                    } else {
                        // No OS window (wasm32 or headless): settle immediately.
                        handle_event(app, plugin, id, AuxWindowEvent::Closed, tx);
                    }
                }
            }
            AuxWindowEffect::FireOnClose => {
                if let Some(entry) = app.kernel.slots.get_mut(&AUX_MANAGER).entries.get_mut(&key) {
                    entry.os_handle = None;
                    entry.app_handle = None;
                    host::clear_mailbox(entry.mailbox_key);
                }
                fire_on_close(app, plugin, id, tx);
            }
            AuxWindowEffect::EmitChanged => {
                changed = true;
            }
        }
    }
    if changed {
        tx.instant();
        crate::plugin_host::bump();
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_for_entry(
    app: &mut App,
    plugin: &str,
    id: &str,
    title: String,
    always_on_top: bool,
    x: Option<f64>,
    y: Option<f64>,
    width: f32,
    height: f32,
    tx: &mut Tx,
) {
    let Some((_, _, spec)) = find_window_spec(app, plugin, id) else {
        return;
    };
    let key = (Rc::<str>::from(plugin), id.to_owned());
    // Render the first frame before opening the OS window so frame 0 has content ready.
    render_entry(app, plugin, id, true);
    let (mailbox_key, generation) = {
        let Some(entry) = app.kernel.slots.get(&AUX_MANAGER).entries.get(&key) else {
            return;
        };
        (entry.mailbox_key, entry.generation)
    };
    #[cfg(not(target_arch = "wasm32"))]
    {
        if !crate::headless()
            && let Some(parent_handle) = app.app_handle()
        {
            let (os_h, app_h) = host::spawn_os_window(host::SpawnParams {
                mailbox_key,
                parent_app: parent_handle,
                plugin_id: plugin.to_owned(),
                window_id: id.to_owned(),
                title,
                width,
                height,
                min_width: spec.min_width.map(|v| v as f32),
                min_height: spec.min_height.map(|v| v as f32),
                resizable: spec.resizable.unwrap_or(true),
                always_on_top,
                frameless: spec.frameless.unwrap_or(false),
                transparent: spec.transparent.unwrap_or(false),
                position: x.zip(y),
                theme: app.settings.theme.clone(),
                scheme: app.settings.scheme,
                generation,
            });
            if let Some(entry) = app.kernel.slots.get_mut(&AUX_MANAGER).entries.get_mut(&key) {
                entry.os_handle = Some(os_h);
                entry.app_handle = Some(app_h);
            }
            return;
        }
    }
    #[cfg(target_arch = "wasm32")]
    let _ = (title, always_on_top, x, y, width, height, spec, mailbox_key, generation);
    // Headless or wasm32: mark logically open without spawning a native OS window.
    handle_event(app, plugin, id, AuxWindowEvent::Created, tx);
}

fn fire_on_close(app: &mut App, plugin: &str, id: &str, tx: &mut Tx) {
    let found = app.plugins.running().find_map(|(i, p)| {
        (&*p.half.id == plugin).then(|| {
            p.half
                .contribs
                .borrow()
                .windows
                .iter()
                .find(|c| c.spec.id == id)
                .and_then(|c| c.f("onClose").cloned())
                .map(|f| (i, f))
        })
        .flatten()
    });
    if let Some((i, f)) = found {
        commands::spawn(app, i, &f, (), tx);
    }
}

/// Re-renders one open auxiliary window when `force` is true or its render inputs changed.
fn render_entry(app: &mut App, plugin: &str, id: &str, force: bool) -> bool {
    let Some((i, _, spec)) = find_window_spec(app, plugin, id) else {
        return false;
    };
    let render_fn = app.plugins.list[i]
        .half
        .contribs
        .borrow()
        .windows
        .iter()
        .find(|c| c.spec.id == id)
        .and_then(|c| c.f("render").cloned());
    let Some(render_fn) = render_fn else {
        return false;
    };
    let key = (Rc::<str>::from(plugin), id.to_owned());
    let (mailbox_key, title, focused, width, height, prev_stamp, app_handle) = {
        let mgr = app.kernel.slots.get(&AUX_MANAGER);
        let Some(entry) = mgr.entries.get(&key) else {
            return false;
        };
        if !entry.phase.is_open() {
            return false;
        }
        let (w, h) = entry.phase.size().unwrap_or((spec.width as f32, spec.height as f32));
        (
            entry.mailbox_key,
            entry.phase.title().unwrap_or(&spec.title).to_owned(),
            entry.phase.is_focused(),
            w,
            h,
            entry.last_render_stamp,
            entry.app_handle.clone(),
        )
    };
    let dark = app.plugins.dark.get();
    let p = *pal(dark);
    let surface_key = format!("window:{id}");
    let reads = app.plugins.list[i]
        .half
        .reads
        .borrow()
        .get(&surface_key)
        .cloned()
        .unwrap_or_default();
    let mut h = std::hash::DefaultHasher::new();
    (
        app.plugins.list[i].half.surface_version(app.plugins.list[i].script()),
        crate::plugin_host::epoch(),
        p.theme,
        p.generation,
        p.dark,
        cx::stamp(app, &reads),
        &title,
        focused,
        width.to_bits(),
        height.to_bits(),
    )
        .hash(&mut h);
    let stamp = h.finish();
    if !force && stamp == prev_stamp {
        return false;
    }
    let props = map([
        ("id", Data::String(id.to_owned())),
        ("title", Data::String(title)),
        ("focused", Data::Bool(focused)),
        ("width", Data::Number(f64::from(width))),
        ("height", Data::Number(f64::from(height))),
    ]);
    let parent_handle = app.app_handle();
    let built = host::with_aux_render_parent(parent_handle, || {
        surfaces::render(app, &p, i, &surface_key, &render_fn, props)
    });
    let generation = {
        let mgr = app.kernel.slots.get_mut(&AUX_MANAGER);
        let Some(entry) = mgr.entries.get_mut(&key) else {
            return false;
        };
        entry.generation = entry.generation.wrapping_add(1).max(1);
        entry.last_render_stamp = stamp;
        entry.generation
    };
    host::put_mailbox(mailbox_key, built);
    if let Some(app_h) = app_handle {
        let theme = app.settings.theme.clone();
        let scheme = app.settings.scheme;
        app_h.update(move |aux: &mut App, tx: &mut Tx| {
            aux.settings.theme = theme;
            aux.settings.scheme = scheme;
            if let Some(cfg) = aux.kernel.slots.get_mut(&AUX_HOST).config.as_mut() {
                cfg.generation = generation;
            }
            tx.instant();
        });
    }
    true
}

/// Forces a fresh render for one open auxiliary window (for example after a DPI/theme memo miss).
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn force_rerender(app: &mut App, plugin: &str, id: &str, _tx: &mut Tx) {
    let _ = render_entry(app, plugin, id, true);
}

/// Re-renders every open auxiliary window whose plugin state, theme, or props moved.
pub fn sync_renders(app: &mut App, _tx: &mut Tx) -> bool {
    let open_keys: Vec<(Rc<str>, String)> = app
        .kernel
        .slots
        .get(&AUX_MANAGER)
        .entries
        .iter()
        .filter(|(_, e)| e.phase.is_open())
        .map(|(k, _)| k.clone())
        .collect();
    if open_keys.is_empty() {
        return false;
    }
    let mut changed = false;
    for (plugin, id) in open_keys {
        changed |= render_entry(app, &plugin, &id, false);
    }
    changed
}

/// Wakes open auxiliary windows when live embedded surfaces paint new frames.
pub fn wake_open_windows(app: &App) {
    for entry in app.kernel.slots.get(&AUX_MANAGER).entries.values() {
        if entry.phase.is_open()
            && let Some(app_h) = &entry.app_handle
        {
            app_h.wake();
        }
    }
}

/// Closes every auxiliary window owned by `plugin_id` whose VM differs from `keep_vm`
/// (called on plugin dispose, disable, or hot-reload).
pub fn reap_plugin(app: &mut App, plugin_id: &str, keep_vm: Option<u64>) {
    let gone: Vec<(Rc<str>, String)> = app
        .kernel
        .slots
        .get(&AUX_MANAGER)
        .entries
        .iter()
        .filter(|((p, _), e)| &**p == plugin_id && e.vm_id != keep_vm)
        .map(|(k, _)| k.clone())
        .collect();
    if gone.is_empty() {
        return;
    }
    for key in gone {
        if let Some(mut entry) = app.kernel.slots.get_mut(&AUX_MANAGER).entries.remove(&key) {
            host::clear_mailbox(entry.mailbox_key);
            if let Some(app_h) = entry.app_handle.take() {
                app_h.close();
            } else if let Some(os_h) = entry.os_handle.take() {
                os_h.close();
            }
        }
    }
    if keep_vm.is_none() {
        clear_plugin_mirror(plugin_id);
    }
    crate::plugin_host::bump();
}

/// Closes every auxiliary window spawned by this parent window (on parent close/quit).
pub fn close_all(app: &mut App) {
    let entries = std::mem::take(&mut app.kernel.slots.get_mut(&AUX_MANAGER).entries);
    for ((plugin, id), mut entry) in entries {
        host::clear_mailbox(entry.mailbox_key);
        remove_mirror(&plugin, &id);
        if let Some(app_h) = entry.app_handle.take() {
            app_h.close();
        } else if let Some(os_h) = entry.os_handle.take() {
            os_h.close();
        }
    }
}

/// Version hash for `Dep::AuxWindow(plugin, id)`.
pub fn version(app: &App, plugin: &str, id: &str) -> u64 {
    let key = (Rc::<str>::from(plugin), id.to_owned());
    app.kernel
        .slots
        .get(&AUX_MANAGER)
        .entries
        .get(&key)
        .map_or(0, |e| e.phase.version_hash())
}

/// Version hash for `Dep::AuxWindows(plugin)` (`Windows:List`).
pub fn list_version(app: &App, plugin: &str) -> u64 {
    let mut h = std::hash::DefaultHasher::new();
    let mgr = app.kernel.slots.get(&AUX_MANAGER);
    if let Some(half) = app.plugins.half(plugin) {
        for c in &half.contribs.borrow().windows {
            c.spec.id.hash(&mut h);
            c.spec.title.hash(&mut h);
            let key = (Rc::<str>::from(plugin), c.spec.id.clone());
            mgr.entries.get(&key).map_or(0, |e| e.phase.version_hash()).hash(&mut h);
        }
    }
    h.finish()
}

/// Per-plugin auxiliary window state hashes for `Windows.Changed`.
pub fn changes(app: &App, plugin: &str) -> Vec<(String, u64)> {
    let mgr = app.kernel.slots.get(&AUX_MANAGER);
    let Some(half) = app.plugins.half(plugin) else {
        return Vec::new();
    };
    half.contribs
        .borrow()
        .windows
        .iter()
        .map(|c| {
            let key = (Rc::<str>::from(plugin), c.spec.id.clone());
            let v = mgr.entries.get(&key).map_or(0, |e| e.phase.version_hash());
            (c.spec.id.clone(), v)
        })
        .collect()
}
