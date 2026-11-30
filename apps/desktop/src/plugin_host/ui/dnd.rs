//! Reusable drag-and-drop host nodes (`ui.dragItem`, `ui.dropZone`, contract 1.15) backed by an
//! explicit `DragState` state machine in a registered `opencode_kernel::Slot` and a `PLUGIN_TOP`
//! drop-indicator / ghost overlay.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use rune::{Drag, El, Key, KeyEvent, Phase, TextStyle, Tx, col, el, row, text};
use rune_luau::{Data, NodeArgs, Press};
use session_view::palette::Elevate as _;

use crate::App;
use crate::palette::Pal;
use crate::plugin_host::cx;

/// Minimum pointer travel (logical points) before `Armed` transitions to `Dragging`.
const DRAG_THRESHOLD: f32 = 4.0;

/// Kernel slot holding this window's plugin drag-and-drop runtime state.
pub(crate) static DRAG: opencode_kernel::Slot<DragRuntime> = opencode_kernel::Slot::new();

/// Drop placement relative to the hovered `ui.dropZone`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DropPlacement {
    Before,
    Inside,
    After,
}

impl DropPlacement {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Before => "before",
            Self::Inside => "inside",
            Self::After => "after",
        }
    }
}

/// Active drop zone hit under the pointer during a drag.
#[derive(Clone, Debug, PartialEq)]
pub struct OverZone {
    pub zone_key: String,
    pub rect: [f32; 4],
    pub placement: DropPlacement,
    pub local: [f32; 2],
}

/// Explicit drag-and-drop state machine.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum DragState {
    #[default]
    Idle,
    /// Pointer pressed on a `ui.dragItem`; becomes `Dragging` once moved past `DRAG_THRESHOLD`.
    Armed {
        plugin: Rc<str>,
        group: String,
        data: String,
        origin: [f32; 2],
    },
    /// Active drag in progress.
    Dragging {
        plugin: Rc<str>,
        group: String,
        data: String,
        pointer: [f32; 2],
        over_zone: Option<OverZone>,
    },
}

impl DragState {
    fn plugin(&self) -> Option<&str> {
        match self {
            Self::Idle => None,
            Self::Armed { plugin, .. } | Self::Dragging { plugin, .. } => Some(plugin.as_ref()),
        }
    }

    pub fn is_dragging(&self) -> bool {
        matches!(self, Self::Dragging { .. })
    }
}

/// Input events for [`step`].
pub enum DragEvent {
    Press {
        plugin: Rc<str>,
        group: String,
        data: String,
        pointer: [f32; 2],
    },
    Move {
        pointer: [f32; 2],
        hit: Option<OverZone>,
    },
    Release {
        cancelled: bool,
    },
    Cancel,
    ClearPlugin(Rc<str>),
}

/// Effects returned by [`step`] for the caller to run.
pub enum DragEffect {
    Start {
        group: String,
        data: String,
        pointer: [f32; 2],
    },
    Over {
        zone_key: String,
        group: String,
        data: String,
        placement: DropPlacement,
        local: [f32; 2],
    },
    Drop {
        zone_key: String,
        group: String,
        data: String,
        placement: DropPlacement,
    },
    End {
        group: String,
        data: String,
        cancelled: bool,
    },
}

/// Pure transition function for [`DragState`].
pub fn step(state: &mut DragState, event: DragEvent) -> Vec<DragEffect> {
    let mut effects = Vec::new();
    match event {
        DragEvent::Press { plugin, group, data, pointer } => {
            *state = DragState::Armed { plugin, group, data, origin: pointer };
        }
        DragEvent::Move { pointer, hit } => match state {
            DragState::Armed { plugin, group, data, origin } => {
                let dx = pointer[0] - origin[0];
                let dy = pointer[1] - origin[1];
                if dx * dx + dy * dy >= DRAG_THRESHOLD * DRAG_THRESHOLD {
                    let plugin = plugin.clone();
                    let group = group.clone();
                    let data = data.clone();
                    effects.push(DragEffect::Start { group: group.clone(), data: data.clone(), pointer });
                    if let Some(ref z) = hit {
                        effects.push(DragEffect::Over {
                            zone_key: z.zone_key.clone(),
                            group: group.clone(),
                            data: data.clone(),
                            placement: z.placement,
                            local: z.local,
                        });
                    }
                    *state = DragState::Dragging { plugin, group, data, pointer, over_zone: hit };
                }
            }
            DragState::Dragging { group, data, pointer: cur_ptr, over_zone, .. } => {
                *cur_ptr = pointer;
                let changed_target = match (&*over_zone, &hit) {
                    (Some(a), Some(b)) => a.zone_key != b.zone_key || a.placement != b.placement,
                    (None, Some(_)) => true,
                    _ => false,
                };
                *over_zone = hit.clone();
                if changed_target && let Some(z) = hit {
                    effects.push(DragEffect::Over {
                        zone_key: z.zone_key,
                        group: group.clone(),
                        data: data.clone(),
                        placement: z.placement,
                        local: z.local,
                    });
                }
            }
            DragState::Idle => {}
        },
        DragEvent::Release { cancelled } => {
            let prev = std::mem::take(state);
            if let DragState::Dragging { group, data, over_zone, .. } = prev {
                if !cancelled && let Some(z) = over_zone {
                    effects.push(DragEffect::Drop {
                        zone_key: z.zone_key,
                        group: group.clone(),
                        data: data.clone(),
                        placement: z.placement,
                    });
                }
                effects.push(DragEffect::End { group, data, cancelled });
            }
        }
        DragEvent::Cancel => {
            let prev = std::mem::take(state);
            if let DragState::Dragging { group, data, .. } = prev {
                effects.push(DragEffect::End { group, data, cancelled: true });
            }
        }
        DragEvent::ClearPlugin(id) => {
            if state.plugin() == Some(id.as_ref()) {
                *state = DragState::Idle;
            }
        }
    }
    effects
}

