//! Rich `ui.tooltip(props, { trigger, content })` host node and its `PLUGIN_TOP` overlay.
//!
//! Hover visibility is driven by an explicit state machine ([`TooltipState`], [`TooltipEvent`],
//! [`step`]) stored in a kernel [`Slot`](opencode_kernel::Slot) (zero fields on `struct App`).
//! The floating tooltip card renders at `PLUGIN_TOP` (escaping scrollports and ancestor clips) and
//! is cached in `rune::memo::memo_with_hash` so subsequent frames while hovering enter zero Luau
//! VMs unless the plugin's own state changes.

use std::cell::{Cell, RefCell};
use std::hash::{Hash, Hasher};
use std::rc::Rc;

use rune::{Align, El, Side, Spring, Transition, Tx, col, el};
use rune_luau::NodeArgs;
use session_view::palette::Elevate as _;

use crate::App;
use crate::palette::Pal;
use crate::plugin_host::cx;

/// Kernel slot holding this window's rich plugin tooltip runtime state.
pub(crate) static TOOLTIP: opencode_kernel::Slot<TooltipRuntime> = opencode_kernel::Slot::new();

/// Explicit visibility state machine for pointer-hovered rich plugin tooltips.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum TooltipState {
    #[default]
    Closed,
    Open {
        plugin: Rc<str>,
        key: String,
    },
}

/// Input events for [`step`].
pub enum TooltipEvent {
    HoverEnter { plugin: Rc<str>, key: String },
    HoverLeave(String),
    Dismiss,
}

/// Transitions [`TooltipState`]; returns `true` when the state changed.
pub fn step(state: &mut TooltipState, event: TooltipEvent) -> bool {
    let prev = state.clone();
    match (&*state, event) {
        (_, TooltipEvent::HoverEnter { plugin, key }) => {
            *state = TooltipState::Open { plugin, key };
        }
        (TooltipState::Open { key, .. }, TooltipEvent::HoverLeave(left)) if *key == left => {
            *state = TooltipState::Closed;
        }
        (_, TooltipEvent::Dismiss) => {
            *state = TooltipState::Closed;
        }
        _ => {}
    }
    *state != prev
}

struct PendingTooltip {
    anchor: String,
    side: Side,
    align: Align,
    gap: f32,
    content: El,
}

#[derive(Default)]
pub(crate) struct TooltipRuntime {
    state: TooltipState,
    pending: RefCell<Option<PendingTooltip>>,
    forced: RefCell<Option<String>>,
    active_key: RefCell<Option<String>>,
    deposit_gen: Cell<u64>,
}

thread_local! {
    static SURFACE_CTX: RefCell<Option<(String, u32)>> = const { RefCell::new(None) };
}

/// Scopes deterministic anchor keys for unkeyed `ui.tooltip` calls within one surface render.
pub(crate) fn with_surface<R>(surface: &str, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<(String, u32)>);
    impl Drop for Restore {
        fn drop(&mut self) {
            SURFACE_CTX.set(self.0.take());
        }
    }
    let _restore = Restore(SURFACE_CTX.replace(Some((surface.to_owned(), 0))));
    f()
}

fn next_anchor_key(plugin: &str, user_key: Option<&str>) -> String {
    if let Some(k) = user_key {
        return format!("plugin-tip-{plugin}-{k}");
    }
    SURFACE_CTX.with_borrow_mut(|ctx| match ctx {
        Some((surface, seq)) => {
            let n = *seq;
            *seq = n.wrapping_add(1);
            format!("plugin-tip-{surface}-{n}")
        }
        None => format!("plugin-tip-{plugin}"),
    })
}

fn parse_side(s: Option<&str>) -> Side {
    match s {
        Some("top") => Side::Top,
        Some("left") => Side::Left,
        Some("right") => Side::Right,
        _ => Side::Bottom,
    }
}

fn parse_align(s: Option<&str>) -> Align {
    match s {
        Some("start") => Align::Start,
        Some("end") => Align::End,
        _ => Align::Center,
    }
}

