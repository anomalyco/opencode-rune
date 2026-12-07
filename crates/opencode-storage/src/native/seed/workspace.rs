//! Exact Official Desktop workspace namespace resolution (`workspaceStorage` + aliases) and
//! bounded migration of open-session workspace rows (`comments`, `model-selection`,
//! `plugin.review.session`) plus safe built-in global plugin preferences.
//!
//! Official reference: `packages/app/src/runtime/persistence/storage.ts:352-397`,
//! `packages/util/src/path.ts:48-57`, `packages/util/src/encode.ts:1-20`.
//!
//! **Caller encoding split in Official Desktop (never mix them!):**
//! - Base64url-encoded `dir`: `prompt` (`composer/persistence.tsx:90`), `comments`
//!   (`composer/comments.tsx:258`), plugin session stores (`runtime/plugin/host-apis.tsx:218`).
//! - Raw `dir`: `model-selection` (`providers/models/selection.tsx:348,352`).

use std::collections::{HashMap, HashSet};

use base64::Engine as _;
use opencode_kit::servers::ServerKey;
use serde_json::{Map, Value, json};

use super::drafts::official_checksum;
use super::legacy::OfficialState;

/// Cap matching `apps/desktop/src/session/composer/pickers/saved.rs::LIMIT`.
const MAX_MODEL_SELECTIONS: usize = 64;
const MAX_COMMENTS_VALUE_BYTES: usize = 256 * 1024;
const MAX_MODEL_SEL_VALUE_BYTES: usize = 256 * 1024;
const MAX_PLUGIN_VALUE_BYTES: usize = 64 * 1024;
const MAX_COMMENTS_FILES_PER_SESSION: usize = 128;
const MAX_COMMENTS_PER_FILE: usize = 128;

/// Allow-listed "Open in" app IDs (`features/open-in/src/lib.rs:45-80`,
/// `packages/gui-plugins/src/file/apps.ts:3-25`). Never treats an arbitrary string as a command.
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

/// An open session tab whose exact `(server, directory, session_id)` identity is known.
#[derive(Clone, Debug)]
pub(super) struct OpenSessionRef {
    pub(super) server: ServerKey,
    pub(super) session_id: String,
    pub(super) directory: Option<String>,
}

/// Official `base64Encode` (`packages/util/src/encode.ts:1-5`): UTF-8 URL-safe base64, unpadded.
pub(super) fn base64url_encode(input: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(input.as_bytes())
}

/// Official `comparablePath` (`packages/util/src/path.ts:48-57`):
/// For Windows drive (`X:`) or UNC (`\\`) paths, converts `\` -> `/`; trims trailing `/` except
/// root `/` or drive root `C:/`. Preserves case.
pub(super) fn comparable_path(dir: &str) -> String {
    let bytes = dir.as_bytes();
    let is_win_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    let is_unc = dir.starts_with("\\\\") || dir.starts_with("//");
    let mut s = if is_win_drive || is_unc { dir.replace('\\', "/") } else { dir.to_owned() };
    while s.ends_with('/') && s.len() > 1 {
        if is_win_drive && s.len() == 3 && s.as_bytes()[1] == b':' {
            break;
        }
        s.pop();
    }
    s
}

/// Formats `opencode.workspace.<head>.<fnv1a_b36>.dat` (`storage.ts:352-357`).
/// Uses 12 **UTF-16 code units** matching JS `input.slice(0, 12)`.
pub(super) fn workspace_storage_name(input: &str) -> String {
    let mut u16_count = 0usize;
    let mut head = String::new();
    for ch in input.chars() {
        let len = ch.len_utf16();
        if u16_count + len > 12 {
            // JS `slice(0, 12)` splits a surrogate pair; the unpaired high surrogate becomes `-`.
            if u16_count < 12 {
                head.push('-');
            }
            break;
        }
        u16_count += len;
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            head.push(ch);
        } else {
            // Non-Unicode JS regex replaces each UTF-16 code unit (2 for non-BMP surrogate pairs).
            for _ in 0..len {
                head.push('-');
            }
        }
    }
    if head.is_empty() {
        head.push_str("workspace");
    }
    let sum = official_checksum(input);
    format!("opencode.workspace.{head}.{sum}.dat")
}

