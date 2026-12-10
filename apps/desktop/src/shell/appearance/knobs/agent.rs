//! The ⌥⇧⌘K knobs for agents: `knobs_list`, `knobs_set` and `knobs_reset` read and move the
//! same `s.diag.knobs` the panel edits. An Experimental knob is a mirror of `Settings`, so a
//! change writes through its Settings row and reads the value back exactly as the panel's `sync`
//! does after a click, then overrides are saved and the window repaints the way a drag leaves it.

use rune::Tx;
use rune_knobs::{Group, Knob, Knobs};
use serde_json::{Map, Value, json};

use super::{find_mirror, mirror_set, persist, visible_groups};
use crate::App;

/// What a knob takes, from its labels and range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Number,
    Bool,
    Choice,
}

fn kind(knob: &Knob) -> Kind {
    if knob.labels.len() == 2 && knob.labels[0] == "Off" && knob.labels[1] == "On" {
        Kind::Bool
    } else if knob.labels.is_empty() {
        Kind::Number
    } else {
        Kind::Choice
    }
}

fn kind_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Number => "number",
        Kind::Bool => "bool",
        Kind::Choice => "choice",
    }
}

/// A number as JSON, without the float noise a slider's f32 carries.
fn number(value: f32) -> Value {
    let rounded = (f64::from(value) * 10_000.0).round() / 10_000.0;
    serde_json::Number::from_f64(rounded).map_or(Value::Null, Value::Number)
}

fn choice_index(knob: &Knob, value: f32) -> usize {
    (value.round().max(0.0) as usize).min(knob.labels.len().saturating_sub(1))
}

fn choice_labels(knob: &Knob) -> String {
    knob.labels.iter().map(|label| format!("\"{label}\"")).collect::<Vec<_>>().join(", ")
}

/// A knob's value in its own kind: a switch is a bool and a choice its label.
fn value_json(knob: &Knob, value: f32) -> Value {
    match kind(knob) {
        Kind::Bool => json!(value > 0.5),
        Kind::Choice => json!(knob.labels.get(choice_index(knob, value)).copied().unwrap_or_default()),
        Kind::Number => number(value),
    }
}

/// One knob as `knobs_list` reports it.
fn row(group: &Group, knob: &Knob, knobs: &Knobs) -> Value {
    let value = knobs.get(knob);
    let kind = kind(knob);
    let mut out = Map::new();
    out.insert("group".to_owned(), json!(group.name));
    out.insert("name".to_owned(), json!(knob.name));
    out.insert("label".to_owned(), json!(knob.title()));
    out.insert("kind".to_owned(), json!(kind_name(kind)));
    out.insert("value".to_owned(), value_json(knob, value));
    out.insert("default".to_owned(), value_json(knob, knob.default));
    out.insert("modified".to_owned(), json!((value - knob.default).abs() > 1e-4));
    match kind {
        Kind::Number => {
            out.insert("min".to_owned(), number(knob.min));
            out.insert("max".to_owned(), number(knob.max));
            if knob.step > 0.0 {
                out.insert("step".to_owned(), number(knob.step));
            }
        }
        Kind::Choice => {
            out.insert("choices".to_owned(), json!(knob.labels));
        }
        Kind::Bool => {}
    }
    if !knob.describe().is_empty() {
        out.insert("description".to_owned(), json!(knob.describe()));
    }
    Value::Object(out)
}

fn listed(groups: &[&Group]) -> String {
    groups.iter().map(|group| group.name).collect::<Vec<_>>().join(", ")
}

/// The panel's groups, or the one named by `group` (case-insensitive).
fn selected(app: &App, group: Option<&str>) -> Result<Vec<&'static Group>, String> {
    let all = visible_groups(app);
    let Some(want) = group else { return Ok(all.iter().collect()) };
    let found: Vec<&'static Group> = all.iter().filter(|group| group.name.eq_ignore_ascii_case(want)).collect();
    if found.is_empty() {
        return Err(format!("No knob group {want:?}. Groups: {}.", listed(&all.iter().collect::<Vec<_>>())));
    }
    Ok(found)
}

fn matches(query: &str, group: &Group, knob: &Knob) -> bool {
    let query = query.to_lowercase();
    [group.name, knob.name, knob.title(), knob.describe()].iter().any(|text| text.to_lowercase().contains(&query))
}

