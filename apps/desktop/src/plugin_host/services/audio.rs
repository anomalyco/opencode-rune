//! `Audio` service: cross-platform OS text-to-speech synthesis, audio clip playback, and
//! clipboard image reads into the plugin's `Images` store.

use std::rc::Rc;

use mlua::{FromLua, FromLuaMulti, Lua, MultiValue, Table, Value};
use opencode_plugin_runtime::audio::AudioSource;
use rune_luau::{Completer, Data, Host};

use super::video::{ResolvedMedia, resolve_media};
use super::{async_method, method, with_app};
use crate::plugin_host::cx::{self, Request};
use crate::plugin_host::plugin::Half;
use crate::plugin_host::vm::Vmx;

pub fn build(lua: &Lua, vmx: &Rc<Vmx>, t: &Table) -> mlua::Result<()> {
    async_method(lua, vmx, t, "SpeakAsync", "Audio.SpeakAsync")?;
    method(lua, t, "StopSpeaking", |_, ()| {
        with_app("Audio:StopSpeaking", |app| {
            app.plugins.shared.audio.borrow_mut().stop_speaking();
            Ok(())
        })
    })?;
    async_method(lua, vmx, t, "PlayFileAsync", "Audio.PlayFileAsync")?;
    method(lua, t, "Stop", |_, ()| {
        with_app("Audio:Stop", |app| {
            app.plugins.shared.audio.borrow_mut().stop();
            Ok(())
        })
    })?;
    async_method(lua, vmx, t, "ClipboardImageAsync", "Audio.ClipboardImageAsync")
}

pub fn asyncs(host: &Host<'_>, t: &Table, half: &Rc<Half>) -> mlua::Result<()> {
    let speak_half = half.clone();
    t.raw_set(
        "Audio.SpeakAsync",
        host.async_function("Audio:SpeakAsync", move |lua, a, done| speak(lua, a, done, &speak_half))?,
    )?;
    let play_half = half.clone();
    t.raw_set(
        "Audio.PlayFileAsync",
        host.async_function("Audio:PlayFileAsync", move |lua, a, done| play_file(lua, a, done, &play_half))?,
    )?;
    let clip_half = half.clone();
    t.raw_set(
        "Audio.ClipboardImageAsync",
        host.async_function("Audio:ClipboardImageAsync", move |_, _, done| clipboard_image(done, &clip_half))?,
    )
}

fn speak(lua: &Lua, a: MultiValue, done: Completer, half: &Rc<Half>) -> mlua::Result<()> {
    let (text, opts): (String, Option<Value>) = FromLuaMulti::from_lua_multi(a, lua)?;
    let (mut voice, mut rate) = (None, None);
    if let Some(opts) = opts
        && !opts.is_nil()
    {
        let data = Data::from_lua(opts, lua)?;
        voice = data.get("voice").as_str().map(str::to_owned);
        rate = data.get("rate").as_f64();
    }
    let plugin = half.id.clone();
    let vm = half.adopted_vm.get();
    cx::with_app(|app| {
        app.plugins.shared.audio.borrow_mut().speak(&plugin, vm, text, voice, rate, done);
    })
    .ok_or_else(|| mlua::Error::runtime("Audio:SpeakAsync needs a window"))?;
    Ok(())
}

fn play_file(lua: &Lua, a: MultiValue, done: Completer, half: &Rc<Half>) -> mlua::Result<()> {
    let (src, opts): (String, Option<Value>) = FromLuaMulti::from_lua_multi(a, lua)?;
    let mut volume = 1.0_f32;
    if let Some(opts) = opts
        && !opts.is_nil()
    {
        let data = Data::from_lua(opts, lua)?;
        if let Some(v) = data.get("volume").as_f64() {
            volume = (v as f32).clamp(0.0, 1.0);
        }
    }
    let plugin = half.id.clone();
    let vm = half.adopted_vm.get();
    cx::with_app(|app| {
        let source = match resolve_media(app, &plugin, &src) {
            ResolvedMedia::Url(u) => AudioSource::Url(u),
            ResolvedMedia::File(p) => AudioSource::File(p),
            #[cfg(not(target_arch = "wasm32"))]
            ResolvedMedia::AuthServer { server, path, ext } => AudioSource::AuthServer { server, path, ext },
            ResolvedMedia::Invalid(e) => AudioSource::Invalid(e),
        };
        app.plugins.shared.audio.borrow_mut().play_file(&plugin, vm, source, volume, done);
    })
    .ok_or_else(|| mlua::Error::runtime("Audio:PlayFileAsync needs a window"))?;
    Ok(())
}

fn clipboard_image(done: Completer, half: &Rc<Half>) -> mlua::Result<()> {
    if cx::with_app(|_| ()).is_none() {
        return Err(mlua::Error::runtime("Audio:ClipboardImageAsync needs a window"));
    }
    cx::ask(&half.id, Request::ReadClipboardImage { done });
    Ok(())
}
