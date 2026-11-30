//! Resizable `ui.splitPane(props, { first, second })` host node (contract 1.15).
//!
//! Divider dragging is governed by an explicit `SplitDragState` state machine stored in a
//! registered `opencode_kernel::Slot`, with pointer drag and `Shift+Arrow` keyboard resize
//! clamped cleanly to `[minSize, maxSize]`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;

use rune::{Cursor, Drag, El, Key, KeyEvent, Phase, Tx, col, el, row};
use rune_luau::{Data, NodeArgs};

use crate::App;
use crate::palette::{Pal, pal};
use crate::plugin_host::cx;

const DEFAULT_SIZE: f32 = 240.0;
const DEFAULT_MIN_SIZE: f32 = 80.0;
const KEY_STEP: f32 = 16.0;
const HANDLE_THICKNESS: f32 = 6.0;

/// Kernel slot holding this window's plugin `ui.splitPane` runtime state.
pub(crate) static SPLIT_PANE: opencode_kernel::Slot<SplitPaneRuntime> = opencode_kernel::Slot::new();

/// Orientation of a split pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SplitDir {
    Horizontal,
    Vertical,
}

/// Explicit state machine for dragging a `ui.splitPane` divider.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum SplitDragState {
    #[default]
    Idle,
    Dragging {
        plugin: Rc<str>,
        key: String,
        dir: SplitDir,
        start_size: f32,
        min_size: f32,
        max_size: f32,
        current: f32,
    },
}

impl SplitDragState {
    fn plugin(&self) -> Option<&str> {
        match self {
            Self::Idle => None,
            Self::Dragging { plugin, .. } => Some(plugin.as_ref()),
        }
    }

    fn dragging_key(&self) -> Option<&str> {
        match self {
            Self::Idle => None,
            Self::Dragging { key, .. } => Some(key.as_str()),
        }
    }
}

/// Input events for [`step`].
pub enum SplitDragEvent {
    Down {
        plugin: Rc<str>,
        key: String,
        dir: SplitDir,
        start_size: f32,
        min_size: f32,
        max_size: f32,
    },
    Move {
        delta: f32,
    },
    Up {
        cancelled: bool,
    },
    ClearPlugin(Rc<str>),
}

/// Effects returned by [`step`].
#[derive(Clone, Debug, PartialEq)]
pub enum SplitDragEffect {
    None,
    Resize { key: String, size: f32 },
    Restore { key: String, size: f32 },
}

/// Pure transition function for [`SplitDragState`].
pub fn step(state: &mut SplitDragState, event: SplitDragEvent) -> SplitDragEffect {
    match event {
        SplitDragEvent::Down { plugin, key, dir, start_size, min_size, max_size } => {
            let clamped = start_size.clamp(min_size, max_size.max(min_size));
            *state = SplitDragState::Dragging {
                plugin,
                key,
                dir,
                start_size: clamped,
                min_size,
                max_size: max_size.max(min_size),
                current: clamped,
            };
            SplitDragEffect::None
        }
        SplitDragEvent::Move { delta } => {
            let SplitDragState::Dragging { key, start_size, min_size, max_size, current, .. } = state else {
                return SplitDragEffect::None;
            };
            let next = (*start_size + delta).clamp(*min_size, *max_size);
            if (next - *current).abs() < 0.25 {
                return SplitDragEffect::None;
            }
            *current = next;
            SplitDragEffect::Resize { key: key.clone(), size: next }
        }
        SplitDragEvent::Up { cancelled } => {
            let prev = std::mem::take(state);
            match prev {
                SplitDragState::Dragging { key, start_size, .. } if cancelled => {
                    SplitDragEffect::Restore { key, size: start_size }
                }
                _ => SplitDragEffect::None,
            }
        }
        SplitDragEvent::ClearPlugin(id) => {
            if state.plugin() == Some(id.as_ref()) {
                *state = SplitDragState::Idle;
            }
            SplitDragEffect::None
        }
    }
}

#[derive(Default)]
pub(crate) struct SplitPaneRuntime {
    pub drag: SplitDragState,
    sizes: HashMap<String, f32>,
    last_prop: RefCell<HashMap<String, u32>>,
    extents: RefCell<HashMap<String, f32>>,
}

/// Dependency version for `Dep::SplitPane(full_key)`.
pub(crate) fn dep_version(app: &App, full_key: &str) -> u64 {
    let rt = app.kernel.slots.untracked(&SPLIT_PANE);
    let mut h = DefaultHasher::new();
    rt.sizes.get(full_key).map(|s| s.to_bits()).hash(&mut h);
    (rt.drag.dragging_key() == Some(full_key)).hash(&mut h);
    h.finish()
}

