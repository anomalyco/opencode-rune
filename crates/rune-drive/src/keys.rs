//! Protocol key names (`ui.press`, as OpenCode's `KeyCodes` and Kitty names) as Rune key events.

use rune::{Key, KeyEvent, Mods};

use crate::protocol::{Direction, Modifiers};

/// `ui.press`: a named key, else the key's own text. Ctrl with a character is a command chord
/// (`Key::Command`), as Rune reports Ctrl+C off macOS.
pub(crate) fn press(key: &str, modifiers: Modifiers) -> KeyEvent {
    let lower = key.to_lowercase();
    let name = lower.strip_prefix("arrow_").unwrap_or(&lower);
    let named = match name {
        "return" | "enter" | "linefeed" => Some(Key::Enter),
        "tab" => Some(Key::Tab),
        "backspace" => Some(Key::Backspace),
        "delete" => Some(Key::Delete),
        "insert" => Some(Key::Insert),
        "home" => Some(Key::Home),
        "end" => Some(Key::End),
        "pageup" => Some(Key::PageUp),
        "pagedown" => Some(Key::PageDown),
        "escape" | "esc" => Some(Key::Escape),
        "up" => Some(Key::Up),
        "down" => Some(Key::Down),
        "left" => Some(Key::Left),
        "right" => Some(Key::Right),
        "space" => Some(Key::Text(" ".into())),
        _ => name.strip_prefix('f').and_then(|n| n.parse::<u8>().ok()).filter(|n| (1..=24).contains(n)).map(Key::Function),
    };
    let mods = mods(modifiers);
    let key = match named {
        Some(key) => key,
        None if mods.cmd && key.chars().count() == 1 => Key::Command(key.chars().next().map_or(' ', |c| c.to_ascii_lowercase())),
        None if modifiers.shift && key.chars().count() == 1 => Key::Text(key.to_uppercase()),
        None => Key::Text(key.to_owned()),
    };
    KeyEvent { key, mods }
}

/// One typed character, as a keyboard sends it.
pub(crate) fn text(c: char) -> KeyEvent {
    KeyEvent { key: Key::Text(c.to_string()), mods: Mods::default() }
}

pub(crate) fn arrow(direction: Direction) -> KeyEvent {
    let key = match direction {
        Direction::Up => Key::Up,
        Direction::Down => Key::Down,
        Direction::Left => Key::Left,
        Direction::Right => Key::Right,
    };
    KeyEvent { key, mods: Mods::default() }
}

pub(crate) fn enter() -> KeyEvent {
    KeyEvent { key: Key::Enter, mods: Mods::default() }
}

/// Ctrl is the primary shortcut modifier off macOS (`cmd` with `ctrl`); on macOS the logo key is.
fn mods(m: Modifiers) -> Mods {
    let mac = cfg!(target_os = "macos");
    Mods { shift: m.shift, cmd: if mac { m.logo } else { m.ctrl }, alt: m.alt, ctrl: m.ctrl, logo: m.logo }
}
