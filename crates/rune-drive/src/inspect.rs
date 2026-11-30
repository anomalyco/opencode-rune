//! `ui.state`, `ui.snapshot`, `ui.matches` and the text `ui.capture` from Rune's element tree.
//!
//! One numbering serves all of them: the visible elements worth naming (a key, a label, text or a
//! role), in tree order, numbered from 1. `ui.state` lists the interactive ones with the same
//! numbers, so a semantic node's `element` is a `ui.click` target.

use std::collections::HashMap;

use rune::ElementInfo;
use serde_json::{Map, Value, json};

const CLICKABLE: &[&str] = &[
    "button", "link", "checkbox", "radio", "switch", "tab", "menuitem", "menuitemcheckbox", "menuitemradio", "option",
    "treeitem", "combobox", "textbox", "searchbox", "slider", "spinbutton",
];

/// An element as the protocol names it.
pub(crate) struct Node {
    pub(crate) num: u64,
    pub(crate) id: String,
    pub(crate) parent: Option<String>,
    pub(crate) role: &'static str,
    pub(crate) label: Option<String>,
    /// The visible part, in window points.
    pub(crate) rect: [f32; 4],
    focused: bool,
    focusable: bool,
    clickable: bool,
    editor: bool,
    selected: bool,
    expanded: Option<bool>,
}

impl Node {
    fn interactive(&self) -> bool {
        self.clickable || self.focusable || self.editor
    }
}

pub(crate) struct Inspected {
    pub(crate) nodes: Vec<Node>,
    editing: bool,
    texts: Vec<([f32; 4], String)>,
}

pub(crate) fn inspect(elements: &[ElementInfo]) -> Inspected {
    let shown: Vec<&ElementInfo> = elements
        .iter()
        .filter(|e| !e.inert && !e.exiting && e.visible[2] > 0.5 && e.visible[3] > 0.5 && e.opacity * e.layer_opacity > 0.01)
        .collect();
    let editing = shown.iter().any(|e| e.edit_range.is_some() || (e.focused && editor(e)));
    let texts = shown.iter().filter_map(|e| Some((e.visible, e.text.as_deref().map(plain).filter(|t| !t.trim().is_empty())?))).collect();
    let named: Vec<&ElementInfo> = shown.into_iter().filter(|e| e.key.is_some() || label(e).is_some() || !matches!(e.role, "" | "group" | "none" | "generic")).collect();
    let mut keys: HashMap<&str, usize> = HashMap::new();
    for e in &named {
        if let Some(key) = e.key.as_deref() {
            *keys.entry(key).or_default() += 1;
        }
    }
    let mut by_path: HashMap<&str, String> = HashMap::new();
    let mut nodes = Vec::with_capacity(named.len());
    for (i, e) in named.iter().enumerate() {
        let id = match e.key.as_deref() {
            Some(key) if !key.is_empty() && keys.get(key) == Some(&1) => key.to_owned(),
            _ if !e.path.is_empty() => e.path.clone(),
            _ => format!("element-{}", i + 1),
        };
        let mut parent = None;
        let mut path = e.path.as_str();
        while let Some((up, _)) = path.rsplit_once('/') {
            if let Some(id) = by_path.get(up) {
                parent = Some(id.clone());
                break;
            }
            path = up;
        }
        by_path.insert(e.path.as_str(), id.clone());
        let editor = editor(e);
        nodes.push(Node {
            num: i as u64 + 1,
            id,
            parent,
            role: if e.role.is_empty() { "generic" } else { e.role },
            label: label(e),
            rect: e.visible,
            focused: e.focused,
            focusable: e.focusable,
            clickable: e.focusable || CLICKABLE.contains(&e.role),
            editor,
            selected: e.item_selected,
            expanded: e.expanded,
        });
    }
    Inspected { nodes, editing, texts }
}

fn editor(e: &ElementInfo) -> bool {
    e.edit_range.is_some() || e.caret.is_some() || matches!(e.role, "textbox" | "searchbox")
}

fn label(e: &ElementInfo) -> Option<String> {
    let text = plain(e.label.as_deref().or(e.text.as_deref())?);
    let text = text.trim();
    (!text.is_empty()).then(|| text.chars().take(240).collect())
}