/// Cleans up split-pane state owned by `plugin` on stop or hot-reload.
pub(crate) fn clear_plugin(app: &mut App, plugin: &str) {
    let prefix = format!("{plugin}:");
    let has_any = {
        let rt = app.kernel.slots.untracked(&SPLIT_PANE);
        rt.drag.plugin() == Some(plugin) || rt.sizes.keys().any(|k| k.starts_with(&prefix))
    };
    app.kernel
        .slots
        .untracked(&SPLIT_PANE)
        .last_prop
        .borrow_mut()
        .retain(|k, _| !k.starts_with(&prefix));
    app.kernel
        .slots
        .untracked(&SPLIT_PANE)
        .extents
        .borrow_mut()
        .retain(|k, _| !k.starts_with(&prefix));
    if has_any {
        let rt = app.kernel.slots.get_mut(&SPLIT_PANE);
        let _ = step(&mut rt.drag, SplitDragEvent::ClearPlugin(Rc::from(plugin)));
        rt.sizes.retain(|k, _| !k.starts_with(&prefix));
    }
}

fn effective_bounds(app: &App, full_key: &str, min_size: f32, max_prop: Option<f32>) -> (f32, f32) {
    let min_s = min_size.max(24.0);
    let extent = app.kernel.slots.untracked(&SPLIT_PANE).extents.borrow().get(full_key).copied();
    let avail_max = extent.map(|e| (e - min_s - HANDLE_THICKNESS).max(min_s));
    let max_s = match (max_prop, avail_max) {
        (Some(m), Some(a)) => m.min(a).max(min_s),
        (Some(m), None) => m.max(min_s),
        (None, Some(a)) => a,
        (None, None) => 4096.0_f32.max(min_s),
    };
    (min_s, max_s)
}

