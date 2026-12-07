//! Keyboard: evdev key codes → logical keys + text, through data-driven layouts.
//!
//! A [`Layout`] is a table of up to four characters per key (base, Shift, AltGr,
//! Shift+AltGr). [`Keyboard`] tracks modifiers, Caps Lock, a pending dead key and auto-repeat
//! (time-driven: the host asks [`Keyboard::next_repeat`] and calls [`Keyboard::repeat`]).
//! Shipped layouts: [`Layout::Us`] (ANSI QWERTY) and [`Layout::Fr`] (AZERTY with dead `^`/`¨`).

use vibe_proto::{Key, KeyState, Modifiers};

/// Linux evdev key codes used by the compositor (the values virtio-input reports).
#[allow(missing_docs)]
pub mod evdev {
    pub const KEY_ESC: u16 = 1;
    pub const KEY_1: u16 = 2;
    pub const KEY_0: u16 = 11;
    pub const KEY_BACKSPACE: u16 = 14;
    pub const KEY_TAB: u16 = 15;
    pub const KEY_Q: u16 = 16;
    pub const KEY_ENTER: u16 = 28;
    pub const KEY_LEFTCTRL: u16 = 29;
    pub const KEY_A: u16 = 30;
    pub const KEY_LEFTSHIFT: u16 = 42;
    pub const KEY_Z: u16 = 44;
    pub const KEY_RIGHTSHIFT: u16 = 54;
    pub const KEY_KPASTERISK: u16 = 55;
    pub const KEY_LEFTALT: u16 = 56;
    pub const KEY_SPACE: u16 = 57;
    pub const KEY_CAPSLOCK: u16 = 58;
    pub const KEY_F1: u16 = 59;
    pub const KEY_F4: u16 = 62;
    pub const KEY_F10: u16 = 68;
    pub const KEY_NUMLOCK: u16 = 69;
    pub const KEY_KP7: u16 = 71;
    pub const KEY_KPDOT: u16 = 83;
    pub const KEY_102ND: u16 = 86;
    pub const KEY_F11: u16 = 87;
    pub const KEY_F12: u16 = 88;
    pub const KEY_KPENTER: u16 = 96;
    pub const KEY_RIGHTCTRL: u16 = 97;
    pub const KEY_KPSLASH: u16 = 98;
    pub const KEY_SYSRQ: u16 = 99;
    pub const KEY_RIGHTALT: u16 = 100;
    pub const KEY_HOME: u16 = 102;
    pub const KEY_UP: u16 = 103;
    pub const KEY_PAGEUP: u16 = 104;
    pub const KEY_LEFT: u16 = 105;
    pub const KEY_RIGHT: u16 = 106;
    pub const KEY_END: u16 = 107;
    pub const KEY_DOWN: u16 = 108;
    pub const KEY_PAGEDOWN: u16 = 109;
    pub const KEY_INSERT: u16 = 110;
    pub const KEY_DELETE: u16 = 111;
    pub const KEY_MUTE: u16 = 113;
    pub const KEY_VOLUMEDOWN: u16 = 114;
    pub const KEY_VOLUMEUP: u16 = 115;
    pub const KEY_PAUSE: u16 = 119;
    pub const KEY_LEFTMETA: u16 = 125;
    pub const KEY_RIGHTMETA: u16 = 126;
    pub const KEY_COMPOSE: u16 = 127;
    pub const BTN_LEFT: u16 = 0x110;
    pub const BTN_RIGHT: u16 = 0x111;
    pub const BTN_MIDDLE: u16 = 0x112;
    pub const BTN_SIDE: u16 = 0x113;
    pub const BTN_EXTRA: u16 = 0x114;
}

use evdev::*;

/// Dead-key markers stored in layout tables (Private Use Area code points).
const DEAD_CIRC: char = '\u{F000}';
const DEAD_DIAER: char = '\u{F001}';
const DEAD_GRAVE: char = '\u{F002}';
const DEAD_TILDE: char = '\u{F003}';

