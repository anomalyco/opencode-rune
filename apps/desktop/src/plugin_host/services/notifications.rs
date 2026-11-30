//! `Notifications` service: actionable deduplicated OS notifications that follow the user's
//! Agent / Errors notification and sound settings, with `onClick` callbacks cleaned up on
//! plugin reload or stop.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

use mlua::{FromLua, Function, Lua, Table, Value};
use opencode_kit::servers::ServerKey;
use opencode_plugin_spec as spec;
#[cfg(not(target_arch = "wasm32"))]
use rune::Tx;
use rune_luau::Data;

use super::method;
use crate::App;
use crate::plugin_host::cx::{self, Request};
use crate::plugin_host::plugin;
use crate::plugin_host::vm::Vmx;

/// Maximum pending `onClick` callbacks kept per window (or app half) before oldest eviction.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
const MAX_CALLBACKS: usize = 64;

/// Queued `Notifications:Notify` request from either a window or app plugin half.
pub struct NotifyRequest {
    pub id: Option<String>,
    pub title: String,
    pub body: String,
    pub session: Option<String>,
    pub server: Option<String>,
    pub variant: spec::NotificationVariant,
    pub sound: bool,
    pub on_click: Option<Function>,
    pub half_kind: plugin::Kind,
    pub vm_id: Option<u64>,
}

struct ClickCallback {
    plugin_id: Rc<str>,
    vm_id: Option<u64>,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    func: Function,
}

/// Per-window kernel slot holding window-half notification `onClick` callbacks.
#[derive(Default)]
pub struct PluginNotifications {
    next_id: u64,
    callbacks: HashMap<u64, ClickCallback>,
    order: VecDeque<u64>,
}

impl PluginNotifications {
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    fn insert(&mut self, cb: ClickCallback) -> u64 {
        while self.callbacks.len() >= MAX_CALLBACKS
            && let Some(oldest) = self.order.pop_front()
        {
            self.callbacks.remove(&oldest);
        }
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let id = self.next_id;
        self.callbacks.insert(id, cb);
        self.order.push_back(id);
        id
    }

    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    fn remove(&mut self, id: u64) -> Option<ClickCallback> {
        self.order.retain(|&k| k != id);
        self.callbacks.remove(&id)
    }

    fn reap(&mut self, plugin_id: &str, keep_vm: Option<u64>) {
        self.callbacks.retain(|_, cb| !(&*cb.plugin_id == plugin_id && (keep_vm.is_none() || cb.vm_id != keep_vm)));
        self.order.retain(|id| self.callbacks.contains_key(id));
    }
}

/// Per-window kernel state slot for plugin notification `onClick` callbacks.
pub static PLUGIN_NOTIFICATIONS: opencode_kernel::Slot<PluginNotifications> = opencode_kernel::Slot::new();

thread_local! {
    /// Process-wide app-half notification `onClick` callbacks (pruned on `app_half::stop`).
    static APP_CALLBACKS: RefCell<PluginNotifications> = RefCell::new(PluginNotifications::default());
    /// Fallback dedup ring on `wasm32` where `features/notifications` is omitted.
    #[cfg(target_arch = "wasm32")]
    static WASM_CLAIMED: RefCell<VecDeque<String>> = const { RefCell::new(VecDeque::new()) };
}

/// Builds the `Notifications` Luau service table.
pub fn build(lua: &Lua, vmx: &Rc<Vmx>, t: &Table) -> mlua::Result<()> {
    let plugin = vmx.half.id.clone();
    let half_kind = vmx.half.kind;
    let vm_cell = vmx.vm.clone();
    method(lua, t, "Notify", move |lua, spec_val: Value| {
        let on_click = match &spec_val {
            Value::Table(tbl) => tbl.raw_get::<Option<Function>>("onClick")?,
            _ => None,
        };
        let s: spec::NotificationSpec = Data::from_lua(spec_val, lua)?
            .decode()
            .map_err(|e| mlua::Error::runtime(format!("NotificationSpec: {e}")))?;
        let vm = vm_cell.get();
        cx::ask(
            &plugin,
            Request::Notify(NotifyRequest {
                id: s.id.map(|id| id.trim().to_owned()).filter(|id| !id.is_empty()),
                title: s.title,
                body: s.body.unwrap_or_default(),
                session: s.session_id.filter(|id| !id.is_empty()),
                server: s.server.filter(|sv| !sv.is_empty()),
                variant: s.variant.unwrap_or_default(),
                sound: s.sound == Some(true),
                on_click,
                half_kind,
                vm_id: (vm != 0).then_some(vm),
            }),
        );
        Ok(())
    })
}

