//! Toolkit key events → terminal input.
//!
//! The compositor applies the keyboard layout: a key press arrives as `KeyDown(Key::Char(c))`
//! with the key's *unshifted* character (for shortcuts) and, when it produces text, a separate
//! `Text(c)` with the final character (Shift, AltGr, Caps Lock, dead keys applied). Text is not
//! sent while Ctrl, Alt or Logo is held. So: plain typing goes through `Text`; Ctrl/Alt
//! combinations through `KeyDown`; named keys always through `KeyDown`.

use vibe_term::{Key, Mods};
use vibe_ui::{Key as UKey, Modifiers};

/// What a key press means to the terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Encode and send to the program.
    Send(Key, Mods),
    /// Ctrl-C: interrupt the program (see `vibe_rt::tty`).
    Interrupt,
    /// Copy the selection to the clipboard (Ctrl+Shift+C, Ctrl+Insert).
    Copy,
    /// Paste the clipboard (Ctrl+Shift+V, Shift+Insert).
    Paste,
    /// Text comes with the `Text` event, or the key is the desktop's (Logo).
    Ignore,
}

pub fn mods(m: Modifiers) -> Mods {
    let mut r = Mods::NONE;
    if m.shift {
        r = r | Mods::SHIFT;
    }
    if m.alt {
        r = r | Mods::ALT;
    }
    if m.ctrl {
        r = r | Mods::CTRL;
    }
    if m.logo {
        r = r | Mods::SUPER;
    }
    r
}

pub fn map(key: UKey, m: Modifiers) -> Action {
    if m.logo {
        return Action::Ignore;
    }
    match key {
        UKey::Char('c') if m.ctrl && m.shift && !m.alt => Action::Copy,
        UKey::Char('v') if m.ctrl && m.shift && !m.alt => Action::Paste,
        UKey::Insert if m.ctrl && !m.shift => Action::Copy,
        UKey::Insert if m.shift && !m.ctrl => Action::Paste,
        UKey::Char('c') if m.ctrl && !m.shift && !m.alt => Action::Interrupt,
        UKey::Char(c) if m.ctrl || m.alt => {
            // Alt+Shift+letter: the shifted letter after ESC (the layout gave the unshifted one).
            let c = if m.shift && !m.ctrl {
                c.to_ascii_uppercase()
            } else {
                c
            };
            let mut k = mods(m);
            if m.ctrl {
                // Ctrl+Shift+letter is the same control byte.
                k = Mods(k.0 & !Mods::SHIFT.0);
            }
            Action::Send(Key::Char(c), k)
        }
        UKey::Char(_) => Action::Ignore,
        UKey::Enter => Action::Send(Key::Enter, mods(m)),
        UKey::Escape => Action::Send(Key::Escape, mods(m)),
        UKey::Backspace => Action::Send(Key::Backspace, mods(m)),
        UKey::Delete => Action::Send(Key::Delete, mods(m)),
        UKey::Tab => Action::Send(Key::Tab, mods(m)),
        UKey::Left => Action::Send(Key::Left, mods(m)),
        UKey::Right => Action::Send(Key::Right, mods(m)),
        UKey::Up => Action::Send(Key::Up, mods(m)),
        UKey::Down => Action::Send(Key::Down, mods(m)),
        UKey::Home => Action::Send(Key::Home, mods(m)),
        UKey::End => Action::Send(Key::End, mods(m)),
        UKey::PageUp => Action::Send(Key::PageUp, mods(m)),
        UKey::PageDown => Action::Send(Key::PageDown, mods(m)),
        UKey::Insert => Action::Send(Key::Insert, mods(m)),
        UKey::F(n) => Action::Send(Key::F(n), mods(m)),
    }
}