fn is_dead(c: char) -> bool {
    ('\u{F000}'..='\u{F003}').contains(&c)
}

/// The visible accent a dead key produces on its own (dead key + space, or twice).
fn spacing(dead: char) -> char {
    match dead {
        DEAD_CIRC => '^',
        DEAD_DIAER => '¨',
        DEAD_GRAVE => '`',
        _ => '~',
    }
}

fn compose(dead: char, c: char) -> Option<char> {
    const CIRC: [(char, char); 10] =
        [('a', 'â'), ('e', 'ê'), ('i', 'î'), ('o', 'ô'), ('u', 'û'), ('A', 'Â'), ('E', 'Ê'), ('I', 'Î'), ('O', 'Ô'), ('U', 'Û')];
    const DIAER: [(char, char); 11] = [
        ('a', 'ä'),
        ('e', 'ë'),
        ('i', 'ï'),
        ('o', 'ö'),
        ('u', 'ü'),
        ('y', 'ÿ'),
        ('A', 'Ä'),
        ('E', 'Ë'),
        ('I', 'Ï'),
        ('O', 'Ö'),
        ('U', 'Ü'),
    ];
    const GRAVE: [(char, char); 10] =
        [('a', 'à'), ('e', 'è'), ('i', 'ì'), ('o', 'ò'), ('u', 'ù'), ('A', 'À'), ('E', 'È'), ('I', 'Ì'), ('O', 'Ò'), ('U', 'Ù')];
    const TILDE: [(char, char); 6] = [('a', 'ã'), ('n', 'ñ'), ('o', 'õ'), ('A', 'Ã'), ('N', 'Ñ'), ('O', 'Õ')];
    let t: &[(char, char)] = match dead {
        DEAD_CIRC => &CIRC,
        DEAD_DIAER => &DIAER,
        DEAD_GRAVE => &GRAVE,
        DEAD_TILDE => &TILDE,
        _ => return None,
    };
    t.iter().find(|(b, _)| *b == c).map(|(_, r)| *r)
}

/// One key's characters: `[base, shift, altgr, shift+altgr]` (`'\0'` = nothing).
type Levels = [char; 4];

const fn l2(a: char, b: char) -> Levels {
    [a, b, '\0', '\0']
}
const fn l3(a: char, b: char, c: char) -> Levels {
    [a, b, c, '\0']
}

/// Keys common to every layout: space and the keypad (Num Lock is assumed on).
static COMMON: &[(u16, Levels)] = &[
    (KEY_SPACE, l2(' ', ' ')),
    (KEY_KPASTERISK, l2('*', '*')),
    (KEY_KPSLASH, l2('/', '/')),
    (74, l2('-', '-')),
    (78, l2('+', '+')),
    (71, l2('7', '7')),
    (72, l2('8', '8')),
    (73, l2('9', '9')),
    (75, l2('4', '4')),
    (76, l2('5', '5')),
    (77, l2('6', '6')),
    (79, l2('1', '1')),
    (80, l2('2', '2')),
    (81, l2('3', '3')),
    (82, l2('0', '0')),
    (KEY_KPDOT, l2('.', '.')),
];

