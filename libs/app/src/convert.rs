//! Protocol ⇄ toolkit translation (the table in `vibe_proto`'s crate docs).

use vibe_gfx::Point;
use vibe_proto::{Button, Event as PEvent, Key as PKey, KeyState, Modifiers as PMods};
use vibe_ui::{
    CursorShape as UCursor, Event as UEvent, Key as UKey, Modifiers as UMods, MouseButton,
};

/// The toolkit key for a protocol key (`None` for modifier and media keys).
pub fn ui_key(k: PKey) -> Option<UKey> {
    Some(match k {
        PKey::Char(c) => UKey::Char(c),
        PKey::Enter => UKey::Enter,
        PKey::Escape => UKey::Escape,
        PKey::Backspace => UKey::Backspace,
        PKey::Delete => UKey::Delete,
        PKey::Tab => UKey::Tab,
        PKey::Left => UKey::Left,
        PKey::Right => UKey::Right,
        PKey::Up => UKey::Up,
        PKey::Down => UKey::Down,
        PKey::Home => UKey::Home,
        PKey::End => UKey::End,
        PKey::PageUp => UKey::PageUp,
        PKey::PageDown => UKey::PageDown,
        PKey::Insert => UKey::Insert,
        PKey::F(n) if (1..=12).contains(&n) => UKey::F(n),
        _ => return None,
    })
}

/// Toolkit modifiers from protocol modifier bits.
pub fn ui_mods(m: PMods) -> UMods {
    UMods {
        shift: m.has(PMods::SHIFT),
        ctrl: m.has(PMods::CTRL),
        alt: m.has(PMods::ALT),
        logo: m.has(PMods::LOGO),
    }
}

fn ui_button(b: Button) -> Option<MouseButton> {
    match b {
        Button::Left => Some(MouseButton::Left),
        Button::Right => Some(MouseButton::Right),
        Button::Middle => Some(MouseButton::Middle),
        Button::Back | Button::Forward => None,
    }
}

/// Translates one compositor input event into at most two toolkit events (a key press may
/// give `KeyDown` + `Text`). Window-management events (`Configure`, `FrameDone`, ...) give
/// none.
pub fn to_ui_events(ev: &PEvent, mut out: impl FnMut(UEvent)) {
    match *ev {
        PEvent::PointerEnter { x, y, .. } => out(UEvent::PointerEnter(Point::new(x, y))),
        PEvent::PointerLeave { .. } => out(UEvent::PointerLeave),
        PEvent::PointerMotion { x, y, .. } => out(UEvent::PointerMove(Point::new(x, y))),
        PEvent::PointerButton {
            x,
            y,
            button,
            pressed,
            mods,
            ..
        } => {
            if let Some(button) = ui_button(button) {
                let pos = Point::new(x, y);
                out(if pressed {
                    UEvent::PointerDown {
                        pos,
                        button,
                        mods: ui_mods(mods),
                    }
                } else {
                    UEvent::PointerUp { pos, button }
                });
            }
        }
        PEvent::Scroll { x, y, dx, dy, .. } => out(UEvent::Scroll {
            pos: Point::new(x, y),
            dx,
            dy,
        }),
        PEvent::Key {
            key,
            mods,
            state,
            text,
            ..
        } => {
            if let Some(k) = ui_key(key) {
                out(match state {
                    KeyState::Released => UEvent::KeyUp {
                        key: k,
                        mods: ui_mods(mods),
                    },
                    _ => UEvent::KeyDown {
                        key: k,
                        mods: ui_mods(mods),
                    },
                });
            }
            // The compositor sends no text while Ctrl/Alt/Logo is held; control characters
            // are keys, not text.
            if state != KeyState::Released
                && let Some(c) = text
                && !c.is_control()
            {
                out(UEvent::Text(c));
            }
        }
        PEvent::FocusIn { .. } => out(UEvent::FocusGained),
        PEvent::FocusOut { .. } => out(UEvent::FocusLost),
        PEvent::CloseRequested { .. } => out(UEvent::CloseRequested),
        PEvent::Clipboard { ref text } => out(UEvent::Paste(text.clone())),
        _ => {}
    }
}

/// The protocol cursor for a toolkit cursor.
pub fn proto_cursor(s: UCursor) -> vibe_proto::CursorShape {
    use vibe_proto::CursorShape as C;
    match s {
        UCursor::Default => C::Default,
        UCursor::Pointer => C::Pointer,
        UCursor::Text => C::Text,
        UCursor::ResizeH => C::ResizeH,
        UCursor::ResizeV => C::ResizeV,
        UCursor::Crosshair => C::Crosshair,
        UCursor::NotAllowed => C::NotAllowed,
        UCursor::Busy => C::Busy,
        UCursor::Hidden => C::Hidden,
    }
}