struct ZoneEntry {
    plugin: Rc<str>,
    surface: String,
    group: String,
    disabled: bool,
    rect: Option<[f32; 4]>,
    on_drag_over: Option<Press>,
    on_drop: Option<Press>,
}

thread_local! {
    static RENDERING_ZONES: RefCell<Option<(String, Vec<String>)>> = const { RefCell::new(None) };
}

/// RAII guard tracking which `ui.dropZone` keys rendered during one plugin surface render,
/// pruning unmounted zones from that surface once the render executes.
pub(crate) struct DndSurfaceGuard {
    prev: Option<Option<(String, Vec<String>)>>,
}

impl DndSurfaceGuard {
    pub(crate) fn finish(mut self, app: &App, plugin: &Rc<str>, surface: &str, executed: bool) {
        let prev = self.prev.take().flatten();
        let seen = RENDERING_ZONES.with(|slot| std::mem::replace(&mut *slot.borrow_mut(), prev));
        if !executed {
            return;
        }
        let kept = seen.map(|(_, keys)| keys).unwrap_or_default();
        app.kernel.slots.untracked(&DRAG).zones.borrow_mut().retain(|k, z| {
            !(z.plugin == *plugin && z.surface == surface && !kept.iter().any(|x| x == k))
        });
    }
}

impl Drop for DndSurfaceGuard {
    fn drop(&mut self) {
        if let Some(prev) = self.prev.take() {
            RENDERING_ZONES.with(|slot| *slot.borrow_mut() = prev);
        }
    }
}

/// Begins tracking `ui.dropZone` keys drawn during a plugin surface render.
pub(crate) fn begin_surface_render(surface: &str) -> DndSurfaceGuard {
    let prev = RENDERING_ZONES.with(|slot| slot.borrow_mut().replace((surface.to_owned(), Vec::new())));
    DndSurfaceGuard { prev: Some(prev) }
}

#[derive(Default)]
pub(crate) struct DragRuntime {
    pub state: DragState,
    active_end: Option<Press>,
    zones: RefCell<HashMap<String, ZoneEntry>>,
}

impl DragRuntime {
    fn hit_test(&self, group: &str, pointer: [f32; 2]) -> Option<OverZone> {
        let zones = self.zones.borrow();
        let [px, py] = pointer;
        let mut best: Option<(f32, OverZone)> = None;
        for (zone_key, entry) in zones.iter() {
            if entry.disabled || entry.group != group {
                continue;
            }
            let Some(rect) = entry.rect else { continue };
            let [rx, ry, rw, rh] = rect;
            if rw <= 0.0 || rh <= 0.0 {
                continue;
            }
            if px < rx || px > rx + rw || py < ry || py > ry + rh {
                continue;
            }
            let rel_y = (py - ry) / rh;
            let placement = if rel_y < 0.25 {
                DropPlacement::Before
            } else if rel_y > 0.75 {
                DropPlacement::After
            } else {
                DropPlacement::Inside
            };
            let area = rw * rh;
            if best.as_ref().is_none_or(|(best_area, _)| area < *best_area) {
                best = Some((
                    area,
                    OverZone {
                        zone_key: zone_key.clone(),
                        rect,
                        placement,
                        local: [px - rx, py - ry],
                    },
                ));
            }
        }
        best.map(|(_, hit)| hit)
    }
}