static US: &[(u16, Levels)] = &[
    (2, l2('1', '!')),
    (3, l2('2', '@')),
    (4, l2('3', '#')),
    (5, l2('4', '$')),
    (6, l2('5', '%')),
    (7, l2('6', '^')),
    (8, l2('7', '&')),
    (9, l2('8', '*')),
    (10, l2('9', '(')),
    (11, l2('0', ')')),
    (12, l2('-', '_')),
    (13, l2('=', '+')),
    (16, l2('q', 'Q')),
    (17, l2('w', 'W')),
    (18, l2('e', 'E')),
    (19, l2('r', 'R')),
    (20, l2('t', 'T')),
    (21, l2('y', 'Y')),
    (22, l2('u', 'U')),
    (23, l2('i', 'I')),
    (24, l2('o', 'O')),
    (25, l2('p', 'P')),
    (26, l2('[', '{')),
    (27, l2(']', '}')),
    (30, l2('a', 'A')),
    (31, l2('s', 'S')),
    (32, l2('d', 'D')),
    (33, l2('f', 'F')),
    (34, l2('g', 'G')),
    (35, l2('h', 'H')),
    (36, l2('j', 'J')),
    (37, l2('k', 'K')),
    (38, l2('l', 'L')),
    (39, l2(';', ':')),
    (40, l2('\'', '"')),
    (41, l2('`', '~')),
    (43, l2('\\', '|')),
    (44, l2('z', 'Z')),
    (45, l2('x', 'X')),
    (46, l2('c', 'C')),
    (47, l2('v', 'V')),
    (48, l2('b', 'B')),
    (49, l2('n', 'N')),
    (50, l2('m', 'M')),
    (51, l2(',', '<')),
    (52, l2('.', '>')),
    (53, l2('/', '?')),
    (KEY_102ND, l2('\\', '|')),
];

static FR: &[(u16, Levels)] = &[
    (41, l2('²', '\0')),
    (2, l2('&', '1')),
    (3, l3('é', '2', DEAD_TILDE)),
    (4, l3('"', '3', '#')),
    (5, l3('\'', '4', '{')),
    (6, l3('(', '5', '[')),
    (7, l3('-', '6', '|')),
    (8, l3('è', '7', DEAD_GRAVE)),
    (9, l3('_', '8', '\\')),
    (10, l3('ç', '9', '^')),
    (11, l3('à', '0', '@')),
    (12, l3(')', '°', ']')),
    (13, l3('=', '+', '}')),
    (16, l2('a', 'A')),
    (17, l2('z', 'Z')),
    (18, l3('e', 'E', '€')),
    (19, l2('r', 'R')),
    (20, l2('t', 'T')),
    (21, l2('y', 'Y')),
    (22, l2('u', 'U')),
    (23, l2('i', 'I')),
    (24, l2('o', 'O')),
    (25, l2('p', 'P')),
    (26, l2(DEAD_CIRC, DEAD_DIAER)),
    (27, l3('$', '£', '¤')),
    (30, l2('q', 'Q')),
    (31, l2('s', 'S')),
    (32, l2('d', 'D')),
    (33, l2('f', 'F')),
    (34, l2('g', 'G')),
    (35, l2('h', 'H')),
    (36, l2('j', 'J')),
    (37, l2('k', 'K')),
    (38, l2('l', 'L')),
    (39, l2('m', 'M')),
    (40, l2('ù', '%')),
    (43, l2('*', 'µ')),
    (KEY_102ND, l2('<', '>')),
    (44, l2('w', 'W')),
    (45, l2('x', 'X')),
    (46, l2('c', 'C')),
    (47, l2('v', 'V')),
    (48, l2('b', 'B')),
    (49, l2('n', 'N')),
    (50, l2(',', '?')),
    (51, l2(';', '.')),
    (52, l2(':', '/')),
    (53, l3('!', '§', '\0')),
];

/// A keyboard layout.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Layout {
    /// US English, ANSI QWERTY. Right Alt is a plain Alt.
    #[default]
    Us,
    /// French AZERTY. Right Alt is AltGr; dead circumflex/diaeresis on the key right of P.
    Fr,
}

impl Layout {
    /// Every shipped layout.
    pub const ALL: [Layout; 2] = [Layout::Us, Layout::Fr];