/// `ui.splitPane({ key, dir?, size?, minSize?, maxSize?, onResize? }, { first, second })`.
pub(crate) fn node(a: &mut NodeArgs) -> Result<El, String> {
    let dir = match a.string("dir") {
        Some("vertical") => SplitDir::Vertical,
        Some("horizontal") | None => SplitDir::Horizontal,
        Some(other) => return Err(format!("ui.splitPane dir must be horizontal or vertical, got {other:?}")),
    };
    let min_size = a.number("minSize").map_or(DEFAULT_MIN_SIZE, |n| n as f32).max(24.0);
    let max_prop = a.number("maxSize").map(|n| n as f32);
    let prop_size = a.number("size").map(|n| n as f32);
    let on_resize = a.press_later("onResize");
    let user_key = a.string("key").unwrap_or("split-pane").to_owned();
    let plugin: Rc<str> = cx::rendering().unwrap_or_else(|| Rc::from("plugin"));
    let full_key = format!("{plugin}:{user_key}");

    let first = if a.children.is_empty() { el() } else { a.children.remove(0) };
    let second = if a.children.is_empty() { el() } else { a.children.remove(0) };

    cx::read(cx::Dep::SplitPane(full_key.clone()));

    let (current_size, dragging) = cx::with_app(|app| {
        let rt = app.kernel.slots.untracked(&SPLIT_PANE);
        let is_drag = rt.drag.dragging_key() == Some(full_key.as_str());
        let (min_s, max_s) = effective_bounds(app, &full_key, min_size, max_prop);
        let prop_changed = if let Some(ps) = prop_size {
            let bits = ps.to_bits();
            let mut map = rt.last_prop.borrow_mut();
            let prev = map.insert(full_key.clone(), bits);
            prev.is_some_and(|p| p != bits)
        } else {
            false
        };
        let raw = if !is_drag && prop_changed {
            prop_size.unwrap_or(DEFAULT_SIZE)
        } else {
            rt.sizes
                .get(&full_key)
                .copied()
                .or(prop_size)
                .unwrap_or(DEFAULT_SIZE)
        };
        (raw.clamp(min_s, max_s), is_drag)
    })
    .unwrap_or((prop_size.unwrap_or(DEFAULT_SIZE).max(min_size), false));

    let p: Pal = *pal(a.dark());
    let rule_color = if dragging { p.v2.border_focus } else { p.border_muted };

    let first_pane = match dir {
        SplitDir::Horizontal => col().key("split-first").w(current_size).h_full().min_w(0.0).min_h(0.0).child(first),
        SplitDir::Vertical => col().key("split-first").h(current_size).w_full().min_w(0.0).min_h(0.0).child(first),
    };
    let second_pane = col().key("split-second").grow(1.0).shrink().min_w(0.0).min_h(0.0).child(second);

    let drag_key = full_key.clone();
    let drag_plugin = plugin.clone();
    let drag_cb = on_resize.clone();
    let key_key = full_key.clone();
    let key_cb = on_resize;

    let mut divider = match dir {
        SplitDir::Horizontal => row()
            .key(format!("{user_key}-divider"))
            .w(HANDLE_THICKNESS)
            .h_full()
            .center()
            .child(el().w(1.0).h_full().fill(rule_color)),
        SplitDir::Vertical => col()
            .key(format!("{user_key}-divider"))
            .h(HANDLE_THICKNESS)
            .w_full()
            .center()
            .child(el().h(1.0).w_full().fill(rule_color)),
    };

    divider = divider
        .role("separator")
        .focusable(true)
        .cursor(if dir == SplitDir::Horizontal { Cursor::ResizeColumn } else { Cursor::ResizeRow })
        .on_drag(move |app: &mut App, d: &mut Drag, tx: &mut Tx| {
            let (min_s, max_s) = effective_bounds(app, &drag_key, min_size, max_prop);
            let event = match d.phase {
                Phase::Down => {
                    let start = app
                        .kernel
                        .slots
                        .untracked(&SPLIT_PANE)
                        .sizes
                        .get(&drag_key)
                        .copied()
                        .unwrap_or(current_size);
                    SplitDragEvent::Down {
                        plugin: drag_plugin.clone(),
                        key: drag_key.clone(),
                        dir,
                        start_size: start,
                        min_size: min_s,
                        max_size: max_s,
                    }
                }
                Phase::Move => {
                    let delta = match dir {
                        SplitDir::Horizontal => {
                            if d.direction() == rune::Direction::Rtl { -d.dx } else { d.dx }
                        }
                        SplitDir::Vertical => d.dy,
                    };
                    SplitDragEvent::Move { delta }
                }
                Phase::Up => SplitDragEvent::Up { cancelled: d.cancelled() },
            };
            let rt = app.kernel.slots.get_mut(&SPLIT_PANE);
            let effect = step(&mut rt.drag, event);
            match effect {
                SplitDragEffect::Resize { key, size } | SplitDragEffect::Restore { key, size } => {
                    rt.sizes.insert(key, size);
                    tx.instant();
                    if let Some(cb) = &drag_cb {
                        cb.run(app, tx, vec![("size", Data::Number(f64::from(size)))]);
                    }
                }
                SplitDragEffect::None => {
                    if matches!(d.phase, Phase::Down | Phase::Up) {
                        tx.instant();
                    } else {
                        tx.live_only();
                    }
                }
            }
        })
        .on_key(move |app: &mut App, ev: &KeyEvent, tx: &mut Tx| {
            if !ev.mods.shift || ev.mods.cmd || ev.mods.ctrl || ev.mods.alt {
                return false;
            }
            let step_delta = match (dir, &ev.key) {
                (SplitDir::Horizontal, Key::Left) | (SplitDir::Vertical, Key::Up) => -KEY_STEP,
                (SplitDir::Horizontal, Key::Right) | (SplitDir::Vertical, Key::Down) => KEY_STEP,
                _ => return false,
            };
            let (min_s, max_s) = effective_bounds(app, &key_key, min_size, max_prop);
            let cur = app
                .kernel
                .slots
                .untracked(&SPLIT_PANE)
                .sizes
                .get(&key_key)
                .copied()
                .unwrap_or(current_size);
            let next = (cur + step_delta).clamp(min_s, max_s);
            app.kernel.slots.get_mut(&SPLIT_PANE).sizes.insert(key_key.clone(), next);
            tx.instant();
            if let Some(cb) = &key_cb {
                cb.run(app, tx, vec![("size", Data::Number(f64::from(next)))]);
            }
            true
        });

    let layout_key = full_key;
    let container = match dir {
        SplitDir::Horizontal => row(),
        SplitDir::Vertical => col(),
    };
    Ok(container
        .key(user_key)
        .w_full()
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .on_layout_tx(move |app: &mut App, [_, _, w, h], tx: &mut Tx| {
            let ext = match dir {
                SplitDir::Horizontal => w,
                SplitDir::Vertical => h,
            };
            if ext > 0.0 {
                app.kernel.slots.untracked(&SPLIT_PANE).extents.borrow_mut().insert(layout_key.clone(), ext);
            }
            tx.live_only();
        })
        .child(first_pane)
        .child(divider)
        .child(second_pane))
}
