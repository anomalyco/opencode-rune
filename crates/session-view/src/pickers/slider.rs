//! Effort is an ordered scale; arbitrary provider modes stay in the ordinary menu.
//! The single variant from packages/desktop/crates/session-view/src/pickers/host.rs
//! becomes a rail only for ordered levels. Persistent can't be another stop beyond
//! Max: packages/ai/src/protocols/openai-responses.ts drops effort in that mode.

use opencode_i18n::t;
use rune::{El, Key, KeyEvent, Spring, Tx, col, el, icon, row, text};
use rune_kit::headless::Slider;

use super::{Item, Kind, PickerHost, menu, presets};
use crate::focus::FocusExt;
use crate::palette::Pal;
use crate::style::{UI, UI_MED, UI_SMALL};

pub(super) const WIDTH: f32 = 304.0;
const THUMB: f32 = 14.0;
const SETTLE: Spring = Spring::new(0.22, 0.0);

pub(super) fn available(items: &[Item]) -> bool {
    let mut levels = items.iter().filter(|i| !matches!(i.key.as_str(), "default" | "persistent"));
    levels.clone().count() >= 2 && levels.all(|i| presets::EFFORT_ORDER.contains(&i.key.as_str()))
}

pub(super) fn order(items: &mut [Item]) {
    if available(items) {
        // Default is always first. Anything outside the scale (Persistent) comes last.
        items[1..].sort_by_key(|i| presets::EFFORT_ORDER.iter().position(|k| *k == i.key).unwrap_or(usize::MAX));
    }
}

pub(super) fn toggle_persistent(s: &mut impl PickerHost, tx: &mut Tx) {
    let items = s.picker_items_for(Kind::Effort);
    if !items.iter().any(|i| i.key == "persistent") { return; }
    let model = s.selection().model;
    if model.variant == "persistent" {
        let pk = s.pickers();
        let previous = pk.prefs.resume_level(&pk.standard_key(&model.key()));
        let choice = items.iter().find(|i| i.key == previous && previous != "persistent");
        s.apply_selection_for(Kind::Effort, choice.map_or("default", |i| i.key.as_str()));
    } else {
        s.apply_selection_for(Kind::Effort, "persistent");
    }
    s.hover_picker_option("persistent".into(), tx);
}

/// The existing menu handles Up/Down, Return, Escape and focus return. Horizontal
/// steps move directly along the rail, without stepping into either special mode.
pub(super) fn key(s: &mut impl PickerHost, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if ev.mods != Default::default() { return false; }
    let items = s.picker_items();
    if !available(&items) { return false; }
    let current = s.picker_current(Kind::Effort);
    if current == "persistent" {
        return match &ev.key {
            Key::Enter => { toggle_persistent(s, tx); true }
            Key::Text(t) if t == " " => { toggle_persistent(s, tx); true }
            Key::Up | Key::Down | Key::Home | Key::End => { tx.focus("option-persistent", true); true }
            _ => false,
        };
    }
    if !matches!(ev.key, Key::Left | Key::Right) { return false; }
    let levels = scale(&items);
    let forward = (ev.key == Key::Right) == (opencode_i18n::direction() == opencode_i18n::Direction::Ltr);
    let at = levels.iter().position(|i| i.key == current).map_or(0, |n| {
        if forward { (n + 1).min(levels.len() - 1) } else { n.saturating_sub(1) }
    });
    let id = &levels[at].key;
    s.apply_selection_for(Kind::Effort, id);
    let effect = menu::step(&mut s.pickers_mut().menu, menu::Event::Highlight { key: id.clone(), ring: true });
    s.apply_menu_effect(effect, tx);
    true
}

fn scale(items: &[Item]) -> &[Item] {
    let end = items.len() - usize::from(items.last().is_some_and(|i| i.key == "persistent"));
    &items[1..end]
}