/// Carries out a queued `Notifications:Notify` request against `app`.
pub fn deliver(app: &mut App, plugin: &Rc<str>, req: NotifyRequest) {
    let server_key = match req.server.as_deref() {
        Some(raw) => ServerKey::new(raw),
        None => crate::servers::runtime::active(app).clone(),
    };
    if let Some(sid) = req.session.as_deref()
        && crate::session_menu::preferences::silenced(app, &server_key, sid)
    {
        return;
    }
    if let Some(dedup_id) = req.id.as_deref()
        && !claim_dedup(plugin, dedup_id)
    {
        return;
    }
    let is_error = matches!(req.variant, spec::NotificationVariant::Error);
    if req.sound && app.persists() {
        let clip = if is_error {
            app.settings.sounds.errors.as_deref()
        } else {
            app.settings.sounds.agent.as_deref()
        };
        if let Some(clip) = clip {
            crate::sounds::play(clip);
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let registered = req.on_click.map(|func| {
            let cb = ClickCallback { plugin_id: plugin.clone(), vm_id: req.vm_id, func };
            let id = match req.half_kind {
                plugin::Kind::Window => app.kernel.slots.get_mut(&PLUGIN_NOTIFICATIONS).insert(cb),
                plugin::Kind::App => APP_CALLBACKS.with_borrow_mut(|s| s.insert(cb)),
            };
            let prefix = match req.half_kind {
                plugin::Kind::Window => "w",
                plugin::Kind::App => "a",
            };
            (req.half_kind, id, format!("{prefix}:{id}"))
        });
        let cb_ref = registered.as_ref().map(|(_, _, s)| s.as_str());
        let posted = crate::notifications::post_plugin_os(
            app,
            &crate::notifications::PluginNotice {
                plugin_id: plugin,
                dedup_id: req.id.as_deref(),
                title: &req.title,
                body: &req.body,
                session: req.session.as_deref(),
                server: server_key.as_str(),
                is_error,
                callback_id: cb_ref,
            },
        );
        if !posted
            && let Some((kind, id, _)) = registered
        {
            match kind {
                plugin::Kind::Window => {
                    app.kernel.slots.get_mut(&PLUGIN_NOTIFICATIONS).remove(id);
                }
                plugin::Kind::App => {
                    APP_CALLBACKS.with_borrow_mut(|s| s.remove(id));
                }
            }
        }
    }
    #[cfg(target_arch = "wasm32")]
    let _ = (req.title, req.body, req.on_click, req.half_kind, req.vm_id);
}

fn claim_dedup(plugin: &str, dedup_id: &str) -> bool {
    #[cfg(not(target_arch = "wasm32"))]
    {
        crate::notifications::claim_plugin_notice(plugin, dedup_id)
    }
    #[cfg(target_arch = "wasm32")]
    {
        let key = format!("plugin:{plugin}\0{dedup_id}");
        WASM_CLAIMED.with_borrow_mut(|c| {
            if c.iter().any(|k| k == &key) {
                return false;
            }
            if c.len() >= 500 {
                c.pop_front();
            }
            c.push_back(key);
            true
        })
    }
}

/// Invokes a registered plugin `onClick` callback after the user clicked its OS notification.
#[cfg(not(target_arch = "wasm32"))]
pub fn on_clicked(app: &mut App, plugin_id: &str, callback_id: &str, tx: &mut Tx) {
    let Some((prefix, raw_id)) = callback_id.split_once(':') else { return };
    let Ok(id) = raw_id.parse::<u64>() else { return };
    match prefix {
        "w" => {
            let Some(cb) = app.kernel.slots.get_mut(&PLUGIN_NOTIFICATIONS).remove(id) else { return };
            if &*cb.plugin_id != plugin_id {
                return;
            }
            let script_idx = app.plugins.list.iter().position(|pl| {
                pl.half.id == cb.plugin_id && pl.running() && pl.script().and_then(|sc| sc.vm_id()) == cb.vm_id
            });
            if let Some(i) = script_idx {
                crate::plugin_host::commands::spawn(app, i, &cb.func, (), tx);
            }
        }
        "a" => {
            let Some(cb) = APP_CALLBACKS.with_borrow_mut(|s| s.remove(id)) else { return };
            if &*cb.plugin_id != plugin_id {
                return;
            }
            crate::plugin_host::runtime::app_half::each(|a| {
                if a.half.id == cb.plugin_id && a.script.vm_id() == cb.vm_id {
                    cx::enter(app, || a.script.spawn_fn(&cb.func, (), Some(&mut *tx)).ok());
                    Some(())
                } else {
                    None
                }
            });
            crate::plugin_host::bridge::requests::carry_out(app, tx);
        }
        _ => {}
    }
}

/// Reaps window-half notification callbacks (and OS toasts on full stop) for `plugin_id`.
pub fn reap_window(app: &mut App, plugin_id: &str, keep_vm: Option<u64>) {
    app.kernel.slots.get_mut(&PLUGIN_NOTIFICATIONS).reap(plugin_id, keep_vm);
    #[cfg(not(target_arch = "wasm32"))]
    if keep_vm.is_none() {
        crate::notifications::clear_plugin_notifications(app, plugin_id);
    }
}

/// Reaps app-half notification callbacks when a plugin's app half stops.
pub fn reap_app(plugin_id: &str) {
    APP_CALLBACKS.with_borrow_mut(|s| s.reap(plugin_id, None));
}