/// Returns the ordered deduplicated candidate `opencode.workspace.<head>.<sum>.dat` namespace
/// names for `(scope, raw_dir)`, mirroring `Persist.serverWorkspace` + `workspaceStorageAliases`
/// (`packages/app/src/runtime/persistence/storage.ts:372-397`).
/// - When `b64_dir == true`, encodes the directory via URL-safe unpadded base64 (used by
///   `prompt`, `comments`, and plugin session stores).
/// - When `b64_dir == false`, hashes the directory string directly (used by `model-selection`).
pub(super) fn workspace_namespace_candidates(scope: &str, raw_dir: &str, b64_dir: bool) -> Vec<String> {
    if raw_dir.is_empty() {
        return Vec::new();
    }
    let mut inputs = Vec::<String>::with_capacity(4);
    let mut push_dir = |d: String| {
        let key_part = if b64_dir { base64url_encode(&d) } else { d };
        let full = if scope == "local" { key_part } else { format!("{scope}\0{key_part}") };
        if !inputs.contains(&full) {
            inputs.push(full);
        }
    };

    let norm = comparable_path(raw_dir);
    if b64_dir {
        // Electron base64url-encodes raw `dir` BEFORE passing to `Persist.serverWorkspace`
        // (`composer/persistence.tsx:90`, `comments.tsx:258`), so check raw first on BOTH local
        // and remote servers, plus normalized and Windows backslash aliases.
        push_dir(raw_dir.to_owned());
        if norm != raw_dir {
            push_dir(norm.clone());
        }
    } else {
        push_dir(norm.clone());
        if scope == "local" && raw_dir != norm {
            push_dir(raw_dir.to_owned());
        }
    }
    let nb = norm.as_bytes();
    if (scope == "local" || b64_dir) && nb.len() >= 2 && nb[0].is_ascii_alphabetic() && nb[1] == b':' {
        let back = norm.replace('/', "\\");
        if back != norm && back != raw_dir {
            push_dir(back);
        }
    }
    inputs.into_iter().map(|i| workspace_storage_name(&i)).collect()
}

/// Counts how many distinct servers own each `session_id` among open tabs, so bare-`session_id`
/// destinations in Rune (`opencode.comments`, `rune.model-selection`) skip ambiguous IDs.
fn ambiguous_session_ids(open: &[OpenSessionRef]) -> HashSet<String> {
    let mut by_id: HashMap<&str, &str> = HashMap::new();
    let mut dup = HashSet::new();
    for s in open {
        match by_id.get(s.session_id.as_str()) {
            None => {
                by_id.insert(s.session_id.as_str(), s.server.as_str());
            }
            Some(&prev) if prev != s.server.as_str() => {
                dup.insert(s.session_id.clone());
            }
            Some(_) => {}
        }
    }
    dup
}

/// Official `SessionStateKey`: `<scope>\0<base64url(directory)>/<session_id>`.
pub(super) fn session_state_key(server: &ServerKey, dir: &str, session_id: &str) -> String {
    format!("{}\0{}/{session_id}", server.scope(), base64url_encode(dir))
}

/// Validates and collects open-session inline code/diff line comments into Rune's lazy
/// `opencode.comments` namespace (`comments:<session_id>`, `features/annotations/src/line_comments/saved.rs`).
pub(super) fn collect_open_comments(
    state: &OfficialState<'_>,
    open: &[OpenSessionRef],
    budget: &mut usize,
    notes: &mut Vec<String>,
) -> Result<Vec<(String, String, String)>, String> {
    let ambiguous = ambiguous_session_ids(open);
    let mut seen_sid = HashSet::new();
    let mut rows = Vec::new();
    for s in open {
        if ambiguous.contains(&s.session_id) || !seen_sid.insert(s.session_id.clone()) {
            continue;
        }
        let Some(dir) = s.directory.as_deref().filter(|d| !d.is_empty()) else { continue };
        let scope = s.server.scope().to_string();
        let key = format!("session:{}:comments", s.session_id);
        let mut hits = Vec::new();
        for ns in workspace_namespace_candidates(&scope, dir, true) {
            if let Some(raw) = state.get(&ns, &key, MAX_COMMENTS_VALUE_BYTES)?
                && let Some(clean) = sanitize_comments(&raw)
                && !hits.contains(&clean)
            {
                hits.push(clean);
            }
        }
        if hits.len() > 1 {
            notes.push(format!("skipped ambiguous comments for session {}", s.session_id));
            continue;
        }
        if let Some(clean) = hits.pop() {
            if clean.len() <= *budget {
                *budget -= clean.len();
                rows.push(("opencode.comments".to_owned(), format!("comments:{}", s.session_id), clean));
            } else {
                notes.push("omitted remaining comments (comments byte budget reached)".into());
                break;
            }
        }
    }
    Ok(rows)
}