pub(super) fn view<S: PickerHost>(s: &S, p: &Pal, items: &[Item]) -> Option<El> {
    if !available(items) { return None; }
    let current = s.picker_current(Kind::Effort);
    let persistent = current == "persistent" && items.last().is_some_and(|i| i.key == "persistent");
    let mut body = col().key("effort-control").w_full().padding(6.0);
    if !persistent {
        let levels = scale(items);
        let position = match &s.pickers().menu {
            menu::State::Scrubbing { position } => Some(position.clamp(0.0, (levels.len() - 1) as f32)),
            _ => levels.iter().position(|i| i.key == current).map(|n| n as f32),
        };
        let at = position.map(|x| x.round() as usize);
        let header = row().key("heading").w_full().pl(8.0).center_y()
            .child(text(t!("model.presets.effort")).font(UI_MED).color(p.text).grow(1.0))
            .child(label::<S>(p, &items[0], at.is_none()).px(8.0));
        let mut labels = row().key("labels").w_full();
        for (index, item) in levels.iter().enumerate() {
            labels = labels.child(label::<S>(p, item, Some(index) == at).w(0.0).grow(1.0));
        }
        body = body.child(header).child(rail::<S>(p, levels, position)).child(labels);
    }
    if let Some(mode) = items.last().filter(|i| i.key == "persistent") {
        if !persistent {
            body = body.child(crate::popover::divider(p, "mode-rule").my(6.0));
        }
        let model = s.selection().model;
        let mut line = row().key("persistent-row").w_full().h(34.0).center_y().gap(7.0).px(8.0)
            .radius(6.0).hover(p.hover)
            .on_press(|s: &mut S, tx: &mut Tx| toggle_persistent(s, tx))
            .child(icon(&presets::CLOCK, 14.0).color(p.icon))
            .child(text(mode.label.clone()).font(UI).color(p.text).grow(1.0));
        let mut toggle = rune_kit::Switch::new(persistent).web().label(mode.label.clone()).hide_label()
            .on_toggle_tx(|s: &mut S, tx: &mut Tx| toggle_persistent(s, tx))
            .build(&crate::palette::kit(p)).key("option-persistent");
        // OpenAI's fixed deadline and inheritance rules are provider-specific
        // (packages/ai/src/protocols/openai-responses.ts, packages/core/src/tool/plugin/subagent.ts).
        if s.pickers().standard_key(&model.key()) == "openai:gpt-6.3-astra" {
            let limit = opencode_i18n::plural!("sidebar.inbox.elapsed.hours", 24);
            let hint = t!("rune.model.persistent.description");
            line = line.help(hint).child(text(format!("≤ {limit}")).font(UI_SMALL).color(p.muted));
            toggle = toggle.description_static(hint);
        }
        body = body.child(line.child(toggle));
    }
    Some(body)
}

fn label<S: PickerHost>(p: &Pal, item: &Item, on: bool) -> El {
    let key = item.key.clone();
    el().key(format!("option-{key}")).role("button").label(item.label.clone()).checked(on)
        .h(26.0).radius(5.0).center().focus_inset(p).focusable(true).tab_index(-1)
        .hover(p.hover).press(p.pressed)
        .on_press(move |s: &mut S, tx: &mut Tx| {
            s.hover_picker_option(key.clone(), tx);
            s.apply_selection_for(Kind::Effort, &key);
        })
        .child(text(item.label.clone()).font(UI_SMALL)
            .color(if on { p.text } else { p.muted }).truncate_fade())
}

fn rail<S: PickerHost>(p: &Pal, levels: &[Item], position: Option<f32>) -> El {
    let max = (levels.len() - 1) as f32;
    let value = position.unwrap_or(0.0);
    let frac = value / max;
    let ticks = (0..levels.len()).fold(row().key("ticks").center_y(), |line, i| {
        let line = if i == 0 { line } else { line.child(el().grow(1.0)) };
        let color = if position.is_some_and(|x| x >= i as f32) { p.text } else { p.icon_muted };
        line.child(el().size(5.0, 5.0).radius(2.5).fill(color))
    });
    let track = el().key("track").h(3.0).radius(1.5).fill(p.border)
        .pin(Some(THUMB / 2.0), Some(14.5), Some(THUMB / 2.0), None)
        .child(el().key("fill").h(3.0).radius(1.5).w_frac(frac).fill(p.text).motion(SETTLE));
    let mut visual = el().h(32.0).w(0.0).grow(max).radius(6.0).focus_inset(p)
        .child(track)
        .child(ticks.pin(Some(4.5), Some(13.5), Some(4.5), None));
    if position.is_some() {
        let thumb = el().key("thumb").size(THUMB, THUMB).radius(THUMB * 0.5).fill(p.text)
            .border(1.0, p.layer2).motion(SETTLE);
        visual = visual.child(row().key("lane").pin(Some(0.0), Some(9.0), Some(0.0), None)
            .child(el().grow(frac)).child(thumb).child(el().grow(1.0 - frac)));
    }
    let value_text = position.map_or(t!("common.default"), |x| levels[x.round() as usize].label.as_str());
    let ids: Vec<_> = levels.iter().map(|i| i.key.clone()).collect();
    let slider = Slider::new("effort-rail", value)
        .label(t!("model.presets.effort")).value_text(value_text)
        .range(0.0..=max).keyboard_step(1.0).knob_size(THUMB).mixed(position.is_none())
        .content(visual)
        .on_change_tx(move |s: &mut S, pos, done, tx| {
            if s.pickers().open() != Some(Kind::Effort) { return; }
            if done {
                menu::step(&mut s.pickers_mut().menu, menu::Event::StopScrub);
                let Some(id) = ids.get(pos.round() as usize) else { return };
                if s.picker_items().iter().any(|i| i.key == *id) {
                    s.apply_selection_for(Kind::Effort, id);
                }
            } else {
                menu::step(&mut s.pickers_mut().menu, menu::Event::Scrub(pos));
                tx.instant();
            }
        })
        .on_cancel(|s: &mut S| { menu::step(&mut s.pickers_mut().menu, menu::Event::StopScrub); })
        .build();
    // Centers of the first and last equal-width label slots are the two travel limits.
    let inset = || el().grow(0.5).w(0.0);
    row().key("scale").w_full().center_y().child(inset())
        .child(slider.mx(-THUMB / 2.0)).child(inset())
}
