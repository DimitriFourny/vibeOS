//! Input encoding: logical keys, pasted text and pointer events → the bytes a program running
//! in the terminal expects (xterm conventions).

use alloc::vec::Vec;

use crate::screen::{Modes, MouseMode};

/// Keyboard modifiers (bit set).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Hash)]
pub struct Mods(pub u8);

impl Mods {
    /// No modifier.
    pub const NONE: Mods = Mods(0);
    /// Shift.
    pub const SHIFT: Mods = Mods(1);
    /// Alt / Option (sends an `ESC` prefix).
    pub const ALT: Mods = Mods(2);
    /// Control.
    pub const CTRL: Mods = Mods(4);
    /// Super / Command / Meta (reported in xterm modifier parameters only).
    pub const SUPER: Mods = Mods(8);

    /// True if every modifier of `m` is held.
    pub const fn contains(self, m: Mods) -> bool {
        self.0 & m.0 == m.0
    }

    /// True if no modifier is held.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The xterm modifier parameter (`1 + shift + 2·alt + 4·ctrl + 8·meta`).
    fn param(self) -> u8 {
        1 + (self.0 & 15)
    }
}

impl core::ops::BitOr for Mods {
    type Output = Mods;
    fn bitor(self, o: Mods) -> Mods {
        Mods(self.0 | o.0)
    }
}

/// A logical key. Text keys carry the character the layout produced (already shifted);
/// the host maps its toolkit's key events onto these.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    /// A character key (`'a'`, `'A'`, `'1'`, `' '`, `'é'`, …).
    Char(char),
    /// Return / Enter.
    Enter,
    /// Tab (Shift+Tab sends back-tab).
    Tab,
    /// Backspace (sends DEL; Ctrl+Backspace sends BS).
    Backspace,
    /// Escape.
    Escape,
    /// Cursor up.
    Up,
    /// Cursor down.
    Down,
    /// Cursor left.
    Left,
    /// Cursor right.
    Right,
    /// Home.
    Home,
    /// End.
    End,
    /// Page up.
    PageUp,
    /// Page down.
    PageDown,
    /// Insert.
    Insert,
    /// Forward delete.
    Delete,
    /// Function key `F1..=F12` (others are ignored).
    F(u8),
    /// A keypad key: `'0'..='9'`, `'.'`, `'+'`, `'-'`, `'*'`, `'/'`, `'='` or `'\n'` (Enter).
    Keypad(char),
}

/// A pointer button.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButton {
    /// Primary button.
    Left,
    /// Middle button / wheel click.
    Middle,
    /// Secondary button.
    Right,
}

/// What happened to the pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseAction {
    /// A button went down.
    Press(MouseButton),
    /// A button went up.
    Release(MouseButton),
    /// The pointer moved (to another cell), with the button held, if any.
    Move(Option<MouseButton>),
    /// One wheel notch up.
    WheelUp,
    /// One wheel notch down.
    WheelDown,
}

/// A pointer event in cell coordinates (see [`Terminal::cell_at`](crate::Terminal::cell_at)).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MouseEvent {
    /// What happened.
    pub action: MouseAction,
    /// Column (0-based).
    pub col: u16,
    /// Row (0-based, screen rows).
    pub row: u16,
    /// Modifiers held.
    pub mods: Mods,
}

fn csi_mod(out: &mut Vec<u8>, num: u8, m: Mods, fin: u8) {
    out.extend_from_slice(b"\x1b[");
    push_num(out, num as u32);
    out.push(b';');
    push_num(out, m.param() as u32);
    out.push(fin);
}

pub(crate) fn push_num(out: &mut Vec<u8>, mut v: u32) {
    let mut buf = [0u8; 10];
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    out.extend_from_slice(&buf[i..]);
}

/// `ESC [ x` / `ESC O x` (application mode) or `ESC [ 1 ; m x` with modifiers.
fn cursor_key(out: &mut Vec<u8>, m: Mods, app: bool, fin: u8) {
    if m.is_empty() {
        out.extend_from_slice(if app { b"\x1bO" } else { b"\x1b[" });
        out.push(fin);
    } else {
        csi_mod(out, 1, m, fin);
    }
}

/// `ESC [ n ~` or `ESC [ n ; m ~`.
fn tilde_key(out: &mut Vec<u8>, m: Mods, n: u8) {
    if m.is_empty() {
        out.extend_from_slice(b"\x1b[");
        push_num(out, n as u32);
        out.push(b'~');
    } else {
        csi_mod(out, n, m, b'~');
    }
}