fn sanitize_comments(raw: &str) -> Option<String> {
    let root = serde_json::from_str::<Value>(raw).ok()?;
    let files = root.get("comments")?.as_object()?;
    let mut out_files = Map::new();
    for (file_path, list_val) in files.iter().take(MAX_COMMENTS_FILES_PER_SESSION) {
        let Some(arr) = list_val.as_array() else { continue };
        let mut clean_items = Vec::new();
        for item in arr.iter().take(MAX_COMMENTS_PER_FILE) {
            let Some(obj) = item.as_object() else { continue };
            let (Some(id), Some(file), Some(comment), Some(time), Some(sel)) = (
                obj.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()),
                obj.get("file").and_then(Value::as_str).filter(|s| !s.is_empty()),
                obj.get("comment").and_then(Value::as_str),
                obj.get("time").and_then(Value::as_i64),
                obj.get("selection").and_then(Value::as_object),
            ) else {
                continue;
            };
            let (Some(start), Some(end)) = (
                sel.get("start").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()),
                sel.get("end").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()),
            ) else {
                continue;
            };
            let mut clean_sel = Map::new();
            clean_sel.insert("start".into(), json!(start));
            clean_sel.insert("end".into(), json!(end));
            for side_key in ["side", "endSide"] {
                if let Some(side) = sel.get(side_key).and_then(Value::as_str)
                    && matches!(side, "additions" | "deletions")
                {
                    clean_sel.insert(side_key.into(), json!(side));
                }
            }
            clean_items.push(json!({
                "id": id,
                "file": file,
                "selection": Value::Object(clean_sel),
                "comment": comment,
                "time": time,
            }));
        }
        if !clean_items.is_empty() {
            out_files.insert(file_path.clone(), Value::Array(clean_items));
        }
    }
    if out_files.is_empty() {
        return None;
    }
    Some(json!({ "comments": out_files }).to_string())
}

/// Converts Official `workspace:model-selection` (raw `dir` hash!) for open sessions into
/// Rune's `opencode.global.dat / rune.model-selection` (capped at 64 entries and byte budget).
/// Mirrors legacy `pick` / `model` / `variant` conversion from `providers/models/selection.tsx:87-151`.
pub(super) fn collect_open_model_selection(
    state: &OfficialState<'_>,
    open: &[OpenSessionRef],
    now_ms: i64,
    max_bytes: usize,
) -> Result<Option<String>, String> {
    let ambiguous = ambiguous_session_ids(open);
    let mut cache: HashMap<String, Option<Value>> = HashMap::new();
    let mut out = Map::new();
    let mut approx_bytes = 2usize;

    for (idx, s) in open.iter().enumerate() {
        if out.len() >= MAX_MODEL_SELECTIONS {
            break;
        }
        if ambiguous.contains(&s.session_id) || out.contains_key(&s.session_id) {
            continue;
        }
        let Some(dir) = s.directory.as_deref().filter(|d| !d.is_empty()) else { continue };
        let scope = s.server.scope().to_string();
        for ns in workspace_namespace_candidates(&scope, dir, false) {
            if !cache.contains_key(&ns) {
                let parsed = state
                    .get(&ns, "workspace:model-selection", MAX_MODEL_SEL_VALUE_BYTES)?
                    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
                cache.insert(ns.clone(), parsed);
            }
            let Some(Some(doc)) = cache.get(&ns) else { continue };
            let sessions_map = doc.get("session").and_then(Value::as_object).or_else(|| doc.get("pick").and_then(Value::as_object));
            let Some(entry) = sessions_map.and_then(|m| m.get(&s.session_id)) else { continue };
            // Deterministic descending `at` preserves open-tab order without inventing fake timestamps.
            let stamp = now_ms.saturating_sub(idx as i64);
            let Some(converted) = convert_model_selection_entry(entry, stamp) else { continue };
            let entry_len = s.session_id.len() + converted.to_string().len() + 6;
            if approx_bytes.saturating_add(entry_len) > max_bytes {
                break;
            }
            approx_bytes += entry_len;
            out.insert(s.session_id.clone(), converted);
            break;
        }
    }
    if out.is_empty() {
        return Ok(None);
    }
    let encoded = Value::Object(out).to_string();
    Ok((encoded.len() <= max_bytes).then_some(encoded))
}