    /// Short label for the panel ("US", "FR").
    pub fn short_name(self) -> &'static str {
        match self {
            Layout::Us => "US",
            Layout::Fr => "FR",
        }
    }

    /// Lower-case identifier used in settings and the preferences file (`"us"`, `"fr"`).
    pub fn code(self) -> &'static str {
        match self {
            Layout::Us => "us",
            Layout::Fr => "fr",
        }
    }

    /// The layout with this [`Layout::code`] (case-insensitive; `qwerty` / `azerty` too).
    pub fn from_code(s: &str) -> Option<Layout> {
        let s = s.trim();
        if s.eq_ignore_ascii_case("us") || s.eq_ignore_ascii_case("qwerty") {
            Some(Layout::Us)
        } else if s.eq_ignore_ascii_case("fr") || s.eq_ignore_ascii_case("azerty") {
            Some(Layout::Fr)
        } else {
            None
        }
    }

    /// Human-readable name.
    pub fn name(self) -> &'static str {
        match self {
            Layout::Us => "English (US)",
            Layout::Fr => "Français (AZERTY)",
        }
    }

    fn table(self) -> &'static [(u16, Levels)] {
        match self {
            Layout::Us => US,
            Layout::Fr => FR,
        }
    }

    fn has_altgr(self) -> bool {
        self == Layout::Fr
    }

    fn levels(self, code: u16) -> Option<Levels> {
        self.table().iter().chain(COMMON).find(|(c, _)| *c == code).map(|(_, l)| *l)
    }

    /// The next layout in [`Layout::ALL`] (cycling).
    pub fn next(self) -> Layout {
        match self {
            Layout::Us => Layout::Fr,
            Layout::Fr => Layout::Us,
        }
    }
}

/// A translated key event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyEvent {
    /// The evdev code.
    pub code: u16,
    /// Logical key.
    pub key: Key,
    /// Modifiers after this event.
    pub mods: Modifiers,
    /// Pressed / repeat / released.
    pub state: KeyState,
    /// Produced text, if any.
    pub text: Option<char>,
}

const M_SHIFT_L: u16 = 1;
const M_SHIFT_R: u16 = 2;
const M_CTRL_L: u16 = 4;
const M_CTRL_R: u16 = 8;
const M_ALT: u16 = 16;
const M_ALTGR: u16 = 32;
const M_LOGO_L: u16 = 64;
const M_LOGO_R: u16 = 128;

#[derive(Clone, Copy, Debug)]
struct Repeat {
    ev: KeyEvent,
    next: u64,
}

/// Keyboard state: layout, held modifiers, Caps Lock, pending dead key and auto-repeat.
#[derive(Clone, Debug)]
pub struct Keyboard {
    layout: Layout,
    held: u16,
    caps: bool,
    dead: Option<char>,
    repeat: Option<Repeat>,
    /// Bit set of keys currently down (evdev codes < 256).
    down: [u64; 4],
    /// Delay before auto-repeat starts, in ms.
    pub repeat_delay: u16,
    /// Interval between repeats, in ms (0 disables repeat).
    pub repeat_interval: u16,
}

impl Keyboard {
    /// A keyboard using `layout`, repeat after 500 ms at 30 Hz.
    pub fn new(layout: Layout) -> Keyboard {
        Keyboard { layout, held: 0, caps: false, dead: None, repeat: None, down: [0; 4], repeat_delay: 500, repeat_interval: 33 }
    }

    /// The active layout.
    pub fn layout(&self) -> Layout {
        self.layout
    }

    /// Switches layout (drops a pending dead key).
    pub fn set_layout(&mut self, l: Layout) {
        self.layout = l;
        self.dead = None;
    }

    /// Current modifiers.
    pub fn mods(&self) -> Modifiers {
        let mut m = 0;
        if self.held & (M_SHIFT_L | M_SHIFT_R) != 0 {
            m |= Modifiers::SHIFT;
        }
        if self.held & (M_CTRL_L | M_CTRL_R) != 0 {
            m |= Modifiers::CTRL;
        }
        if self.held & M_ALT != 0 {
            m |= Modifiers::ALT;
        }
        if self.held & M_ALTGR != 0 {
            m |= Modifiers::ALTGR;
        }
        if self.held & (M_LOGO_L | M_LOGO_R) != 0 {
            m |= Modifiers::LOGO;
        }
        if self.caps {
            m |= Modifiers::CAPS_LOCK;
        }
        Modifiers(m)
    }