fn run_effects(
    app: &mut App,
    effects: Vec<DragEffect>,
    on_start: Option<&Press>,
    on_end: Option<&Press>,
    tx: &mut Tx,
) {
    for effect in effects {
        match effect {
            DragEffect::Start { group, data, pointer } => {
                if let Some(cb) = on_start {
                    cb.run(
                        app,
                        tx,
                        vec![
                            ("group", Data::String(group)),
                            ("data", Data::String(data)),
                            ("x", Data::Number(f64::from(pointer[0]))),
                            ("y", Data::Number(f64::from(pointer[1]))),
                        ],
                    );
                }
            }
            DragEffect::Over { zone_key, group, data, placement, local } => {
                let cb = app
                    .kernel
                    .slots
                    .untracked(&DRAG)
                    .zones
                    .borrow()
                    .get(&zone_key)
                    .and_then(|z| z.on_drag_over.clone());
                if let Some(cb) = cb {
                    cb.run(
                        app,
                        tx,
                        vec![
                            ("data", Data::String(data)),
                            ("group", Data::String(group)),
                            ("placement", Data::String(placement.as_str().to_owned())),
                            ("x", Data::Number(f64::from(local[0]))),
                            ("y", Data::Number(f64::from(local[1]))),
                        ],
                    );
                }
            }
            DragEffect::Drop { zone_key, group, data, placement } => {
                let cb = app
                    .kernel
                    .slots
                    .untracked(&DRAG)
                    .zones
                    .borrow()
                    .get(&zone_key)
                    .and_then(|z| z.on_drop.clone());
                if let Some(cb) = cb {
                    cb.run(
                        app,
                        tx,
                        vec![
                            ("data", Data::String(data)),
                            ("group", Data::String(group)),
                            ("placement", Data::String(placement.as_str().to_owned())),
                        ],
                    );
                }
            }
            DragEffect::End { group, data, cancelled } => {
                let fallback = app.kernel.slots.get_mut(&DRAG).active_end.take();
                if let Some(cb) = on_end.or(fallback.as_ref()) {
                    cb.run(
                        app,
                        tx,
                        vec![
                            ("group", Data::String(group)),
                            ("data", Data::String(data)),
                            ("cancelled", Data::Bool(cancelled)),
                        ],
                    );
                }
            }
        }
    }
}

/// `ui.dragItem({ key, group, data, disabled?, onDragStart?, onDragEnd? }, children)`.
pub(crate) fn drag_item(a: &mut NodeArgs) -> Result<El, String> {
    let group = a.string("group").unwrap_or_default().to_owned();
    let data = a.string("data").unwrap_or_default().to_owned();
    let disabled = a.flag("disabled");
    let on_start = a.press_later("onDragStart");
    let on_end = a.press_later("onDragEnd");
    let plugin: Rc<str> = cx::rendering().unwrap_or_else(|| Rc::from("plugin"));

    let mut out = col().children(std::mem::take(&mut a.children));
    if disabled || group.is_empty() {
        return Ok(out);
    }
    out = out.on_drag(move |app: &mut App, d: &mut Drag, tx: &mut Tx| {
        let pointer = d.window_point();
        let effects = match d.phase {
            Phase::Down => {
                let rt = app.kernel.slots.get_mut(&DRAG);
                rt.active_end = on_end.clone();
                step(
                    &mut rt.state,
                    DragEvent::Press {
                        plugin: plugin.clone(),
                        group: group.clone(),
                        data: data.clone(),
                        pointer,
                    },
                )
            }
            Phase::Move => {
                let hit = app.kernel.slots.untracked(&DRAG).hit_test(&group, pointer);
                let rt = app.kernel.slots.get_mut(&DRAG);
                let effects = step(&mut rt.state, DragEvent::Move { pointer, hit });
                if rt.state.is_dragging() {
                    tx.instant();
                } else {
                    tx.live_only();
                }
                effects
            }
            Phase::Up => {
                let rt = app.kernel.slots.get_mut(&DRAG);
                let was_dragging = rt.state.is_dragging();
                let effects = step(&mut rt.state, DragEvent::Release { cancelled: d.cancelled() });
                if was_dragging {
                    tx.instant();
                } else {
                    rt.active_end = None;
                    tx.live_only();
                }
                effects
            }
        };
        if !effects.is_empty() {
            tx.instant();
            run_effects(app, effects, on_start.as_ref(), on_end.as_ref(), tx);
        }
    });
    Ok(out)
}