/// Encodes a key press; returns false if the key produces nothing.
pub(crate) fn encode_key(key: Key, m: Mods, modes: &Modes, out: &mut Vec<u8>) -> bool {
    let start = out.len();
    let alt = m.contains(Mods::ALT);
    let ctrl = m.contains(Mods::CTRL);
    match key {
        Key::Char(c) => {
            let ctl = if ctrl { ctrl_byte(c) } else { None };
            if alt {
                out.push(0x1b);
            }
            match ctl {
                Some(b) => out.push(b),
                None => {
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                }
            }
        }
        Key::Enter => {
            if alt {
                out.push(0x1b);
            }
            out.extend_from_slice(if modes.newline { b"\r\n" } else { b"\r" });
        }
        Key::Tab => {
            if m.contains(Mods::SHIFT) {
                out.extend_from_slice(b"\x1b[Z");
            } else {
                if alt {
                    out.push(0x1b);
                }
                out.push(b'\t');
            }
        }
        Key::Backspace => {
            if alt {
                out.push(0x1b);
            }
            out.push(if ctrl { 0x08 } else { 0x7f });
        }
        Key::Escape => {
            if alt {
                out.push(0x1b);
            }
            out.push(0x1b);
        }
        Key::Up => cursor_key(out, m, modes.app_cursor, b'A'),
        Key::Down => cursor_key(out, m, modes.app_cursor, b'B'),
        Key::Right => cursor_key(out, m, modes.app_cursor, b'C'),
        Key::Left => cursor_key(out, m, modes.app_cursor, b'D'),
        Key::Home => cursor_key(out, m, modes.app_cursor, b'H'),
        Key::End => cursor_key(out, m, modes.app_cursor, b'F'),
        Key::Insert => tilde_key(out, m, 2),
        Key::Delete => tilde_key(out, m, 3),
        Key::PageUp => tilde_key(out, m, 5),
        Key::PageDown => tilde_key(out, m, 6),
        Key::F(n @ 1..=4) => {
            let fin = b"PQRS"[n as usize - 1];
            if m.is_empty() {
                out.extend_from_slice(b"\x1bO");
                out.push(fin);
            } else {
                csi_mod(out, 1, m, fin);
            }
        }
        Key::F(n @ 5..=12) => tilde_key(out, m, [15, 17, 18, 19, 20, 21, 23, 24][n as usize - 5]),
        Key::F(_) => {}
        Key::Keypad(c) => {
            let app_code = match c {
                '0'..='9' => Some(b'p' + (c as u8 - b'0')),
                '.' => Some(b'n'),
                '+' => Some(b'k'),
                '-' => Some(b'm'),
                '*' => Some(b'j'),
                '/' => Some(b'o'),
                '=' => Some(b'X'),
                '\n' | '\r' => Some(b'M'),
                _ => None,
            };
            match app_code {
                Some(code) if modes.app_keypad => {
                    out.extend_from_slice(b"\x1bO");
                    out.push(code);
                }
                _ if c == '\n' || c == '\r' => return encode_key(Key::Enter, m, modes, out),
                _ => return encode_key(Key::Char(c), m, modes, out),
            }
        }
    }
    out.len() > start
}

/// The C0 byte Ctrl+`c` produces, if any.
fn ctrl_byte(c: char) -> Option<u8> {
    Some(match c {
        'a'..='z' => c as u8 - b'a' + 1,
        'A'..='Z' => c as u8 - b'A' + 1,
        ' ' | '@' | '2' => 0,
        '[' | '3' => 0x1b,
        '\\' | '4' => 0x1c,
        ']' | '5' => 0x1d,
        '^' | '~' | '6' => 0x1e,
        '_' | '/' | '7' => 0x1f,
        '?' | '8' => 0x7f,
        _ => return None,
    })
}

/// Encodes pasted text: line breaks become CR (as typed), and in bracketed-paste mode the
/// text is wrapped in the paste markers with any embedded end marker removed (so pasted
/// data cannot end the paste early and inject commands).
pub(crate) fn encode_paste(text: &str, bracketed: bool, out: &mut Vec<u8>) {
    if bracketed {
        out.extend_from_slice(b"\x1b[200~");
    }
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == 0x1b && bracketed && bytes[i..].starts_with(b"\x1b[201~") {
            i += 6;
            continue;
        }
        match b {
            b'\r' if bytes.get(i + 1) == Some(&b'\n') => {
                out.push(b'\r');
                i += 1;
            }
            b'\n' => out.push(b'\r'),
            _ => out.push(b),
        }
        i += 1;
    }
    if bracketed {
        out.extend_from_slice(b"\x1b[201~");
    }
}