/// Text as a person reads it: without the bidirectional controls that isolate a path or a name
/// in a sentence (a file name in a reply), which a script's search string never has.
fn plain(text: &str) -> String {
    text.chars().filter(|c| !matches!(c, '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')).collect()
}

impl Inspected {
    /// `Frontend.State`.
    pub(crate) fn state(&self) -> Value {
        let focused = self.nodes.iter().find(|n| n.focused).map(|n| n.num);
        let elements: Vec<Value> = self
            .nodes
            .iter()
            .filter(|n| n.interactive())
            .map(|n| {
                json!({
                    "id": n.id, "num": n.num,
                    "x": n.rect[0].round(), "y": n.rect[1].round(), "width": n.rect[2].round(), "height": n.rect[3].round(),
                    "focusable": n.focusable, "focused": n.focused, "clickable": n.clickable, "editor": n.editor,
                })
            })
            .collect();
        let mut focus = Map::new();
        if let Some(num) = focused {
            focus.insert("renderable".into(), num.into());
        }
        focus.insert("editor".into(), self.editing.into());
        json!({ "focused": focus, "elements": elements })
    }

    /// `Frontend.SemanticSnapshot`.
    pub(crate) fn snapshot(&self) -> Value {
        let nodes: Vec<Value> = self
            .nodes
            .iter()
            .map(|n| {
                let mut node = Map::new();
                node.insert("id".into(), n.id.clone().into());
                if let Some(parent) = &n.parent {
                    node.insert("parent".into(), parent.clone().into());
                }
                node.insert("role".into(), n.role.into());
                if let Some(label) = &n.label {
                    node.insert("label".into(), label.clone().into());
                }
                node.insert("element".into(), n.num.into());
                if n.focused {
                    node.insert("focused".into(), true.into());
                }
                if n.selected {
                    node.insert("selected".into(), true.into());
                }
                if let Some(expanded) = n.expanded {
                    node.insert("expanded".into(), expanded.into());
                }
                Value::Object(node)
            })
            .collect();
        json!({ "format": "opencode-ui-snapshot-v1", "nodes": nodes })
    }

    /// `ui.matches`: some visible text or label contains `text`.
    pub(crate) fn matches(&self, text: &str) -> bool {
        self.texts.iter().any(|(_, t)| t.contains(text)) || self.nodes.iter().any(|n| n.label.as_deref().is_some_and(|l| l.contains(text)))
    }

    pub(crate) fn by_num(&self, num: u64) -> Option<&Node> {
        self.nodes.iter().find(|n| n.num == num)
    }

    pub(crate) fn by_id(&self, id: &str) -> Option<&Node> {
        self.nodes.iter().find(|n| n.id == id)
    }

    /// A terminal-shaped `Frontend.CapturedFrame` of the visible text on an 8 by 16 point grid,
    /// for what reads frames as text (Drive's wait evidence). `ui.capture.image` has the pixels.
    pub(crate) fn text_frame(&self, size: (f32, f32)) -> Value {
        const CELL: (f32, f32) = (8.0, 16.0);
        let cols = (size.0 / CELL.0).ceil().max(1.0) as usize;
        let rows = (size.1 / CELL.1).ceil().max(1.0) as usize;
        let mut grid = vec![vec![' '; cols]; rows];
        for (rect, text) in &self.texts {
            let row = ((rect[1] + rect[3] / 2.0) / CELL.1).floor();
            let col = (rect[0] / CELL.0).floor();
            if row < 0.0 || col < 0.0 || row as usize >= rows {
                continue;
            }
            let line = text.lines().next().unwrap_or("");
            for (i, c) in line.chars().enumerate() {
                if let Some(cell) = grid[row as usize].get_mut(col as usize + i) {
                    *cell = c;
                }
            }
        }
        let lines: Vec<Value> = grid
            .into_iter()
            .map(|row| {
                let text: String = row.into_iter().collect();
                json!({ "spans": [{ "text": text, "fg": [255, 255, 255, 255], "bg": [0, 0, 0, 255], "attributes": 0, "width": cols }] })
            })
            .collect();
        json!({ "cols": cols, "rows": rows, "cursor": [0, 0], "lines": lines })
    }
}