/// The live panel's groups and knobs, with each knob's kind, value and range.
pub(crate) fn list(app: &App, group: Option<&str>, query: Option<&str>, modified_only: bool) -> Result<Value, String> {
    let groups = selected(app, group)?;
    let knobs: &Knobs = &app.diag.knobs;
    let mut out = Vec::new();
    let (mut total, mut modified) = (0usize, 0usize);
    for group in groups {
        let mut rows = Vec::new();
        for knob in group.knobs {
            if query.is_some_and(|query| !matches(query, group, knob)) {
                continue;
            }
            let row = row(group, knob, knobs);
            total += 1;
            let moved = row.get("modified").and_then(Value::as_bool).unwrap_or(false);
            if moved {
                modified += 1;
            }
            if !modified_only || moved {
                rows.push(row);
            }
        }
        if rows.is_empty() {
            continue;
        }
        let mut entry = Map::new();
        entry.insert("name".to_owned(), json!(group.name));
        if !group.under.is_empty() {
            entry.insert("parent".to_owned(), json!(group.under));
        }
        entry.insert("knobs".to_owned(), Value::Array(rows));
        out.push(Value::Object(entry));
    }
    Ok(json!({ "groups": out, "totalCount": total, "modifiedCount": modified }))
}

/// One change to apply: its group when the knob's name isn't unique, its name, and the value asked.
pub(crate) struct Change<'a> {
    pub group: Option<&'a str>,
    pub name: &'a str,
    pub value: &'a Value,
}