    /// True if the key `code` is currently held.
    pub fn is_down(&self, code: u16) -> bool {
        code < 256 && self.down[code as usize / 64] & (1 << (code % 64)) != 0
    }

    fn set_down(&mut self, code: u16, on: bool) {
        if code < 256 {
            let bit = 1u64 << (code % 64);
            if on {
                self.down[code as usize / 64] |= bit;
            } else {
                self.down[code as usize / 64] &= !bit;
            }
        }
    }

    fn modifier_bit(&self, code: u16) -> Option<u16> {
        Some(match code {
            KEY_LEFTSHIFT => M_SHIFT_L,
            KEY_RIGHTSHIFT => M_SHIFT_R,
            KEY_LEFTCTRL => M_CTRL_L,
            KEY_RIGHTCTRL => M_CTRL_R,
            KEY_LEFTALT => M_ALT,
            KEY_RIGHTALT if self.layout.has_altgr() => M_ALTGR,
            KEY_RIGHTALT => M_ALT,
            KEY_LEFTMETA => M_LOGO_L,
            KEY_RIGHTMETA => M_LOGO_R,
            _ => return None,
        })
    }

    /// The logical key of `code` on the active layout.
    pub fn logical(&self, code: u16) -> Key {
        match code {
            KEY_ESC => Key::Escape,
            KEY_BACKSPACE => Key::Backspace,
            KEY_TAB => Key::Tab,
            KEY_ENTER | KEY_KPENTER => Key::Enter,
            KEY_LEFTSHIFT | KEY_RIGHTSHIFT => Key::Shift,
            KEY_LEFTCTRL | KEY_RIGHTCTRL => Key::Ctrl,
            KEY_LEFTALT => Key::Alt,
            KEY_RIGHTALT => {
                if self.layout.has_altgr() {
                    Key::AltGr
                } else {
                    Key::Alt
                }
            }
            KEY_LEFTMETA | KEY_RIGHTMETA => Key::Logo,
            KEY_CAPSLOCK => Key::CapsLock,
            KEY_F1..=KEY_F10 => Key::F((code - KEY_F1 + 1) as u8),
            KEY_F11 => Key::F(11),
            KEY_F12 => Key::F(12),
            KEY_HOME => Key::Home,
            KEY_UP => Key::Up,
            KEY_PAGEUP => Key::PageUp,
            KEY_LEFT => Key::Left,
            KEY_RIGHT => Key::Right,
            KEY_END => Key::End,
            KEY_DOWN => Key::Down,
            KEY_PAGEDOWN => Key::PageDown,
            KEY_INSERT => Key::Insert,
            KEY_DELETE => Key::Delete,
            KEY_MUTE => Key::Mute,
            KEY_VOLUMEDOWN => Key::VolumeDown,
            KEY_VOLUMEUP => Key::VolumeUp,
            KEY_PAUSE => Key::Pause,
            KEY_SYSRQ => Key::PrintScreen,
            KEY_COMPOSE => Key::Menu,
            _ => match self.layout.levels(code) {
                Some(l) if is_dead(l[0]) => Key::Char(spacing(l[0])),
                Some(l) if l[0] != '\0' => Key::Char(l[0]),
                _ => Key::Unknown(code),
            },
        }
    }