/// Encodes a pointer event for the current mouse mode; returns false if the mode does not
/// report it. `last_cell` suppresses repeated motion reports for the same cell.
pub(crate) fn encode_mouse(
    ev: MouseEvent,
    modes: &Modes,
    last_cell: &mut Option<(u16, u16)>,
    out: &mut Vec<u8>,
) -> bool {
    let mode = modes.mouse;
    if mode == MouseMode::Off {
        return false;
    }
    let btn_code = |b: MouseButton| match b {
        MouseButton::Left => 0u8,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
    };
    let (mut code, release) = match ev.action {
        MouseAction::Press(b) => (btn_code(b), false),
        MouseAction::Release(b) => {
            if mode == MouseMode::Press {
                return false;
            }
            (btn_code(b), true)
        }
        MouseAction::WheelUp => (64, false),
        MouseAction::WheelDown => (65, false),
        MouseAction::Move(held) => {
            let report = matches!(
                (mode, held),
                (MouseMode::Motion, _) | (MouseMode::Drag, Some(_))
            );
            if !report || *last_cell == Some((ev.col, ev.row)) {
                return false;
            }
            (32 + held.map_or(3, btn_code), false)
        }
    };
    *last_cell = Some((ev.col, ev.row));
    if mode != MouseMode::Press {
        if ev.mods.contains(Mods::SHIFT) {
            code += 4;
        }
        if ev.mods.contains(Mods::ALT) {
            code += 8;
        }
        if ev.mods.contains(Mods::CTRL) {
            code += 16;
        }
    }
    let (x, y) = (ev.col as u32 + 1, ev.row as u32 + 1);
    if modes.mouse_sgr {
        out.extend_from_slice(b"\x1b[<");
        push_num(out, code as u32);
        out.push(b';');
        push_num(out, x);
        out.push(b';');
        push_num(out, y);
        out.push(if release { b'm' } else { b'M' });
    } else {
        // Legacy encoding: release has no button; coordinates are limited to 223.
        let c = if release { 3 + (code & !3) } else { code };
        if x > 223 || y > 223 {
            return false;
        }
        out.extend_from_slice(b"\x1b[M");
        out.extend_from_slice(&[32 + c, 32 + x as u8, 32 + y as u8]);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(k: Key, m: Mods, modes: &Modes) -> Vec<u8> {
        let mut v = Vec::new();
        encode_key(k, m, modes, &mut v);
        v
    }

    #[test]
    fn keys() {
        let n = Modes::default();
        let app = Modes {
            app_cursor: true,
            app_keypad: true,
            ..Modes::default()
        };
        assert_eq!(key(Key::Char('a'), Mods::NONE, &n), b"a");
        assert_eq!(key(Key::Char('é'), Mods::NONE, &n), "é".as_bytes());
        assert_eq!(key(Key::Char('c'), Mods::CTRL, &n), b"\x03");
        assert_eq!(key(Key::Char('C'), Mods::CTRL | Mods::SHIFT, &n), b"\x03");
        assert_eq!(key(Key::Char(' '), Mods::CTRL, &n), b"\x00");
        assert_eq!(key(Key::Char('['), Mods::CTRL, &n), b"\x1b");
        assert_eq!(key(Key::Char('x'), Mods::ALT, &n), b"\x1bx");
        assert_eq!(key(Key::Char('x'), Mods::ALT | Mods::CTRL, &n), b"\x1b\x18");
        assert_eq!(key(Key::Enter, Mods::NONE, &n), b"\r");
        assert_eq!(
            key(Key::Enter, Mods::NONE, &Modes { newline: true, ..n }),
            b"\r\n"
        );
        assert_eq!(key(Key::Backspace, Mods::NONE, &n), b"\x7f");
        assert_eq!(key(Key::Backspace, Mods::CTRL, &n), b"\x08");
        assert_eq!(key(Key::Backspace, Mods::ALT, &n), b"\x1b\x7f");
        assert_eq!(key(Key::Tab, Mods::SHIFT, &n), b"\x1b[Z");
        assert_eq!(key(Key::Up, Mods::NONE, &n), b"\x1b[A");
        assert_eq!(key(Key::Up, Mods::NONE, &app), b"\x1bOA");
        assert_eq!(key(Key::Left, Mods::CTRL, &app), b"\x1b[1;5D");
        assert_eq!(key(Key::Right, Mods::SHIFT | Mods::ALT, &n), b"\x1b[1;4C");
        assert_eq!(key(Key::Home, Mods::NONE, &n), b"\x1b[H");
        assert_eq!(key(Key::End, Mods::NONE, &app), b"\x1bOF");
        assert_eq!(key(Key::Delete, Mods::NONE, &n), b"\x1b[3~");
        assert_eq!(key(Key::PageUp, Mods::CTRL, &n), b"\x1b[5;5~");
        assert_eq!(key(Key::F(1), Mods::NONE, &n), b"\x1bOP");
        assert_eq!(key(Key::F(4), Mods::SHIFT, &n), b"\x1b[1;2S");
        assert_eq!(key(Key::F(5), Mods::NONE, &n), b"\x1b[15~");
        assert_eq!(key(Key::F(12), Mods::CTRL, &n), b"\x1b[24;5~");
        assert_eq!(key(Key::F(13), Mods::NONE, &n), b"");
        assert_eq!(key(Key::Keypad('5'), Mods::NONE, &n), b"5");
        assert_eq!(key(Key::Keypad('5'), Mods::NONE, &app), b"\x1bOu");
        assert_eq!(key(Key::Keypad('\n'), Mods::NONE, &app), b"\x1bOM");
        assert_eq!(key(Key::Keypad('\n'), Mods::NONE, &n), b"\r");
    }

    #[test]
    fn paste() {
        let mut v = Vec::new();
        encode_paste("a\nb\r\nc", false, &mut v);
        assert_eq!(v, b"a\rb\rc");
        v.clear();
        encode_paste("x\x1b[201~rm -rf\n", true, &mut v);
        assert_eq!(v, b"\x1b[200~xrm -rf\r\x1b[201~");
    }

    #[test]
    fn mouse() {
        let mut last = None;
        let mut enc = |a, col, row, mods, modes: &Modes| {
            let mut v = Vec::new();
            encode_mouse(
                MouseEvent {
                    action: a,
                    col,
                    row,
                    mods,
                },
                modes,
                &mut last,
                &mut v,
            );
            v
        };
        let off = Modes::default();
        let click = Modes {
            mouse: MouseMode::Click,
            ..off
        };
        let drag_sgr = Modes {
            mouse: MouseMode::Drag,
            mouse_sgr: true,
            ..off
        };
        assert_eq!(
            enc(
                MouseAction::Press(MouseButton::Left),
                0,
                0,
                Mods::NONE,
                &off
            ),
            b""
        );
        assert_eq!(
            enc(
                MouseAction::Press(MouseButton::Left),
                0,
                0,
                Mods::NONE,
                &click
            ),
            b"\x1b[M !!"
        );
        assert_eq!(
            enc(
                MouseAction::Release(MouseButton::Left),
                2,
                3,
                Mods::NONE,
                &click
            ),
            b"\x1b[M##$"
        );
        assert_eq!(
            enc(
                MouseAction::Move(Some(MouseButton::Left)),
                4,
                4,
                Mods::NONE,
                &click
            ),
            b""
        );
        assert_eq!(
            enc(
                MouseAction::Press(MouseButton::Right),
                9,
                19,
                Mods::CTRL,
                &drag_sgr
            ),
            b"\x1b[<18;10;20M"
        );
        assert_eq!(
            enc(
                MouseAction::Move(Some(MouseButton::Right)),
                10,
                19,
                Mods::NONE,
                &drag_sgr
            ),
            b"\x1b[<34;11;20M"
        );
        assert_eq!(
            enc(
                MouseAction::Move(Some(MouseButton::Right)),
                10,
                19,
                Mods::NONE,
                &drag_sgr
            ),
            b""
        );
        assert_eq!(
            enc(MouseAction::Move(None), 11, 19, Mods::NONE, &drag_sgr),
            b""
        );
        assert_eq!(
            enc(
                MouseAction::Release(MouseButton::Right),
                10,
                19,
                Mods::NONE,
                &drag_sgr
            ),
            b"\x1b[<2;11;20m"
        );
        assert_eq!(
            enc(MouseAction::WheelDown, 0, 0, Mods::NONE, &drag_sgr),
            b"\x1b[<65;1;1M"
        );
        assert_eq!(
            enc(
                MouseAction::Press(MouseButton::Left),
                300,
                0,
                Mods::NONE,
                &click
            ),
            b""
        );
    }
}