/// Knob names or panel labels that name `name` among `groups`; exact names win over labels and
/// case-insensitive matches so `Sources` never picks a knob merely labelled that.
fn candidates(groups: &[&'static Group], name: &str, exact: bool) -> Vec<(&'static Group, &'static Knob)> {
    groups
        .iter()
        .flat_map(|group| group.knobs.iter().map(move |knob| (*group, knob)))
        .filter(|(_, knob)| {
            if exact {
                knob.name == name
            } else {
                knob.name.eq_ignore_ascii_case(name) || knob.title().eq_ignore_ascii_case(name)
            }
        })
        .collect()
}

/// Knobs whose names nearly match, for a not-found error an agent can act on.
fn near(groups: &[&'static Group], name: &str) -> Vec<String> {
    let needle = name.to_lowercase();
    let mut found = Vec::new();
    for group in groups {
        for knob in group.knobs {
            let key = knob.name.to_lowercase();
            if key.contains(&needle) || needle.contains(&key) {
                found.push(format!("{}/{}", group.name, knob.name));
                if found.len() == 5 {
                    return found;
                }
            }
        }
    }
    found
}

/// The one knob `name` names, in `group` when given; an error lists the groups when it can't
/// say which.
fn resolve(app: &App, group: Option<&str>, name: &str) -> Result<(&'static Group, &'static Knob), String> {
    let groups = selected(app, group)?;
    let found = {
        let exact = candidates(&groups, name, true);
        if exact.is_empty() { candidates(&groups, name, false) } else { exact }
    };
    match found.as_slice() {
        [pair] => Ok(*pair),
        [] => {
            let scope = group.map_or_else(|| "any group".to_owned(), |group| format!("group {group:?}"));
            let mut message = format!("No knob named {name:?} in {scope}.");
            let close = near(&groups, name);
            if !close.is_empty() {
                message.push_str(&format!(" Close: {}.", close.join(", ")));
            }
            message.push_str(&format!(" Groups: {}.", listed(&groups)));
            Err(message)
        }
        many => Err(format!(
            "Which {name:?}? {}; pass one as group.",
            many.iter().map(|(group, knob)| format!("{}/{}", group.name, knob.name)).collect::<Vec<_>>().join(", ")
        )),
    }
}

fn parse_bool(knob: &Knob, value: &Value) -> Result<f32, String> {
    match value {
        Value::Bool(on) => Ok(if *on { 1.0 } else { 0.0 }),
        Value::Number(n) if n.as_f64() == Some(1.0) => Ok(1.0),
        Value::Number(n) if n.as_f64() == Some(0.0) => Ok(0.0),
        Value::String(text) if matches!(text.to_ascii_lowercase().as_str(), "on" | "true" | "yes") => Ok(1.0),
        Value::String(text) if matches!(text.to_ascii_lowercase().as_str(), "off" | "false" | "no") => Ok(0.0),
        _ => Err(format!("{} is a switch: pass true or false.", knob.name)),
    }
}

fn parse_choice(knob: &Knob, value: &Value) -> Result<f32, String> {
    match value {
        Value::Number(n) => {
            let index = n.as_f64().filter(|n| n.is_finite() && n.fract() == 0.0).ok_or_else(|| {
                format!("{} is a choice of {}: pass a label or an index.", knob.name, choice_labels(knob))
            })?;
            if index < 0.0 || index >= knob.labels.len() as f64 {
                return Err(format!(
                    "{} has no option {index} (0-{}): {}.",
                    knob.name,
                    knob.labels.len().saturating_sub(1),
                    choice_labels(knob)
                ));
            }
            Ok(index as f32)
        }
        Value::String(text) => knob
            .labels
            .iter()
            .position(|label| label.eq_ignore_ascii_case(text.trim()))
            .map(|index| index as f32)
            .ok_or_else(|| format!("{} has no option {text:?}: {}.", knob.name, choice_labels(knob))),
        _ => Err(format!("{} is a choice of {}: pass a label or an index.", knob.name, choice_labels(knob))),
    }
}

fn parse(knob: &Knob, value: &Value) -> Result<f32, String> {
    match kind(knob) {
        Kind::Bool => parse_bool(knob, value),
        Kind::Choice => parse_choice(knob, value),
        Kind::Number => match value {
            Value::Number(n) => n.as_f64().map(|n| n as f32).filter(|n| n.is_finite()).ok_or_else(|| {
                format!("{} takes a number between {} and {}.", knob.name, knob.min, knob.max)
            }),
            _ => Err(format!("{} takes a number between {} and {}.", knob.name, knob.min, knob.max)),
        },
    }
}

/// Moves one knob as the panel would: an Experimental knob writes through its `Settings` row and
/// takes back the value Settings kept, the rest get an undoable `change`.
fn write(app: &mut App, knob: &Knob, value: f32, tx: &mut Tx) {
    app.diag.knobs.change(knob, value);
    let Some(mirror) = find_mirror(knob.name) else { return };
    if !mirror.is_visible(app) {
        return;
    }
    let kept = app.diag.knobs.get(knob);
    mirror.write(app, kept, tx);
    let after = mirror.read(&app.settings);
    mirror_set(app, &mirror.knob, after);
}

/// Saves the overrides, syncs the readability thread-locals the timeline draws with, and repaints.
fn finish(app: &mut App, tx: &mut Tx) {
    session_view::knobs::sync_tables(&app.diag.knobs);
    if app.persists() {
        persist(app);
    }
    tx.instant();
}

fn changed_row(group: &Group, knob: &Knob, before: f32, after: f32) -> Value {
    json!({
        "group": group.name,
        "name": knob.name,
        "value": value_json(knob, after),
        "previous": value_json(knob, before),
    })
}

/// Applies each change, answering the ones that don't resolve and leaving the rest untouched.
pub(crate) fn set(app: &mut App, changes: &[Change<'_>], tx: &mut Tx) -> Value {
    if !cfg!(feature = "knobs") {
        return json!({
            "applied": [],
            "errors": [{ "error": "This build has no live knobs: it was built without the \"knobs\" feature." }],
        });
    }
    let mut applied = Vec::new();
    let mut errors = Vec::new();
    for change in changes {
        let result = resolve(app, change.group, change.name).and_then(|(group, knob)| {
            let value = parse(knob, change.value)?;
            let before = app.diag.knobs.get(knob);
            write(app, knob, value, tx);
            Ok(changed_row(group, knob, before, app.diag.knobs.get(knob)))
        });
        match result {
            Ok(row) => applied.push(row),
            Err(error) => errors.push(json!({ "group": change.group, "name": change.name, "error": error })),
        }
    }
    if !applied.is_empty() {
        finish(app, tx);
    }
    json!({ "applied": applied, "errors": errors })
}

/// Puts one knob, every knob in a group, or every knob back to its default.
pub(crate) fn reset(app: &mut App, group: Option<&str>, name: Option<&str>, all: bool, tx: &mut Tx) -> Result<Value, String> {
    if !cfg!(feature = "knobs") {
        return Err("This build has no live knobs: it was built without the \"knobs\" feature.".to_owned());
    }
    if all && name.is_some() {
        return Err("Pass all: true on its own, or a name.".to_owned());
    }
    let targets: Vec<(&'static Group, &'static Knob)> = if all {
        selected(app, group)?.iter().flat_map(|group| group.knobs.iter().map(move |knob| (*group, knob))).collect()
    } else if let Some(name) = name {
        vec![resolve(app, group, name)?]
    } else if let Some(group) = group {
        selected(app, Some(group))?.iter().flat_map(|group| group.knobs.iter().map(move |knob| (*group, knob))).collect()
    } else {
        return Err("Nothing to reset: pass name, group, or all: true.".to_owned());
    };
    let mut reset = Vec::new();
    for (group, knob) in targets {
        let before = app.diag.knobs.get(knob);
        app.diag.knobs.reset_knob(knob);
        if let Some(mirror) = find_mirror(knob.name)
            && mirror.is_visible(app)
        {
            mirror.write(app, knob.default, tx);
            let after = mirror.read(&app.settings);
            mirror_set(app, &mirror.knob, after);
        }
        reset.push(changed_row(group, knob, before, app.diag.knobs.get(knob)));
    }
    if !reset.is_empty() {
        finish(app, tx);
    }
    Ok(json!({ "reset": reset }))
}
