//! The host's own MCP tools for agents, which need no plugin: the ⌥⇧⌘K knobs (`knobs_list`,
//! `knobs_set`, `knobs_reset`) and Settings (`settings_get`, `settings_set`). The client MCP
//! lists them beside the plugins' own tools, and [`call`] answers them before a plugin's, so
//! they work in a window whose plugins never started.

use opencode_kit::client_mcp::{McpCall, McpResult, McpTool};
use rune::Tx;
use serde_json::{Map, Value, json};

use crate::App;
use crate::knobs::agent::{self, Change};
use crate::settings::{Settings, stored};

/// The host's MCP tools, listed with the plugins' own (`tools.rune.*` in Code Mode).
pub fn tools() -> Vec<McpTool> {
    vec![
        McpTool::new(
            "knobs_list",
            "List OpenCode (Rune)'s live ⌥⇧⌘K knobs: every panel group with each knob's kind, current value, default, range or choices, and whether it is modified. Reads the running window, so it is what the person sees.",
            json!({
                "type": "object",
                "properties": {
                    "group": { "type": "string", "description": "Only this panel group (case-insensitive), e.g. \"Global\", \"Experimental\", \"Timeline\"." },
                    "query": { "type": "string", "description": "Only knobs whose group, name, label or description contains this text (case-insensitive)." },
                    "modifiedOnly": { "type": "boolean", "description": "Only knobs moved off their default (default false)." }
                },
                "additionalProperties": false
            }),
        ),
        McpTool::new(
            "knobs_set",
            "Set OpenCode (Rune)'s live ⌥⇧⌘K knobs by name, the same ones the panel edits: numbers are clamped to their range, switches take true/false, and choices take a label or a 0-based index. Each change persists, syncs Settings-mirrored experiments and readable tables, and repaints exactly as a click in the panel does.",
            json!({
                "type": "object",
                "properties": {
                    "changes": {
                        "type": "array",
                        "minItems": 1,
                        "description": "One entry per knob to move.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "group": { "type": "string", "description": "The knob's panel group, when its name appears in more than one." },
                                "name": { "type": "string", "description": "The knob's name as knobs_list reports it, or its panel label." },
                                "value": {
                                    "type": ["number", "boolean", "string"],
                                    "description": "A number within the knob's range, true/false for a switch, or a choice's label or 0-based index."
                                }
                            },
                            "required": ["name", "value"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["changes"],
                "additionalProperties": false
            }),
        ),
        McpTool::new(
            "knobs_reset",
            "Reset one OpenCode (Rune) live knob, every knob in a group, or all knobs to their defaults, saving and repainting as the panel's Reset does.",
            json!({
                "type": "object",
                "properties": {
                    "group": { "type": "string", "description": "The group to reset, or the group name is in." },
                    "name": { "type": "string", "description": "One knob's name or panel label." },
                    "all": { "type": "boolean", "description": "Reset every knob in every group (default false)." }
                },
                "additionalProperties": false
            }),
        ),
        McpTool::new(
            "settings_get",
            "Read OpenCode (Rune)'s live settings as structured JSON: every key the app holds, both the \"rune.settings\" and \"settings.v3\" fields, beside the copies stored on disk, so an agent never has to open the app's store. Pass section to get one key path alone.",
            json!({
                "type": "object",
                "properties": {
                    "section": { "type": "string", "description": "Return just this dot-separated key path of the live settings, e.g. \"permissions\" or \"workspaces.lastUsed\"." }
                },
                "additionalProperties": false
            }),
        ),
        McpTool::new(
            "settings_set",
            "Change OpenCode (Rune)'s settings with a JSON merge patch of settings_get's keys, through the same path Settings' pages use, so saving, the live window and readability sync all follow. Unknown keys and values the app would not keep are rejected with what is valid; credentials and server addresses are not settings keys and can never be written.",
            json!({
                "type": "object",
                "properties": {
                    "patch": {
                        "type": "object",
                        "minProperties": 1,
                        "description": "Settings keys from settings_get and their new values; a nested object merges into the live value."
                    }
                },
                "required": ["patch"],
                "additionalProperties": false
            }),
        ),
    ]
}

/// Answers `call` when it names one of the host's tools, leaving the call for the plugins otherwise.
pub fn call(app: &mut App, call: McpCall, tx: &mut Tx) -> Option<McpCall> {
    let result = match call.name.as_str() {
        "knobs_list" => knobs_list(app, &call.arguments),
        "knobs_set" => knobs_set(app, &call.arguments, tx),
        "knobs_reset" => knobs_reset(app, &call.arguments, tx),
        "settings_get" => settings_get(app, &call.arguments),
        "settings_set" => settings_set(app, &call.arguments, tx),
        _ => return Some(call),
    };
    call.respond(result);
    None
}

/// A non-empty string argument.
fn text(arguments: &Value, key: &str) -> Option<String> {
    arguments.get(key).and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty()).map(str::to_owned)
}

fn bool_arg(arguments: &Value, key: &str) -> bool {
    arguments.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn knobs_list(app: &App, arguments: &Value) -> McpResult {
    let group = text(arguments, "group");
    let query = text(arguments, "query");
    match agent::list(app, group.as_deref(), query.as_deref(), bool_arg(arguments, "modifiedOnly")) {
        Ok(list) => McpResult::json(list),
        Err(error) => McpResult::error(error),
    }
}

fn knobs_set(app: &mut App, arguments: &Value, tx: &mut Tx) -> McpResult {
    let Some(changes) = arguments.get("changes").and_then(Value::as_array) else {
        return McpResult::error("Pass changes: an array of { name, value } objects (add group when the name isn't unique).");
    };
    let mut parsed = Vec::new();
    let mut errors = Vec::new();
    for change in changes {
        let name = change.get("name").and_then(Value::as_str).map(str::trim).unwrap_or_default();
        let group = change.get("group").and_then(Value::as_str).map(str::trim).filter(|group| !group.is_empty());
        match change.get("value") {
            Some(value) if !name.is_empty() => parsed.push(Change { group, name, value }),
            _ => errors.push(json!({ "group": group, "name": name, "error": "Each change needs a name and a value." })),
        }
    }
    let mut result = if parsed.is_empty() {
        json!({ "applied": [], "errors": [] })
    } else {
        agent::set(app, &parsed, tx)
    };
    if !errors.is_empty()
        && let Some(slot) = result.get_mut("errors").and_then(Value::as_array_mut)
    {
        slot.extend(errors);
    }
    McpResult::json(result)
}

fn knobs_reset(app: &mut App, arguments: &Value, tx: &mut Tx) -> McpResult {
    let group = text(arguments, "group");
    let name = text(arguments, "name");
    match agent::reset(app, group.as_deref(), name.as_deref(), bool_arg(arguments, "all"), tx) {
        Ok(result) => McpResult::json(result),
        Err(error) => McpResult::error(error),
    }
}

fn settings_get(app: &App, arguments: &Value) -> McpResult {
    let settings = app.settings.to_json();
    let Some(section) = text(arguments, "section") else {
        return McpResult::json(json!({ "settings": settings, "stored": stored::halves() }));
    };
    match settings.pointer(&pointer(&section)) {
        Some(value) => McpResult::json(json!({ "section": section, "settings": value })),
        None => {
            let known: Vec<&str> = settings.as_object().map(|live| live.keys().map(String::as_str).collect()).unwrap_or_default();
            McpResult::error(format!("No settings key {section:?}. Keys: {}.", known.join(", ")))
        }
    }
}

fn settings_set(app: &mut App, arguments: &Value, tx: &mut Tx) -> McpResult {
    let Some(patch) = arguments.get("patch").and_then(Value::as_object) else {
        return McpResult::error("Pass patch: an object of settings keys and their new values (settings_get lists every key).");
    };
    match patch_settings(app, patch, tx) {
        Ok(result) => McpResult::json(result),
        Err(error) => McpResult::error(error),
    }
}

fn patch_settings(app: &mut App, patch: &Map<String, Value>, tx: &mut Tx) -> Result<Value, String> {
    if patch.is_empty() {
        return Err("patch is empty: name at least one settings key.".to_owned());
    }
    let before = app.settings.to_json();
    let live = before.as_object().ok_or("The live settings aren't an object.")?;
    let unknown: Vec<&str> = patch.keys().filter(|key| !live.contains_key(*key)).map(String::as_str).collect();
    if !unknown.is_empty() {
        let mut valid: Vec<&str> = live.keys().map(String::as_str).collect();
        valid.sort_unstable();
        return Err(format!("Unknown settings key(s): {}. Valid keys: {}.", unknown.join(", "), valid.join(", ")));
    }
    let mut merged = before.clone();
    let mut leaves = Vec::new();
    merge(merged.as_object_mut().ok_or("The live settings aren't an object.")?, patch, "", &mut leaves)?;
    // The app reads the patch back the way Settings' own pages do; a value it would silently
    // replace (an unknown theme id, a font index past the end) is refused with what it keeps.
    let settings = Settings::from_json(&merged);
    let after = settings.to_json();
    for (path, want) in &leaves {
        if after.pointer(path) != Some(want) {
            let kept = after.pointer(path).map_or_else(|| "nothing".to_owned(), |kept| kept.to_string());
            return Err(format!("{}: {} isn't a value the app keeps (it keeps {}).", label(path), want, kept));
        }
    }
    let updated: Vec<String> = leaves.iter().map(|(path, _)| label(path)).collect();
    app.change_settings(|live| *live = settings);
    tx.instant();
    Ok(json!({ "updated": updated, "settings": after }))
}

/// Merges `patch` into `live` as JSON merge patch does, recording every leaf it set as a
/// `(pointer, value)` pair so the read-back can be checked against exactly what was asked.
fn merge(target: &mut Map<String, Value>, patch: &Map<String, Value>, pointer: &str, leaves: &mut Vec<(String, Value)>) -> Result<(), String> {
    for (key, value) in patch {
        let path = format!("{pointer}/{}", escape(key));
        match value {
            Value::Null => {
                return Err(format!("{}: null isn't a settings value; set the default instead.", label(&path)));
            }
            Value::Object(nested) if !nested.is_empty() => {
                let slot = target.entry(key.clone()).or_insert_with(|| Value::Object(Map::new()));
                if !slot.is_object() {
                    *slot = Value::Object(Map::new());
                }
                if let Some(slot) = slot.as_object_mut() {
                    merge(slot, nested, &path, leaves)?;
                }
            }
            _ => {
                target.insert(key.clone(), value.clone());
                leaves.push((path, value.clone()));
            }
        }
    }
    Ok(())
}

/// One key of a JSON pointer, escaped as RFC 6901 asks.
fn escape(key: &str) -> String {
    key.replace('~', "~0").replace('/', "~1")
}

/// A dotted settings path as the JSON pointer `Value::pointer` takes.
fn pointer(path: &str) -> String {
    path.split('.').filter(|part| !part.is_empty()).map(|part| format!("/{}", escape(part))).collect()
}

/// A JSON pointer as a settings path, for messages and results.
fn label(pointer: &str) -> String {
    pointer.trim_start_matches('/').replace('/', ".")
}
