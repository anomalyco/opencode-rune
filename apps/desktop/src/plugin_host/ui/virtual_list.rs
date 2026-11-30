//! Host wrapper around `rune-luau`'s built-in `ui.virtualList` adding `scrollToIndex?: integer`
//! (1-based, matching `renderRow` and `onVisibleRows`). Tracks the last scrolled index per
//! `(plugin, listKey)` in a kernel-registered slot so unchanged re-renders trigger zero extra
//! scroll requests, and forwards a clean props table when `scrollToIndex` is present.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use mlua::{Function, Lua, Table, Value};
use opencode_kernel::Slot;
use rune::Tx;

use crate::App;
use crate::plugin_host::cx;
use crate::plugin_host::vm::Vmx;

const MAX_TRACKED_PER_PLUGIN: usize = 64;

#[derive(Default)]
pub struct VirtualListScroll {
    last: RefCell<HashMap<(String, String), usize>>,
}

/// Kernel-registered slot tracking the last applied `scrollToIndex` per plugin virtual list.
pub(crate) static VIRTUAL_LIST_SCROLL: Slot<VirtualListScroll> = Slot::new();

/// Clears tracked virtual-list scroll targets for `plugin` on stop or reload.
pub fn clear_plugin(app: &mut App, plugin: &str) {
    let mut map = app.kernel.slots.untracked(&VIRTUAL_LIST_SCROLL).last.borrow_mut();
    map.retain(|(p, _), _| p != plugin);
}

/// Wraps `@rune/ui`'s `virtualList` constructor to handle optional 1-based `scrollToIndex`.
pub fn wrap(lua: &Lua, vmx: &Rc<Vmx>) -> mlua::Result<()> {
    let mods: Table = lua.named_registry_value("_REGISTEREDMODULES")?;
    let ui: Table = mods.raw_get("@rune/ui")?;
    let orig: Function = ui.raw_get("virtualList")?;
    let plugin = vmx.half.id.clone();
    let wrapped = lua.create_function(move |lua, props: Value| {
        let Value::Table(t) = props else {
            return orig.call::<Value>(props);
        };
        let scroll_val: Value = t.raw_get("scrollToIndex")?;
        if scroll_val.is_nil() {
            if let Ok(key) = read_list_key(&t) {
                cx::with_app(|app| {
                    let mut map = app.kernel.slots.untracked(&VIRTUAL_LIST_SCROLL).last.borrow_mut();
                    map.remove(&(plugin.to_string(), key));
                });
            }
            return orig.call::<Value>(Value::Table(t));
        }
        let raw_idx = match scroll_val {
            Value::Integer(n) => n,
            Value::Number(f) if f.is_finite() => f.trunc() as i64,
            _ => return Err(mlua::Error::runtime("ui.virtualList scrollToIndex must be a number")),
        };
        let count = match t.raw_get::<Value>("count")? {
            Value::Integer(n) => n.max(0) as usize,
            Value::Number(f) if f.is_finite() => f.max(0.0) as usize,
            _ => 0,
        };
        if raw_idx >= 1 && count > 0 {
            let idx = (raw_idx as usize).min(count);
            let list_key = read_list_key(&t)?;
            let inline = matches!(t.raw_get::<Value>("scrollY")?, Value::Boolean(false));
            let row_key = match t.raw_get::<Value>("rowKey")? {
                Value::Function(f) => f.call::<String>(idx)?,
                _ => (idx - 1).to_string(),
            };
            cx::with_app(|app| {
                let mut map = app.kernel.slots.untracked(&VIRTUAL_LIST_SCROLL).last.borrow_mut();
                let entry_key = (plugin.to_string(), list_key.clone());
                if map.get(&entry_key).copied() != Some(idx) {
                    if !map.contains_key(&entry_key) {
                        let owned = map.keys().filter(|(p, _)| p == plugin.as_ref()).count();
                        if owned >= MAX_TRACKED_PER_PLUGIN
                            && let Some(drop_key) = map.keys().find(|(p, _)| p == plugin.as_ref()).cloned()
                        {
                            map.remove(&drop_key);
                        }
                    }
                    map.insert(entry_key, idx);
                    drop(map);
                    app.later(Box::new(move |_: &mut App, tx: &mut Tx| {
                        tx.instant();
                        if inline {
                            tx.scroll_into_view(format!("{list_key}/{row_key}"));
                        } else {
                            tx.scroll_into_view_in(list_key, row_key);
                        }
                    }));
                }
            });
        }
        let copy = lua.create_table()?;
        for pair in t.pairs::<Value, Value>() {
            let (k, v) = pair?;
            if let Value::String(ref s) = k
                && s.as_bytes() == b"scrollToIndex"
            {
                continue;
            }
            copy.raw_set(k, v)?;
        }
        orig.call::<Value>(Value::Table(copy))
    })?;
    ui.raw_set("virtualList", wrapped)
}

fn read_list_key(t: &Table) -> mlua::Result<String> {
    match t.raw_get::<Value>("key")? {
        Value::String(s) => Ok(s.to_str()?.to_owned()),
        Value::Integer(n) => Ok(n.to_string()),
        Value::Number(f) => Ok(format!("{f}")),
        _ => Ok("list".to_owned()),
    }
}
