//! Lightweight auxiliary Rune window host for plugin-contributed floating windows
//! (`ctx:AddWindow`). Runs in `PluginAuxWindow` mode on `WindowSpec<App>` without adding
//! any field to `struct App` (all per-window state lives in `opencode_kernel::Slot`).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

#[cfg(not(target_arch = "wasm32"))]
use rune::{AppSpec, WindowHandle, WindowSpec};
#[cfg(not(target_arch = "wasm32"))]
use rune::{Cx, col, el};
use rune::{AppHandle, El, Tx};

#[cfg(not(target_arch = "wasm32"))]
use super::machine::AuxWindowEvent;
use crate::App;
#[cfg(not(target_arch = "wasm32"))]
use crate::palette::pal;

/// Per-auxiliary-window host configuration stored in `App::kernel.slots` (zero `App` fields).
#[derive(Default)]
pub struct AuxHostSlot {
    pub config: Option<AuxHostConfig>,
}

pub struct AuxHostConfig {
    pub mailbox_key: u64,
    pub parent_app: AppHandle<App>,
    pub plugin_id: Rc<str>,
    pub window_id: String,
    pub transparent: bool,
    pub generation: u64,
    pub last_size: (f32, f32),
}

/// Kernel state slot present on auxiliary plugin windows.
pub static AUX_HOST: opencode_kernel::Slot<AuxHostSlot> = opencode_kernel::Slot::new();

thread_local! {
    /// UI-thread mailbox of freshly rendered `El` subtrees keyed by `mailbox_key`.
    static MAILBOX: RefCell<HashMap<u64, El>> = RefCell::new(HashMap::new());
    /// Active parent `AppHandle<App>` while rendering an auxiliary window's Luau `render`
    /// callback, so `ui.embed` wires aux-forwarding input handlers.
    static AUX_RENDER_PARENT: RefCell<Option<AppHandle<App>>> = const { RefCell::new(None) };
}

/// Stores a freshly rendered `El` subtree for auxiliary window `mailbox_key`.
pub(super) fn put_mailbox(mailbox_key: u64, tree: El) {
    MAILBOX.with(|m| {
        m.borrow_mut().insert(mailbox_key, tree);
    });
}

/// Takes the pending `El` subtree for `mailbox_key`, if one is waiting.
#[cfg(not(target_arch = "wasm32"))]
fn take_mailbox(mailbox_key: u64) -> Option<El> {
    MAILBOX.with(|m| m.borrow_mut().remove(&mailbox_key))
}

/// Drops any stashed `El` subtree when an auxiliary window closes.
pub(super) fn clear_mailbox(mailbox_key: u64) {
    MAILBOX.with(|m| {
        m.borrow_mut().remove(&mailbox_key);
    });
}

/// Runs `f` with `parent` marked as the active auxiliary-window render parent.
pub(super) fn with_aux_render_parent<R>(parent: Option<AppHandle<App>>, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<AppHandle<App>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            AUX_RENDER_PARENT.with(|cell| *cell.borrow_mut() = self.0.take());
        }
    }
    let prev = AUX_RENDER_PARENT.with(|cell| std::mem::replace(&mut *cell.borrow_mut(), parent));
    let _guard = Restore(prev);
    f()
}

/// Parent `AppHandle<App>` when the current Luau render is building an auxiliary window.
pub fn aux_render_parent() -> Option<AppHandle<App>> {
    AUX_RENDER_PARENT.with(|cell| cell.borrow().clone())
}

/// Whether `app` is a lightweight plugin auxiliary window.
pub fn is_aux(app: &App) -> bool {
    app.kernel.slots.get(&AUX_HOST).config.is_some()
}

/// Owning parent window's `AppHandle<App>` when `app` is a plugin auxiliary window.
pub fn parent_app(app: &App) -> Option<AppHandle<App>> {
    app.kernel.slots.get(&AUX_HOST).config.as_ref().map(|c| c.parent_app.clone())
}

