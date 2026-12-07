//! Built-in GUI plugin state migration for Official Desktop cutover.
//!
//! Migrates all compatible built-in plugin stores — including saved **SSH servers**, **WSL distros**,
//! **last-known `plugin.servers` inventory**, **pairing** (`keepScreenActive`, `address`),
//! **browser preferences** (`links`, `agentPages`, `advanced`, `remoteSignIns`) & **site permissions**
//! (`rune.sitePermissions`), **Open in** editor (`plugin.file/openInApp`), **review** (`diff`, `panel`),
//! and **updater** preferences (`releaseNotes`, `autoCheck`, `installOnQuit`).
//!
//! Renderer vs. main-process fallback rules differ in Electron:
//! - Renderer stores: `opencode.global.dat` keys `plugin.<id>.<key>` -> `extension.<id>.<key>`
//!   (`packages/app/src/runtime/plugin/stores.ts:42-70`).
//! - Main stores: `state(name = "plugin.<id>", key)` -> `state(name = "extension.<id>", key)` ->
//!   declared legacy sources (`packages/desktop/src/main/plugin/storage.ts:27-47`).
//!
//! Deliberately NOT migrated (genuinely incompatible across runtimes/builds):
//! - `plugin` table (Electron third-party plugins != Rune Psychoscript plugins with SHA-256 trust)
//! - `plugin.updater/{ready,seen}` (staged Electron build receipt / Electron release-notes version)
//! - `plugin.browser/{history,tabs,restore:*}` (incompatible URI schemes / `tab_<UUID>` vs `u64` IDs)
//! - `plugin.browser/preferences.welcomed` (kept unset so browser cookie-import hint remains visible)

use serde_json::{Map, Value, json};

use super::legacy::OfficialState;

const MAX_PLUGIN_VALUE_BYTES: usize = 128 * 1024;
const MAX_SSH_SERVERS: usize = 256;
const MAX_WSL_SERVERS: usize = 128;
const MAX_SITE_PERMS: usize = 512;

/// Allow-listed "Open in" app IDs (`features/open-in/src/lib.rs:45-80`,
/// `packages/gui-plugins/src/file/apps.ts:3-25`).
const ALLOWED_OPEN_IN_APPS: &[&str] = &[
    "finder",
    "vscode",
    "cursor",
    "zed",
    "textmate",
    "antigravity",
    "terminal",
    "iterm2",
    "ghostty",
    "warp",
    "xcode",
    "android-studio",
    "powershell",
    "windows-terminal",
    "pwsh",
    "sublime-text",
];

const ALLOWED_SITE_PERMISSIONS: &[&str] = &[
    "camera",
    "microphone",
    "location",
    "notifications",
    "clipboard-read",
];

/// Reads a renderer built-in plugin store (`opencode.global.dat`: `plugin.<id>.<key>`, falling
/// back to `extension.<id>.<key>`, `packages/app/src/runtime/plugin/stores.ts:42-70`).
pub(super) fn read_renderer_plugin(
    state: &OfficialState<'_>,
    plugin_id: &str,
    key: &str,
) -> Result<Option<Value>, String> {
    for prefix in ["plugin", "extension"] {
        let full = format!("{prefix}.{plugin_id}.{key}");
        if let Some(raw) = state.get("opencode.global.dat", &full, MAX_PLUGIN_VALUE_BYTES)?
            && let Ok(v) = serde_json::from_str::<Value>(&raw)
            && !v.is_null()
        {
            return Ok(Some(v));
        }
    }
    Ok(None)
}

/// Reads a main-process built-in plugin store (`state(name="plugin.<id>", key)`, falling back to
/// older namespace `"extension.<id>"`, `packages/desktop/src/main/plugin/storage.ts:27-47`).
fn read_main_plugin(state: &OfficialState<'_>, plugin_id: &str, key: &str) -> Result<Option<Value>, String> {
    for prefix in ["plugin", "extension"] {
        let ns = format!("{prefix}.{plugin_id}");
        if let Some(raw) = state.get(&ns, key, MAX_PLUGIN_VALUE_BYTES)?
            && let Ok(v) = serde_json::from_str::<Value>(&raw)
            && !v.is_null()
        {
            return Ok(Some(v));
        }
    }
    Ok(None)
}