    /// Text for a printable key with the current modifiers; updates the dead-key state.
    fn text(&mut self, code: u16) -> Option<char> {
        let levels = self.layout.levels(code)?;
        let altgr = self.held & M_ALTGR != 0;
        let blocked = self.held & (M_CTRL_L | M_CTRL_R | M_ALT | M_LOGO_L | M_LOGO_R) != 0;
        if blocked {
            return None;
        }
        let shift = self.held & (M_SHIFT_L | M_SHIFT_R) != 0;
        let caps = self.caps && !altgr && levels[0].is_alphabetic();
        let mut c = if caps {
            // Caps Lock upper-cases letters (accented ones too, like xkb), Shift undoes it.
            let mut up = levels[0].to_uppercase();
            match (shift, up.next(), up.next()) {
                (false, Some(u), None) => u,
                _ => levels[0],
            }
        } else {
            levels[shift as usize + 2 * altgr as usize]
        };
        if c == '\0' && altgr {
            return None;
        }
        if c == '\0' {
            c = levels[0];
        }
        if is_dead(c) {
            return match self.dead.take() {
                Some(d) if d == c => Some(spacing(c)),
                _ => {
                    self.dead = Some(c);
                    None
                }
            };
        }
        match self.dead.take() {
            Some(d) if c == ' ' => Some(spacing(d)),
            // An accent that does not combine is dropped (like xkb): the base character wins.
            Some(d) => Some(compose(d, c).unwrap_or(c)),
            None => Some(c),
        }
    }

    /// Processes an evdev key event. Returns the translated event (also for modifiers, so
    /// clients can track them). Releases of keys that are not down are ignored (`None`).
    pub fn key(&mut self, code: u16, pressed: bool, now: u64) -> Option<KeyEvent> {
        if pressed {
            // A press of a key already down (host-side repeat) is ignored: repeat is ours.
            if self.is_down(code) {
                return None;
            }
            self.set_down(code, true);
        } else {
            if !self.is_down(code) {
                return None;
            }
            self.set_down(code, false);
        }
        let key = self.logical(code);
        let modbit = self.modifier_bit(code);
        if let Some(bit) = modbit {
            if pressed {
                self.held |= bit;
            } else {
                self.held &= !bit;
            }
        }
        if code == KEY_CAPSLOCK && pressed {
            self.caps = !self.caps;
        }
        let text = if pressed && modbit.is_none() { self.text(code) } else { None };
        let ev = KeyEvent {
            code,
            key,
            mods: self.mods(),
            state: if pressed { KeyState::Pressed } else { KeyState::Released },
            text,
        };
        if pressed {
            let repeats = modbit.is_none() && !matches!(key, Key::CapsLock | Key::Logo) && self.repeat_interval > 0;
            if repeats {
                // Dead keys do not repeat their (absent) text; the key itself still repeats.
                self.repeat = Some(Repeat {
                    ev: KeyEvent { state: KeyState::Repeat, ..ev },
                    next: now + self.repeat_delay as u64,
                });
            }
        } else if self.repeat.is_some_and(|r| r.ev.code == code) {
            self.repeat = None;
        }
        Some(ev)
    }

    /// When the next auto-repeat is due (absolute ms), if a key is repeating.
    pub fn next_repeat(&self) -> Option<u64> {
        self.repeat.map(|r| r.next)
    }

    /// The repeat event due at `now`, if any (schedules the following one). Repeats carry
    /// the modifiers held now, but the text computed at press time.
    pub fn repeat(&mut self, now: u64) -> Option<KeyEvent> {
        let mods = self.mods();
        let r = self.repeat.as_mut()?;
        if now < r.next {
            return None;
        }
        // Catch up without bursting: one event per call, next one an interval later.
        r.next = now + r_interval(self.repeat_interval);
        let mut ev = r.ev;
        ev.mods = mods;
        Some(ev)
    }

    /// Stops the current auto-repeat (e.g. on focus change).
    pub fn cancel_repeat(&mut self) {
        self.repeat = None;
    }

    /// Forgets every held key (e.g. when the input device was reset).
    pub fn reset(&mut self) {
        self.held = 0;
        self.down = [0; 4];
        self.repeat = None;
        self.dead = None;
    }
}