/// `ui.dropZone({ key, group, disabled?, onDragOver?, onDrop? }, children)`.
pub(crate) fn drop_zone(a: &mut NodeArgs) -> Result<El, String> {
    let group = a.string("group").unwrap_or_default().to_owned();
    let disabled = a.flag("disabled");
    let on_drag_over = a.press_later("onDragOver");
    let on_drop = a.press_later("onDrop");
    let plugin: Rc<str> = cx::rendering().unwrap_or_else(|| Rc::from("plugin"));
    let user_key = a.string("key").unwrap_or("drop-zone").to_owned();
    let full_key = format!("{plugin}:{user_key}");
    let surface = RENDERING_ZONES.with(|slot| {
        if let Some((surf, keys)) = &mut *slot.borrow_mut() {
            keys.push(full_key.clone());
            surf.clone()
        } else {
            String::new()
        }
    });

    cx::with_app(|app| {
        let rt = app.kernel.slots.untracked(&DRAG);
        let mut zones = rt.zones.borrow_mut();
        let prev_rect = zones.get(&full_key).and_then(|z| z.rect);
        zones.insert(
            full_key.clone(),
            ZoneEntry {
                plugin: plugin.clone(),
                surface,
                group: group.clone(),
                disabled,
                rect: prev_rect,
                on_drag_over,
                on_drop,
            },
        );
    });

    let layout_key = full_key;
    let out = col()
        .key(user_key)
        .children(std::mem::take(&mut a.children))
        .on_layout_tx(move |app: &mut App, rect, tx: &mut Tx| {
            if let Some(entry) = app.kernel.slots.untracked(&DRAG).zones.borrow_mut().get_mut(&layout_key) {
                entry.rect = Some(rect);
            }
            tx.live_only();
        });
    Ok(out)
}

/// Cancels an active plugin drag on Escape.
pub(crate) fn on_key(app: &mut App, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if ev.key != Key::Escape || !app.kernel.slots.untracked(&DRAG).state.is_dragging() {
        return false;
    }
    let effects = step(&mut app.kernel.slots.get_mut(&DRAG).state, DragEvent::Cancel);
    if !effects.is_empty() {
        tx.instant();
        run_effects(app, effects, None, None, tx);
    }
    true
}

/// Cleans up drag state and drop zones owned by `plugin` on stop or hot-reload.
pub(crate) fn clear_plugin(app: &mut App, plugin: &str) {
    app.kernel
        .slots
        .untracked(&DRAG)
        .zones
        .borrow_mut()
        .retain(|_, z| z.plugin.as_ref() != plugin);
    if app.kernel.slots.untracked(&DRAG).state.plugin() == Some(plugin) {
        let rt = app.kernel.slots.get_mut(&DRAG);
        rt.active_end = None;
        let _ = step(&mut rt.state, DragEvent::ClearPlugin(Rc::from(plugin)));
    }
}

/// Renders the drop-zone placement indicator and subtle floating drag ghost in `PLUGIN_TOP`.
pub(crate) fn overlay(app: &App, p: &Pal) -> Vec<El> {
    let DragState::Dragging { data, pointer, over_zone, .. } = &app.kernel.slots.get(&DRAG).state else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(z) = over_zone {
        let [rx, ry, rw, rh] = z.rect;
        let indicator = match z.placement {
            DropPlacement::Before => el()
                .key("plugin-dnd-indicator")
                .absolute(rx, (ry - 1.0).max(0.0))
                .size(rw.max(4.0), 2.0)
                .radius(1.0)
                .fill(p.bg_accent)
                .a11y_hidden(),
            DropPlacement::After => el()
                .key("plugin-dnd-indicator")
                .absolute(rx, (ry + rh - 1.0).max(0.0))
                .size(rw.max(4.0), 2.0)
                .radius(1.0)
                .fill(p.bg_accent)
                .a11y_hidden(),
            DropPlacement::Inside => el()
                .key("plugin-dnd-indicator")
                .absolute(rx, ry)
                .size(rw.max(4.0), rh.max(4.0))
                .radius(6.0)
                .fill(p.selection)
                .border(1.5, p.bg_accent)
                .a11y_hidden(),
        };
        out.push(indicator);
    }

    let label: String = if data.chars().count() > 28 {
        let mut s: String = data.chars().take(27).collect();
        s.push('\u{2026}');
        s
    } else if data.is_empty() {
        "Dragging".to_owned()
    } else {
        data.clone()
    };
    let ghost = row()
        .key("plugin-dnd-ghost")
        .absolute(pointer[0] + 12.0, pointer[1] + 10.0)
        .h(26.0)
        .px(10.0)
        .center_y()
        .radius(6.0)
        .fill(p.layer1.alpha(0.94))
        .border(0.5, p.border)
        .elevate(p.floating)
        .a11y_hidden()
        .child(text(label).font(TextStyle::new(12.0, 500.0).lh(16.0)).color(p.text).single_line());
    out.push(ghost);
    out
}
