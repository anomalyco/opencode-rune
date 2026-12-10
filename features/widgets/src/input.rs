//! A widget's keyboard focus and pointer capture (`specs/v2/widgets-input.md`), one widget at a
//! time, as an explicit machine:
//!
//! ```text
//!        click / Tab / a key inside                     the next click, capture asked for
//! Free ──────────────────────────▶ Focused { Off } ───────────────────────────▶ Focused { On }
//!   ▲                                  │   ▲ releasePointer / root prop dropped ─────┘
//!   └── Esc, a click outside, the window losing focus, leaving full screen,
//!       another session, the widget closing: releases both at once ──┘
//! ```
//!
//! Focused, the widget's keys go to its widget template (`key` events), except Cmd chords (Ctrl off
//! macOS), which the app keeps; Esc is never delivered. Captured, the window locks and hides the
//! pointer (`Tx::set_pointer_mode`): presses arrive as `down`/`up` with their button and moves as
//! its raw relative `dx`, `dy`. Releasing sends `up` for keys still held, `focus: false`, and `capture: false` if it
//! held the pointer.

use opencode_widget::{Event, Key, WidgetEvent};
use opencode_widget_view::Input;
use rune::{PointerMode, Tx};

use crate::{WidgetsHost, advance, live};

#[derive(Clone, Debug, Default, PartialEq)]
pub enum Focus {
    #[default]
    Free,
    Focused { id: String, keys: Vec<(String, String)>, capture: Capture },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Capture {
    Off,
    /// Held, by the canvas node whose press granted it (`""` for none).
    On { node: String },
}

/// Sends `event` to widget `id`'s widget template: its `update`, or its live program.
pub(crate) fn tell(host: &mut dyn WidgetsHost, id: &str, event: WidgetEvent) {
    let Some(e) = host.widgets().entries.get(id) else { return };
    if e.machine.running() {
        live::deliver(host, id, &event);
    } else if matches!(e.machine.phase, opencode_widget::Phase::Ready { .. }) {
        advance(host, id, Event::Input(event));
    }
}

/// Shows the machine's state in widget `id`'s view.
fn show(host: &mut dyn WidgetsHost, id: &str) {
    let (focused, captured) = match &host.widgets().focus {
        Focus::Focused { id: f, capture, .. } if f == id => (true, matches!(capture, Capture::On { .. })),
        _ => (false, false),
    };
    if let Some(e) = host.widgets_mut().entries.get_mut(id) {
        e.local.set_input(focused, captured);
    }
}

/// Widget `id` takes the keyboard (a click, Tab or a key inside it); another that had it lets go.
fn focus(host: &mut dyn WidgetsHost, id: &str) {
    if matches!(&host.widgets().focus, Focus::Focused { id: f, .. } if f == id) {
        return;
    }
    release(host);
    host.widgets_mut().focus = Focus::Focused { id: id.to_owned(), keys: Vec::new(), capture: Capture::Off };
    show(host, id);
    tell(host, id, WidgetEvent::focus(true));
}

/// Lets go of the keyboard and the pointer at once.
pub fn release(host: &mut dyn WidgetsHost) {
    let Focus::Focused { id, keys, capture } = std::mem::take(&mut host.widgets_mut().focus) else { return };
    for (key, code) in keys {
        tell(host, &id, WidgetEvent::key(&Key { kind: "up".into(), key, code, repeat: false, shift: false, alt: false, ctrl: false, meta: false }));
    }
    show(host, &id);
    tell(host, &id, WidgetEvent::focus(false));
    if matches!(capture, Capture::On { .. }) {
        tell(host, &id, WidgetEvent::capture(false));
    }
}

/// Gives the pointer back while keeping the keyboard (`releasePointer`, the root prop dropped).
fn uncapture(host: &mut dyn WidgetsHost, id: &str) {
    let Focus::Focused { id: f, capture, .. } = &mut host.widgets_mut().focus else { return };
    if f != id || matches!(capture, Capture::Off) {
        return;
    }
    *capture = Capture::Off;
    show(host, id);
    tell(host, id, WidgetEvent::capture(false));
}

/// What widget `id`'s view heard; true when it was taken.
pub fn take(host: &mut dyn WidgetsHost, id: &str, input: Input<'_>, tx: &mut Tx) -> bool {
    match input {
        Input::Key { event, up } => {
            // Back full screen always closes it, letting go of both (`widgets-fullscreen.md`).
            if host.widgets().screen.is(id) && crate::fullscreen::back_key(event) {
                if !up {
                    crate::back(host, tx);
                    tx.blur();
                }
                return true;
            }
            // Esc is never delivered: it always lets go of both at once.
            if event.key == rune::Key::Escape {
                if !up {
                    release(host);
                    tx.blur();
                }
                return true;
            }
            // The app's chords (Cmd, Ctrl off macOS) still reach it.
            if event.mods.cmd {
                return false;
            }
            if !up {
                focus(host, id);
            }
            let key = Key {
                kind: if up { "up" } else { "down" }.into(),
                key: rune::dom_key(&event.key).map_or_else(|| format!("{:?}", event.key), std::borrow::Cow::into_owned),
                code: tx.physical_key().map(|c| format!("{c:?}")).unwrap_or_default(),
                repeat: tx.key_repeat(),
                shift: event.mods.shift,
                alt: event.mods.alt,
                ctrl: event.mods.ctrl,
                meta: event.mods.logo,
            };
            let Focus::Focused { id: f, keys, .. } = &mut host.widgets_mut().focus else { return false };
            if f != id {
                return false;
            }
            let pair = (key.key.clone(), key.code.clone());
            if up {
                keys.retain(|k| *k != pair);
            } else if !keys.contains(&pair) {
                keys.push(pair);
            }
            tell(host, id, WidgetEvent::key(&key));
            true
        }
        Input::Press { id: node } => {
            focus(host, id);
            let key = if host.widgets().screen.is(id) { format!("widget-screen-{id}") } else { format!("widget-{id}") };
            tx.focus(key, false);
            let wants = host.widgets().entries.get(id).is_some_and(|e| e.wants_capture());
            if let Focus::Focused { capture: c @ Capture::Off, .. } = &mut host.widgets_mut().focus
                && wants
            {
                *c = Capture::On { node: node.unwrap_or("").to_owned() };
                // The lock takes the press's release: the press ends here, so Esc isn't spent ending it.
                tx.cancel_pointer();
                show(host, id);
                tell(host, id, WidgetEvent::capture(true));
            }
            true
        }
    }
}

/// Checks what the focused widget holds ([`check`]), and locks the pointer while it holds it
/// captured: the motion and buttons the lock heard since go to it.
pub(crate) fn poll(host: &mut dyn WidgetsHost, tx: &mut Tx) {
    check(host, tx);
    let Focus::Focused { id, capture: Capture::On { node }, .. } = host.widgets().focus.clone() else {
        tx.set_pointer_mode(PointerMode::FREE);
        return;
    };
    tx.set_pointer_mode(PointerMode::locked());
    let [dx, dy] = tx.take_raw_pointer_motion();
    if dx != 0.0 || dy != 0.0 {
        tell(host, &id, WidgetEvent::captured_move(node.clone(), f64::from(dx), f64::from(dy)));
    }
    for b in tx.take_raw_pointer_buttons() {
        // As DOM `button` numbers it.
        let button = match b.button {
            rune::PointerButton::Primary => 0,
            rune::PointerButton::Middle => 1,
            _ => 2,
        };
        tell(host, &id, WidgetEvent::captured_button(node.clone(), b.pressed, button));
    }
}

/// Lets go when the focused widget closed, went away, or its session isn't shown (unless it is
/// full screen), when focus moved outside it, and gives the pointer back when the widget no
/// longer asks for it.
fn check(host: &mut dyn WidgetsHost, tx: &mut Tx) {
    let Focus::Focused { id, capture, .. } = host.widgets().focus.clone() else { return };
    let shown = host.widget_session().map(|s| s.0);
    let Some(e) = host.widgets().entries.get(&id) else {
        host.widgets_mut().focus = Focus::Free;
        return;
    };
    let full = host.widgets().screen.is(&id);
    let here = e.machine.open_here() && (full || host.widgets().here(&id, &e.session, shown.as_deref()));
    // Focus on the widget's frame, or a control in it (keyed by its node path).
    let inside = tx.focused().is_some_and(|k| k == format!("widget-{id}") || (full && k == format!("widget-screen-{id}")) || k == "w" || k.starts_with("w."));
    if !here || !inside {
        release(host);
        return;
    }
    if matches!(capture, Capture::On { .. }) && !e.wants_capture() {
        uncapture(host, &id);
    }
}

/// The window lost focus: the widget lets go of both.
pub fn window_focus(host: &mut dyn WidgetsHost, focused: bool) {
    if !focused {
        release(host);
    }
}