/// `ui.tooltip(props, { trigger, content })`: renders `trigger` and shows rich `UiNode`
/// `content` anchored to it in the `PLUGIN_TOP` overlay while hovered or while `open` is true.
pub(crate) fn node(a: &mut NodeArgs) -> Result<El, String> {
    let side = parse_side(a.string("side").or_else(|| a.string("helpSide")));
    let align = parse_align(a.string("align"));
    let gap = a.number("gap").map_or(6.0, |n| n as f32);
    let force_open = a.flag("open") || a.flag("helpOpen");
    let disabled = a.flag("disabled");
    let user_key = a.string("key").map(str::to_owned);

    if a.children.is_empty() {
        return Ok(el());
    }
    let trigger = a.children.remove(0);
    if a.children.is_empty() {
        return Ok(match user_key {
            Some(k) => trigger.key(k),
            None => trigger,
        });
    }
    let content = a.children.remove(0);

    let plugin: Rc<str> = cx::rendering().unwrap_or_else(|| Rc::from("plugin"));
    let anchor_key = next_anchor_key(&plugin, user_key.as_deref());
    cx::read(cx::Dep::Tooltip(anchor_key.clone()));

    cx::with_app(|app| {
        let rt = app.kernel.slots.untracked(&TOOLTIP);
        {
            let mut forced = rt.forced.borrow_mut();
            if force_open {
                *forced = Some(anchor_key.clone());
            } else if forced.as_deref() == Some(anchor_key.as_str()) {
                *forced = None;
            }
        }
        let hovered = !disabled && matches!(&rt.state, TooltipState::Open { key, .. } if *key == anchor_key);
        if force_open || hovered {
            let seq = rt.deposit_gen.get().wrapping_add(1);
            rt.deposit_gen.set(seq);
            *rt.pending.borrow_mut() = Some(PendingTooltip {
                anchor: anchor_key.clone(),
                side,
                align,
                gap,
                content,
            });
        }
    });

    let mut inner = el().key(anchor_key.clone()).child(trigger);
    if !disabled {
        let tip_plugin = plugin.clone();
        let tip_key = anchor_key.clone();
        inner = inner.on_hover_change(move |app: &mut App, inside: bool, tx: &mut Tx| {
            let ev = if inside {
                TooltipEvent::HoverEnter { plugin: tip_plugin.clone(), key: tip_key.clone() }
            } else {
                TooltipEvent::HoverLeave(tip_key.clone())
            };
            let changed = step(&mut app.kernel.slots.get_mut(&TOOLTIP).state, ev);
            if changed {
                if inside
                    && let Some(idx) = app.plugins.find(&tip_plugin)
                    && let Some(script) = app.plugins.list[idx].adopted_script()
                {
                    tx.invalidate_memos_by_prefix(script.memo_prefix());
                }
                tx.instant();
            } else {
                tx.live_only();
            }
        });
    }
    Ok(match user_key {
        Some(k) => el().key(k).child(inner),
        None => inner,
    })
}

/// Hides any open rich plugin tooltip on Escape without consuming the key for layers below.
pub(crate) fn on_key(app: &mut App, ev: &rune::KeyEvent, tx: &mut Tx) -> bool {
    if ev.key != rune::Key::Escape {
        return false;
    }
    let rt = app.kernel.slots.get_mut(&TOOLTIP);
    if step(&mut rt.state, TooltipEvent::Dismiss) {
        rt.pending.borrow_mut().take();
        rt.active_key.borrow_mut().take();
        tx.instant();
    }
    false
}

/// Memo dependency version for one rich tooltip `anchor_key`: `1` while open, `0` while closed.
pub(crate) fn dep_version(app: &App, key: &str) -> u64 {
    let rt = app.kernel.slots.untracked(&TOOLTIP);
    let open = matches!(&rt.state, TooltipState::Open { key: k, .. } if k == key)
        || rt.forced.borrow().as_deref() == Some(key);
    u64::from(open)
}

/// Aggregate version hashed into `plugin_host::surfaces_version` so regions containing a
/// `ui.tooltip` trigger rebuild when its hover state transitions (constant while closed).
pub(crate) fn version(app: &App) -> u64 {
    let rt = app.kernel.slots.get(&TOOLTIP);
    let mut h = std::hash::DefaultHasher::new();
    rt.state.hash(&mut h);
    rt.forced.borrow().hash(&mut h);
    h.finish()
}

/// Renders the active rich plugin tooltip card in the `PLUGIN_TOP` overlay layer.
pub(crate) fn overlay(app: &App, p: &Pal) -> Vec<El> {
    let rt = app.kernel.slots.get(&TOOLTIP);
    let desired = match &rt.state {
        TooltipState::Open { key, .. } => Some(key.clone()),
        TooltipState::Closed => rt.forced.borrow().clone(),
    };
    let Some(desired_key) = desired else {
        rt.pending.borrow_mut().take();
        rt.active_key.borrow_mut().take();
        return Vec::new();
    };
    let memo_id = format!("plugin-tooltip-overlay-{desired_key}");
    let hash_ver = |seq: u64| {
        let mut h = std::hash::DefaultHasher::new();
        (&desired_key, seq, p.theme, p.generation, p.dark).hash(&mut h);
        h.finish()
    };
    if let Some(pending) = rt.pending.borrow_mut().take() {
        *rt.active_key.borrow_mut() = Some(pending.anchor.clone());
        let ver = hash_ver(rt.deposit_gen.get());
        return vec![rune::memo::memo_with_hash(memo_id, ver, move || build_card(p, pending))];
    }
    if rt.active_key.borrow().as_deref() == Some(desired_key.as_str()) {
        let ver = hash_ver(rt.deposit_gen.get());
        return vec![rune::memo::memo_with_hash(memo_id, ver, el)];
    }
    Vec::new()
}

fn build_card(p: &Pal, tip: PendingTooltip) -> El {
    let (px, py) = opencode_ui::tooltip::COMPACT_PADDING;
    col()
        .key(format!("plugin-tooltip-{}", tip.anchor))
        .role("tooltip")
        .px(px + 2.0)
        .py(py + 2.0)
        .radius(6.0)
        .fill(p.layer1)
        .elevate(p.floating)
        .transition(Transition::none())
        .motion(Spring::NONE)
        .inert()
        .a11y_hidden()
        .anchored_fit(tip.anchor, tip.side, tip.align, tip.gap)
        .anchored_round()
        .child(tip.content)
}