/// Unwraps a legacy JSON value that earlier Desktop builds stored double-encoded as a JSON string
/// (`plugins/ssh/app.js:35-38`, `plugins/wsl/app.js:34-36`).
fn unwrap_json_string(v: Value) -> Value {
    match v {
        Value::String(ref s) => serde_json::from_str::<Value>(s).unwrap_or(v),
        other => other,
    }
}

fn parse_bool_or_enabled(v: Value) -> Option<bool> {
    v.as_bool().or_else(|| v.get("enabled").and_then(Value::as_bool))
}

/// Collects all compatible built-in plugin stores (including SSH, WSL, `plugin.servers`, pairing,
/// browser preferences & site permissions, file open-in, review, and updater preferences).
pub(super) fn collect_plugin_prefs(
    state: &OfficialState<'_>,
    native_settings: &Value,
    raw_layout: Option<&Value>,
    raw_review_panel: Option<&Value>,
    raw_v3: Option<&Value>,
    budget: &mut usize,
) -> Result<Vec<(String, String, String)>, String> {
    let mut rows = Vec::new();
    let mut push = |ns: &str, key: &str, val: Value| {
        let text = val.to_string();
        if text.len() <= MAX_PLUGIN_VALUE_BYTES && text.len() <= *budget {
            *budget -= text.len();
            rows.push((ns.to_owned(), key.to_owned(), text));
        }
    };

    // 1. Saved SSH servers (`plugin.ssh/servers`, fallback `extension.ssh/servers`,
    //    then legacy `opencode.settings["ssh.servers"]`; `gui-plugins/src/ssh/main.ts:14-18`).
    let ssh_raw = read_main_plugin(state, "ssh", "servers")?
        .or_else(|| native_settings.get("ssh.servers").cloned());
    if let Some(clean) = ssh_raw.and_then(sanitize_ssh_servers) {
        push("plugin.ssh", "servers", clean);
    }

    // 2. Saved WSL distros (`plugin.wsl/servers`, fallback `extension.wsl/servers`,
    //    then legacy `opencode.settings["wslServers"]`; `gui-plugins/src/wsl/main.ts:25-29`).
    let wsl_raw = read_main_plugin(state, "wsl", "servers")?
        .or_else(|| native_settings.get("wslServers").cloned());
    if let Some(clean) = wsl_raw.and_then(sanitize_wsl_servers) {
        push("plugin.wsl", "servers", clean);
    }

    // 3. Last-known plugin server inventory (`opencode.global.dat`: `plugin.servers` -> `extension.servers`)
    //    so saved SSH/WSL servers render immediately on Frame 1 before their plugins finish probing
    //    (`crates/opencode-plugin-runtime/src/server_sources.rs:191-216`).
    for key in ["plugin.servers", "extension.servers"] {
        if let Some(raw) = state.get("opencode.global.dat", key, MAX_PLUGIN_VALUE_BYTES)?
            && let Ok(v) = serde_json::from_str::<Value>(&raw)
            && let Some(clean) = sanitize_plugin_servers(&v)
        {
            push("opencode.global.dat", "plugin.servers", clean);
            break;
        }
    }

    // 4. Pairing (`keepScreenActive`, legacy `state("opencode.settings", "keepScreenActive")`,
    //    and saved pairing `address`; `gui-plugins/src/pairing/{main,index}.ts`).
    let keep_awake = read_main_plugin(state, "pairing", "keepScreenActive")?
        .and_then(parse_bool_or_enabled)
        .or_else(|| {
            state
                .get("opencode.settings", "keepScreenActive", 32)
                .ok()
                .flatten()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .and_then(parse_bool_or_enabled)
        });
    if let Some(on) = keep_awake {
        push("plugin.pairing", "keepScreenActive", json!(on));
    }
    if let Some(addr) = read_renderer_plugin(state, "pairing", "address")? {
        match addr.get("url") {
            Some(Value::Null) => push("plugin.pairing", "address", json!({ "url": null })),
            Some(Value::String(u)) if !u.trim().is_empty() && u.len() <= 2048 => {
                push("plugin.pairing", "address", json!({ "url": u.trim() }));
            }
            _ => {}
        }
    }

    // 5. `plugin.file.app` (`{ app }`, fallback `open.app`) -> `plugin.file / openInApp` (JSON string)
    let open_app = read_renderer_plugin(state, "file", "app")?
        .and_then(|v| v.get("app").and_then(Value::as_str).map(str::to_owned))
        .or_else(|| {
            state
                .get("opencode.global.dat", "open.app", 1024)
                .ok()
                .flatten()
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .and_then(|v| v.get("app").and_then(Value::as_str).or_else(|| v.as_str()).map(str::to_owned))
        });
    if let Some(app) = open_app.filter(|a| ALLOWED_OPEN_IN_APPS.contains(&a.as_str())) {
        push("plugin.file", "openInApp", json!(app));
    }

    // 6. `plugin.review.diff` (fallback `layout.review.diffStyle`) -> `plugin.review / diff`
    let diff_style = read_renderer_plugin(state, "review", "diff")?
        .and_then(|v| v.get("diffStyle").and_then(Value::as_str).map(str::to_owned))
        .or_else(|| {
            raw_layout
                .and_then(|l| l.get("review"))
                .and_then(|r| r.get("diffStyle"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    if let Some(ds) = diff_style.filter(|s| matches!(s.as_str(), "unified" | "split")) {
        push("plugin.review", "diff", json!({ "diffStyle": ds }));
    }

    // 7. `plugin.review.panel` (fallback `review-panel-v2.expandMode`) -> `plugin.review / panel`
    let expand_mode = read_renderer_plugin(state, "review", "panel")?
        .and_then(|v| v.get("expandMode").and_then(Value::as_str).map(str::to_owned))
        .or_else(|| raw_review_panel.and_then(|r| r.get("expandMode")).and_then(Value::as_str).map(str::to_owned));
    if let Some(em) = expand_mode.filter(|s| matches!(s.as_str(), "expand" | "collapse")) {
        push("plugin.review", "panel", json!({ "expandMode": em }));
    }

    // 8. `plugin.updater`: releaseNotes, autoCheck, installOnQuit (never `ready` or `seen`)
    let rel_notes = read_renderer_plugin(state, "updater", "releaseNotes")?
        .and_then(|v| v.get("enabled").and_then(Value::as_bool))
        .or_else(|| raw_v3.and_then(|v| v.get("general")).and_then(|g| g.get("releaseNotes")).and_then(Value::as_bool));
    if let Some(on) = rel_notes {
        push("plugin.updater", "releaseNotes", json!({ "enabled": on }));
    }
    if let Some(on) = read_main_plugin(state, "updater", "autoCheck")?.and_then(parse_bool_or_enabled) {
        push("plugin.updater", "autoCheck", json!({ "enabled": on }));
    }
    if let Some(on) = read_main_plugin(state, "updater", "installOnQuit")?.and_then(parse_bool_or_enabled) {
        push("plugin.updater", "installOnQuit", json!({ "enabled": on }));
    }

    // 9. `plugin.browser`: preferences (`links`, `agentPages`, `advanced`, `remoteSignIns`) + `rune.sitePermissions`
    let mut browser_prefs = Map::new();
    if let Some(bp) = read_renderer_plugin(state, "browser", "preferences")?
        && let Some(obj) = bp.as_object()
    {
        for k in ["links", "agentPages", "advanced"] {
            if let Some(b) = obj.get(k).and_then(Value::as_bool) {
                browser_prefs.insert(k.into(), json!(b));
            }
        }
    }
    if let Some(on) = read_main_plugin(state, "browser", "remote-sign-ins")?.and_then(parse_bool_or_enabled) {
        browser_prefs.insert("remoteSignIns".into(), json!(on));
    }
    if !browser_prefs.is_empty() {
        push("plugin.browser", "preferences", Value::Object(browser_prefs));
    }
    if let Some(sp) = read_main_plugin(state, "browser", "site-permissions")?
        && let Some(clean) = sanitize_site_permissions(&sp)
    {
        push("plugin.browser", "rune.sitePermissions", clean);
    }

    Ok(rows)
}

fn sanitize_ssh_servers(raw: Value) -> Option<Value> {
    let v = unwrap_json_string(raw);
    let arr = v.as_array()?;
    let mut out = Vec::new();
    for item in arr.iter().take(MAX_SSH_SERVERS) {
        let Some(obj) = item.as_object() else { continue };
        let (Some(id), Some(target)) = (
            obj.get("id").and_then(Value::as_str).filter(|s| !s.is_empty() && s.len() <= 256),
            obj.get("target").and_then(Value::as_str).filter(|s| !s.is_empty() && s.len() <= 512),
        ) else {
            continue;
        };
        let name = obj.get("name").and_then(Value::as_str).filter(|s| s.len() <= 256).unwrap_or("");
        out.push(json!({ "id": id, "target": target, "name": name }));
    }
    (!out.is_empty()).then_some(Value::Array(out))
}

fn sanitize_wsl_servers(raw: Value) -> Option<Value> {
    let v = unwrap_json_string(raw);
    let list = v.get("servers").and_then(Value::as_array).or_else(|| v.as_array())?;
    let mut out = Vec::new();
    for item in list.iter().take(MAX_WSL_SERVERS) {
        let Some(obj) = item.as_object() else { continue };
        let Some(distro) = obj.get("distro").and_then(Value::as_str).filter(|s| !s.is_empty() && s.len() <= 256) else {
            continue;
        };
        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.len() <= 256)
            .map_or_else(|| format!("wsl:{distro}"), str::to_owned);
        out.push(json!({ "id": id, "distro": distro }));
    }
    (!out.is_empty()).then(|| json!({ "servers": out }))
}

fn sanitize_plugin_servers(v: &Value) -> Option<Value> {
    let obj = v.as_object()?;
    let mut out = Map::new();
    for (plugin_id, entry) in obj.iter().take(32) {
        if plugin_id.is_empty() || plugin_id.len() > 128 {
            continue;
        }
        let Some(em) = entry.as_object() else { continue };
        let Some(order) = em.get("order").and_then(|o| o.as_i64().or_else(|| o.as_f64().filter(|f| f.is_finite()).map(|f| f.trunc() as i64))) else {
            continue;
        };
        let Some(arr) = em.get("servers").and_then(Value::as_array) else { continue };
        let mut servers = Vec::new();
        for s in arr.iter().take(256) {
            let Some(sm) = s.as_object() else { continue };
            let (Some(id), Some(name)) = (
                sm.get("id").and_then(Value::as_str).filter(|x| !x.is_empty() && x.len() <= 256),
                sm.get("name").and_then(Value::as_str).filter(|x| x.len() <= 256),
            ) else {
                continue;
            };
            let mut rec = Map::new();
            rec.insert("id".into(), json!(id));
            rec.insert("name".into(), json!(name));
            if let Some(label) = sm.get("label").and_then(Value::as_str).filter(|x| !x.is_empty() && x.len() <= 256) {
                rec.insert("label".into(), json!(label));
            }
            if let Some(listed) = sm.get("listed").and_then(Value::as_bool) {
                rec.insert("listed".into(), json!(listed));
            }
            servers.push(Value::Object(rec));
        }
        out.insert(plugin_id.clone(), json!({ "order": order, "servers": servers }));
    }
    (!out.is_empty()).then_some(Value::Object(out))
}

fn sanitize_site_permissions(v: &Value) -> Option<Value> {
    let arr = v.as_array()?;
    let mut out = Vec::new();
    for item in arr.iter().take(MAX_SITE_PERMS) {
        let Some(obj) = item.as_object() else { continue };
        let (Some(origin), Some(perm), Some(setting)) = (
            obj.get("origin").and_then(Value::as_str).map(str::trim).filter(|s| is_valid_perm_origin(s)),
            obj.get("permission").and_then(Value::as_str).filter(|p| ALLOWED_SITE_PERMISSIONS.contains(p)),
            obj.get("setting").and_then(Value::as_str).filter(|s| matches!(*s, "allow" | "block")),
        ) else {
            continue;
        };
        out.push(json!({ "origin": origin, "permission": perm, "setting": setting }));
    }
    (!out.is_empty()).then_some(Value::Array(out))
}

fn is_valid_perm_origin(origin: &str) -> bool {
    if origin.is_empty() || origin.len() > 512 || origin.contains('@') || origin.chars().any(char::is_whitespace) {
        return false;
    }
    let Some((scheme, rest)) = origin.split_once("://") else { return false };
    !rest.is_empty() && matches!(scheme.to_ascii_lowercase().as_str(), "https" | "http" | "oc-preview")
}