fn convert_model_choice(v: &Value) -> Option<Value> {
    let obj = v.as_object()?;
    let (provider_id, model_id, raw_variant) = if let Some(m) = obj.get("model").and_then(Value::as_object) {
        (
            m.get("providerID").and_then(Value::as_str)?,
            m.get("modelID").and_then(Value::as_str)?,
            obj.get("variant").or_else(|| m.get("variant")),
        )
    } else {
        (
            obj.get("providerID").and_then(Value::as_str)?,
            obj.get("modelID").and_then(Value::as_str)?,
            obj.get("variant"),
        )
    };
    if provider_id.is_empty() || model_id.is_empty() {
        return None;
    }
    let variant = match raw_variant {
        None => json!({ "type": "inherit" }),
        Some(Value::Null) => json!({ "type": "default" }),
        Some(Value::String(s)) if !s.is_empty() => json!({ "type": "named", "value": s }),
        Some(Value::Object(vo)) => match vo.get("type").and_then(Value::as_str) {
            Some("inherit") => json!({ "type": "inherit" }),
            Some("default") => json!({ "type": "default" }),
            Some("named") => {
                let name = vo.get("value").and_then(Value::as_str).filter(|s| !s.is_empty())?;
                json!({ "type": "named", "value": name })
            }
            _ => json!({ "type": "inherit" }),
        },
        _ => json!({ "type": "inherit" }),
    };
    Some(json!({ "providerID": provider_id, "modelID": model_id, "variant": variant }))
}

fn convert_model_selection_entry(entry: &Value, stamp: i64) -> Option<Value> {
    let obj = entry.as_object()?;
    let agent = obj.get("agent").and_then(Value::as_str).filter(|s| !s.is_empty());
    let choice = obj
        .get("choice")
        .and_then(convert_model_choice)
        .or_else(|| if obj.contains_key("model") { convert_model_choice(entry) } else { None });
    let mut choices = Map::new();
    if let Some(cm) = obj.get("choices").and_then(Value::as_object) {
        for (k, cv) in cm.iter().take(16) {
            if !k.is_empty()
                && let Some(c) = convert_model_choice(cv)
            {
                choices.insert(k.clone(), c);
            }
        }
    }
    if agent.is_none() && choice.is_none() && choices.is_empty() {
        return None;
    }
    let mut out = Map::new();
    if let Some(a) = agent {
        out.insert("agent".into(), json!(a));
    }
    if let Some(c) = choice {
        out.insert("choice".into(), c);
    }
    out.insert("choices".into(), Value::Object(choices));
    out.insert("at".into(), json!(stamp));
    Some(Value::Object(out))
}