/// Forwards queued `cx::Request`s from an auxiliary window's UI handler back to the owning
/// parent window so `Toast`, `Layout`, `Windows`, `Embeds`, `Commands`, etc. execute there.
pub fn forward_requests(app: &mut App) {
    let Some(parent) = parent_app(app) else { return };
    let asked = crate::plugin_host::cx::take_asked(app);
    if asked.is_empty() {
        parent.wake();
        return;
    }
    // Convert into Send-safe deferred delivery on the UI thread via thread-local queue.
    let key = app.kernel.slots.get(&AUX_HOST).config.as_ref().map_or(0, |c| c.mailbox_key);
    PENDING_FORWARD.with(|q| q.borrow_mut().entry(key).or_default().extend(asked));
    parent.update(move |parent_app: &mut App, tx: &mut Tx| {
        let items = PENDING_FORWARD.with(|q| q.borrow_mut().remove(&key).unwrap_or_default());
        for (plugin, req) in items {
            crate::plugin_host::cx::ask_in(parent_app, &plugin, req);
        }
        crate::plugin_host::requests::carry_out(parent_app, tx);
        let _ = super::sync_renders(parent_app, tx);
    });
}

thread_local! {
    /// UI-thread queue of `cx::Request`s forwarded from an auxiliary window to its parent.
    static PENDING_FORWARD: RefCell<HashMap<u64, Vec<(Rc<str>, crate::plugin_host::cx::Request)>>> =
        RefCell::new(HashMap::new());
}

/// Minimal `poll` for auxiliary windows: stays completely idle unless woken by parent updates.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn poll_aux(s: &mut App, now: f64, _tx: &mut Tx) -> bool {
    *s.clock = now;
    false
}

/// View function for a lightweight plugin auxiliary window.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn view(s: &App, cx: &mut Cx<App>) -> El {
    match cx.system_contrast() {
        Some(c) => crate::themes::set_active(crate::themes::contrast(&c)),
        None => crate::themes::set_active(&s.settings.theme),
    }
    let dark = s.dark(cx);
    let p = pal(dark);
    let Some(cfg) = s.kernel.slots.get(&AUX_HOST).config.as_ref() else {
        return el().w_full().h_full();
    };
    let mailbox_key = cfg.mailbox_key;
    let generation = cfg.generation;
    let transparent = cfg.transparent;
    let parent_miss = cfg.parent_app.clone();
    let plugin_miss = cfg.plugin_id.to_string();
    let win_miss = cfg.window_id.clone();
    let body = rune::memo::memo_with_hash(format!("plugin-aux-body-{mailbox_key}"), generation, || {
        if let Some(tree) = take_mailbox(mailbox_key) {
            tree
        } else {
            // Environment change (scale / color scheme) invalidated memo: ask parent to re-render.
            parent_miss.update(move |parent_app: &mut App, tx: &mut Tx| {
                super::force_rerender(parent_app, &plugin_miss, &win_miss, tx);
            });
            el().w_full().h_full()
        }
    });
    let parent_resize = cfg.parent_app.clone();
    let plugin_resize = cfg.plugin_id.to_string();
    let win_resize = cfg.window_id.clone();
    let mut root = col()
        .key(format!("plugin-aux-root-{mailbox_key}"))
        .w_full()
        .h_full()
        .on_layout_tx(move |aux: &mut App, [_, _, w, h], tx| {
            let changed = aux
                .kernel
                .slots
                .get_mut(&AUX_HOST)
                .config
                .as_mut()
                .is_some_and(|c| {
                    if (c.last_size.0 - w).abs() > 0.5 || (c.last_size.1 - h).abs() > 0.5 {
                        c.last_size = (w, h);
                        true
                    } else {
                        false
                    }
                });
            if changed {
                let p = plugin_resize.clone();
                let id = win_resize.clone();
                parent_resize.update(move |parent_app: &mut App, tx: &mut Tx| {
                    super::handle_event(parent_app, &p, &id, AuxWindowEvent::Resized { width: w, height: h }, tx);
                });
            }
            tx.live_only();
        })
        .child(body);
    if !transparent {
        root = root.fill(p.bg_base);
    }
    root
}

/// Parameters needed to spawn a native auxiliary OS window.
#[cfg(not(target_arch = "wasm32"))]
pub(super) struct SpawnParams {
    pub mailbox_key: u64,
    pub parent_app: AppHandle<App>,
    pub plugin_id: String,
    pub window_id: String,
    pub title: String,
    pub width: f32,
    pub height: f32,
    pub min_width: Option<f32>,
    pub min_height: Option<f32>,
    pub resizable: bool,
    pub always_on_top: bool,
    pub frameless: bool,
    pub transparent: bool,
    pub position: Option<(f64, f64)>,
    pub theme: String,
    pub scheme: crate::settings::Scheme,
    pub generation: u64,
}