fn r_interval(i: u16) -> u64 {
    (i as u64).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn type_keys(kb: &mut Keyboard, seq: &[(u16, bool)]) -> alloc::string::String {
        let mut s = alloc::string::String::new();
        for &(c, p) in seq {
            if let Some(e) = kb.key(c, p, 0)
                && let Some(t) = e.text {
                    s.push(t);
                }
        }
        s
    }

    fn tap(c: u16) -> [(u16, bool); 2] {
        [(c, true), (c, false)]
    }

    #[test]
    fn us_basic_shift_caps() {
        let mut kb = Keyboard::new(Layout::Us);
        let mut seq = alloc::vec::Vec::new();
        seq.extend(tap(35)); // h
        seq.push((KEY_LEFTSHIFT, true));
        seq.extend(tap(18)); // E
        seq.extend(tap(2)); // !
        seq.push((KEY_LEFTSHIFT, false));
        seq.extend(tap(KEY_CAPSLOCK));
        seq.extend(tap(38)); // L
        seq.extend(tap(3)); // 2 (caps does not affect digits)
        seq.push((KEY_RIGHTSHIFT, true));
        seq.extend(tap(38)); // l (shift cancels caps)
        seq.push((KEY_RIGHTSHIFT, false));
        seq.extend(tap(KEY_CAPSLOCK));
        seq.extend(tap(KEY_SPACE));
        seq.extend(tap(53)); // /
        assert_eq!(type_keys(&mut kb, &seq), "hE!L2l /");
    }

    /// The '-' key reports '-', never the '~' of its neighbour (code 41): the reported OSK
    /// bug by name, on the physical path too.
    #[test]
    fn dash_types_a_dash() {
        let mut kb = Keyboard::new(Layout::Us);
        assert_eq!(kb.logical(12), Key::Char('-'));
        assert_eq!(type_keys(&mut kb, &tap(12)), "-");
        // Shift gives its own upper level, and the tilde stays on its own key.
        kb.key(KEY_LEFTSHIFT, true, 0);
        assert_eq!(type_keys(&mut kb, &[(12, true)]), "_");
        kb.key(KEY_LEFTSHIFT, false, 0);
        assert_eq!(type_keys(&mut kb, &tap(41)), "`");
        kb.key(KEY_LEFTSHIFT, true, 0);
        assert_eq!(type_keys(&mut kb, &[(41, true)]), "~");
        // The keypad's '-' too.
        assert_eq!(type_keys(&mut kb, &tap(74)), "-");
    }

    #[test]
    fn ctrl_gives_key_without_text() {
        let mut kb = Keyboard::new(Layout::Us);
        kb.key(KEY_LEFTCTRL, true, 0);
        let e = kb.key(46, true, 0).unwrap();
        assert_eq!(e.key, Key::Char('c'));
        assert_eq!(e.text, None);
        assert!(e.mods.has(Modifiers::CTRL));
        // Right Alt is Alt on US: no text either.
        kb.key(KEY_LEFTCTRL, false, 0);
        kb.key(KEY_RIGHTALT, true, 0);
        let e = kb.key(30, true, 0).unwrap();
        assert!(e.mods.has(Modifiers::ALT) && e.text.is_none());
    }

    #[test]
    fn fr_azerty_levels() {
        let mut kb = Keyboard::new(Layout::Fr);
        // AZERTY: the key at QWERTY 'q' position (16) is 'a'; Ctrl+A shortcut is Char('a').
        let e = kb.key(16, true, 0).unwrap();
        assert_eq!((e.key, e.text), (Key::Char('a'), Some('a')));
        kb.key(16, false, 0);
        let mut seq = alloc::vec::Vec::new();
        seq.extend(tap(3)); // é
        seq.extend(tap(8)); // è
        seq.extend(tap(10)); // ç
        seq.extend(tap(11)); // à
        seq.extend(tap(40)); // ù
        seq.push((KEY_LEFTSHIFT, true));
        seq.extend(tap(2)); // 1
        seq.extend(tap(12)); // °
        seq.extend(tap(50)); // ?
        seq.push((KEY_LEFTSHIFT, false));
        seq.push((KEY_RIGHTALT, true));
        seq.extend(tap(11)); // @
        seq.extend(tap(18)); // €
        seq.extend(tap(5)); // {
        seq.push((KEY_RIGHTALT, false));
        seq.extend(tap(39)); // m
        seq.extend(tap(KEY_102ND)); // <
        assert_eq!(type_keys(&mut kb, &seq), "éèçàù1°?@€{m<");
        // Caps Lock upper-cases accented letters, not punctuation.
        let mut seq = alloc::vec::Vec::new();
        seq.extend(tap(KEY_CAPSLOCK));
        seq.extend(tap(3));
        seq.extend(tap(16));
        seq.extend(tap(5));
        assert_eq!(type_keys(&mut kb, &seq), "ÉA'");
        assert!(kb.mods().has(Modifiers::CAPS_LOCK));
    }

    #[test]
    fn fr_dead_keys() {
        let mut kb = Keyboard::new(Layout::Fr);
        let mut seq = alloc::vec::Vec::new();
        seq.extend(tap(26)); // dead ^
        seq.extend(tap(18)); // ê
        seq.push((KEY_LEFTSHIFT, true));
        seq.extend(tap(26)); // dead ¨
        seq.push((KEY_LEFTSHIFT, false));
        seq.extend(tap(23)); // ï
        seq.extend(tap(26));
        seq.extend(tap(KEY_SPACE)); // ^
        seq.extend(tap(26));
        seq.extend(tap(26)); // ^ (twice)
        seq.extend(tap(26));
        seq.extend(tap(45)); // x (accent dropped)
        seq.push((KEY_RIGHTALT, true));
        seq.extend(tap(3)); // dead ~
        seq.push((KEY_RIGHTALT, false));
        seq.extend(tap(49)); // ñ
        assert_eq!(type_keys(&mut kb, &seq), "êï^^xñ");
        assert_eq!(kb.logical(26), Key::Char('^'));
    }

    #[test]
    fn repeat_timing() {
        let mut kb = Keyboard::new(Layout::Us);
        assert_eq!(kb.next_repeat(), None);
        kb.key(30, true, 1000);
        assert_eq!(kb.next_repeat(), Some(1500));
        assert_eq!(kb.repeat(1499), None);
        let r = kb.repeat(1500).unwrap();
        assert_eq!((r.state, r.text), (KeyState::Repeat, Some('a')));
        assert_eq!(kb.next_repeat(), Some(1533));
        // A late tick produces one event and reschedules from now (no burst).
        assert!(kb.repeat(1700).is_some());
        assert_eq!(kb.repeat(1700), None);
        assert_eq!(kb.next_repeat(), Some(1733));
        // Modifiers do not stop repeat of the key, but do not repeat themselves.
        kb.key(KEY_LEFTSHIFT, true, 1710);
        assert_eq!(kb.next_repeat(), Some(1733));
        kb.key(30, false, 1720);
        assert_eq!(kb.next_repeat(), None);
        kb.key(KEY_LEFTSHIFT, false, 1730);
        // Releasing another key keeps the current repeat.
        kb.key(31, true, 2000);
        kb.key(32, true, 2010);
        kb.key(31, false, 2020);
        assert_eq!(kb.next_repeat(), Some(2510));
        // Double press without release is ignored; release of an unknown key too.
        assert!(kb.key(32, true, 2030).is_none());
        assert!(kb.key(99, false, 2030).is_none());
        // Logical keys for non-printing keys.
        assert_eq!(kb.logical(KEY_F11), Key::F(11));
        assert_eq!(kb.logical(KEY_KPENTER), Key::Enter);
        assert_eq!(kb.logical(250), Key::Unknown(250));
        assert!(kb.key(1000, true, 0).is_some()); // out-of-range codes never panic
    }
}