/// Reads per-session `plugin.review.session` (fallback `extension.review.session`, then legacy
/// `layout.sessionView[k].{reviewMode,reviewFile}`) for open sessions into Rune's
/// `state("plugin.review", "session@<SessionStateKey>")` + LRU `rune.recent:session`.
pub(super) fn collect_open_review_sessions(
    state: &OfficialState<'_>,
    open: &[OpenSessionRef],
    raw_layout: Option<&Value>,
    budget: &mut usize,
) -> Result<Vec<(String, String, String)>, String> {
    let mut rows = Vec::new();
    let mut recent = Vec::new();
    let mut seen = HashSet::new();
    let view_map = raw_layout.and_then(|l| l.get("sessionView")).and_then(Value::as_object);

    for s in open {
        let Some(dir) = s.directory.as_deref().filter(|d| !d.is_empty()) else { continue };
        let sk = session_state_key(&s.server, dir, &s.session_id);
        if !seen.insert(sk.clone()) {
            continue;
        }
        let scope = s.server.scope().to_string();
        let mut parsed: Option<Value> = None;
        for plugin_prefix in ["plugin.review.session", "extension.review.session"] {
            let key = format!("session:{}:{plugin_prefix}", s.session_id);
            for ns in workspace_namespace_candidates(&scope, dir, true) {
                if let Some(raw) = state.get(&ns, &key, MAX_PLUGIN_VALUE_BYTES)?
                    && let Ok(v) = serde_json::from_str::<Value>(&raw)
                    && v.is_object()
                {
                    parsed = Some(v);
                    break;
                }
            }
            if parsed.is_some() {
                break;
            }
        }
        let (mode, file) = if let Some(v) = parsed {
            (
                v.get("mode").and_then(Value::as_str).map(str::to_owned),
                v.get("file").and_then(Value::as_str).filter(|f| !f.is_empty()).map(str::to_owned),
            )
        } else if let Some(sv) = view_map.and_then(|m| m.get(&sk)) {
            (
                sv.get("reviewMode").and_then(Value::as_str).map(str::to_owned),
                sv.get("reviewFile").and_then(Value::as_str).filter(|f| !f.is_empty()).map(str::to_owned),
            )
        } else {
            (None, None)
        };
        let mut out = Map::new();
        if let Some(m) = mode.filter(|m| matches!(m.as_str(), "git" | "branch" | "turn")) {
            out.insert("mode".into(), json!(m));
        }
        if let Some(f) = file.filter(|f| f.len() <= 2048) {
            out.insert("file".into(), json!(f));
        }
        if out.is_empty() {
            continue;
        }
        let encoded = Value::Object(out).to_string();
        if encoded.len() > *budget || recent.len() >= 50 {
            break;
        }
        *budget -= encoded.len();
        rows.push(("plugin.review".to_owned(), format!("session@{sk}"), encoded));
        recent.push(sk);
    }
    if !recent.is_empty() {
        let encoded = json!(recent).to_string();
        if encoded.len() <= *budget {
            *budget -= encoded.len();
            rows.push(("plugin.review".to_owned(), "rune.recent:session".to_owned(), encoded));
        }
    }
    Ok(rows)
}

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

/// Collects strictly allow-listed, side-effect-free built-in plugin preferences.
///
/// Deliberately EXCLUDES (security boundary, PR #599):
/// - `plugin.ssh/servers` and `plugin.wsl/servers` (auto-start external connections on launch)
/// - `plugin.pairing/*` (OS wake-lock + pairing destination)
/// - `plugin.browser/site-permissions` (camera/mic/location/notification grants)
/// - `plugin.browser/remote-sign-ins` (shares live browser cookies with remote servers)
/// - `plugin.browser/welcomed` (suppresses sign-in import hint even though cookies did not migrate)
/// - `plugin.browser/history` and `plugin.browser/tabs` (incompatible URI schemes / `tab_<UUID>` IDs)
/// - `plugin.updater/ready` and `plugin.updater/seen` (staged Electron build / Electron release notes)
/// - `plugin` table (third-party enablement & trust do not cross between Electron and Psychoscript)
pub(super) fn collect_safe_plugin_prefs(
    state: &OfficialState<'_>,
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

    // 1. `plugin.file.app` (`{ app }`, fallback `open.app`) -> `plugin.file / openInApp` (JSON string)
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

    // 2. `plugin.review.diff` (fallback `layout.review.diffStyle`) -> `plugin.review / diff`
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

    // 3. `plugin.review.panel` (fallback `review-panel-v2.expandMode`) -> `plugin.review / panel`
    let expand_mode = read_renderer_plugin(state, "review", "panel")?
        .and_then(|v| v.get("expandMode").and_then(Value::as_str).map(str::to_owned))
        .or_else(|| raw_review_panel.and_then(|r| r.get("expandMode")).and_then(Value::as_str).map(str::to_owned));
    if let Some(em) = expand_mode.filter(|s| matches!(s.as_str(), "expand" | "collapse")) {
        push("plugin.review", "panel", json!({ "expandMode": em }));
    }

    // 4. `plugin.updater`: releaseNotes, autoCheck, installOnQuit (never `ready` or `seen`)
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

    // 5. `plugin.browser.preferences`: ONLY non-authority UI booleans (`links`, `agentPages`, `advanced`)
    if let Some(bp) = read_renderer_plugin(state, "browser", "preferences")?
        && let Some(obj) = bp.as_object()
    {
        let mut clean = Map::new();
        for k in ["links", "agentPages", "advanced"] {
            if let Some(b) = obj.get(k).and_then(Value::as_bool) {
                clean.insert(k.into(), json!(b));
            }
        }
        if !clean.is_empty() {
            push("plugin.browser", "preferences", Value::Object(clean));
        }
    }

    Ok(rows)
}

fn parse_bool_or_enabled(v: Value) -> Option<bool> {
    v.as_bool().or_else(|| v.get("enabled").and_then(Value::as_bool))
}