#[cfg(not(target_arch = "wasm32"))]
fn on_aux_focus(s: &mut App, focused: bool, _: &mut Tx) {
    let Some(cfg) = s.kernel.slots.get(&AUX_HOST).config.as_ref() else { return };
    let parent = cfg.parent_app.clone();
    let plugin = cfg.plugin_id.to_string();
    let id = cfg.window_id.clone();
    parent.update(move |p: &mut App, tx: &mut Tx| {
        super::handle_event(p, &plugin, &id, AuxWindowEvent::FocusChanged(focused), tx);
    });
}

#[cfg(not(target_arch = "wasm32"))]
fn on_aux_close(s: &mut App, _: &mut Tx) {
    let Some(cfg) = s.kernel.slots.get(&AUX_HOST).config.as_ref() else { return };
    let parent = cfg.parent_app.clone();
    let plugin = cfg.plugin_id.to_string();
    let id = cfg.window_id.clone();
    parent.update(move |p: &mut App, tx: &mut Tx| {
        super::handle_event(p, &plugin, &id, AuxWindowEvent::Closed, tx);
    });
}

/// Spawns a lightweight native auxiliary Rune window and returns `(WindowHandle, AppHandle<App>)`.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn spawn_os_window(params: SpawnParams) -> (WindowHandle, AppHandle<App>) {
    let SpawnParams {
        mailbox_key,
        parent_app,
        plugin_id,
        window_id,
        title,
        width,
        height,
        min_width,
        min_height,
        resizable,
        always_on_top,
        frameless,
        transparent,
        position,
        theme,
        scheme,
        generation,
    } = params;
    let init_parent = parent_app.clone();
    let init_plugin = plugin_id.clone();
    let init_win = window_id.clone();
    let init_theme = theme;
    let app_spec = AppSpec {
        fonts: crate::fonts(),
        families: crate::appearance::launch_families(),
        poll: Some(poll_aux),
        ..AppSpec::new("OpenCode", (width, height), App::default, view)
    };
    let mut rune_app = rune::App::new(app_spec)
        .gpu_backend(rune::GpuBackend::Metal)
        .init(move || {
            let mut app = App::default();
            *app.window = crate::windows::Window::unsaved();
            app.settings.theme = init_theme;
            app.settings.scheme = scheme;
            app.kernel.slots.get_mut(&AUX_HOST).config = Some(AuxHostConfig {
                mailbox_key,
                parent_app: init_parent,
                plugin_id: init_plugin.into(),
                window_id: init_win,
                transparent,
                generation,
                last_size: (width, height),
            });
            app
        });
    if frameless {
        rune_app = rune_app.chrome(rune::Chrome {
            full_size_content: true,
            traffic_lights: None,
            drag_regions: true,
        });
    }
    let rune_app = rune_app.on_focus(on_aux_focus).on_close(on_aux_close);
    let app_handle = rune_app.handle();
    if !title.is_empty() {
        app_handle.update(move |_, tx| tx.set_title(title));
    }
    let mut spec = WindowSpec::from_app(format!("plugin-aux-{mailbox_key}"), rune_app);
    spec.options.borderless = frameless;
    spec.options.transparent = transparent;
    spec.options.always_on_top = always_on_top;
    spec.options.resizable = resizable;
    spec.options.min_size = Some((
        min_width.unwrap_or(0.0).max(0.0),
        min_height.unwrap_or(0.0).max(0.0),
    ));
    let created_parent = parent_app;
    let created_plugin = plugin_id;
    let created_win = window_id;
    spec = spec.on_created(move |native| {
        if let Some((x, y)) = position {
            native.set_logical_position((x, y));
        }
        let p = created_plugin.clone();
        let id = created_win.clone();
        created_parent.update(move |parent: &mut App, tx: &mut Tx| {
            super::on_os_created(parent, &p, &id, native, tx);
        });
    });
    let handle = rune::open_window(spec);
    (handle, app_handle)
}
