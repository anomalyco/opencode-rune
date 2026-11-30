//! Desktop `Secrets` service adapter over `opencode_plugin_runtime::secrets`
//! (OS-backed per-plugin keyring, strictly namespaced to `opencode.plugin.<id>`, fail-closed).

#![forbid(unsafe_code)]

use std::rc::Rc;

use mlua::{Lua, Table};
use rune_luau::{Data, Host};

use super::{async_method, method};
use crate::plugin_host::plugin::Half;
use crate::plugin_host::vm::Vmx;

pub fn build(lua: &Lua, vmx: &Rc<Vmx>, t: &Table) -> mlua::Result<()> {
    method(lua, t, "Available", |_, ()| Ok(opencode_plugin_runtime::secrets::available()))?;
    async_method(lua, vmx, t, "GetAsync", "Secrets.GetAsync")?;
    async_method(lua, vmx, t, "SetAsync", "Secrets.SetAsync")?;
    async_method(lua, vmx, t, "DeleteAsync", "Secrets.DeleteAsync")
}

pub fn asyncs(host: &Host<'_>, t: &Table, half: &Rc<Half>) -> mlua::Result<()> {
    let p_get = half.id.to_string();
    t.raw_set(
        "Secrets.GetAsync",
        host.async_function("Secrets:GetAsync", move |lua, a, done| {
            let (key,): (String,) = mlua::FromLuaMulti::from_lua_multi(a, lua)?;
            let plugin = p_get.clone();
            crate::plugin_host::tasks::run(move || {
                let val = opencode_plugin_runtime::secrets::get(&plugin, &key);
                done.complete(val.map_or(Data::Nil, Data::String));
            });
            Ok(())
        })?,
    )?;
    let p_set = half.id.to_string();
    t.raw_set(
        "Secrets.SetAsync",
        host.async_function("Secrets:SetAsync", move |lua, a, done| {
            let (key, value): (String, String) = mlua::FromLuaMulti::from_lua_multi(a, lua)?;
            let plugin = p_set.clone();
            crate::plugin_host::tasks::run(move || {
                let ok = opencode_plugin_runtime::secrets::set(&plugin, &key, &value);
                done.complete(Data::Bool(ok));
            });
            Ok(())
        })?,
    )?;
    let p_del = half.id.to_string();
    t.raw_set(
        "Secrets.DeleteAsync",
        host.async_function("Secrets:DeleteAsync", move |lua, a, done| {
            let (key,): (String,) = mlua::FromLuaMulti::from_lua_multi(a, lua)?;
            let plugin = p_del.clone();
            crate::plugin_host::tasks::run(move || {
                let ok = opencode_plugin_runtime::secrets::delete(&plugin, &key);
                done.complete(Data::Bool(ok));
            });
            Ok(())
        })?,
    )
}
