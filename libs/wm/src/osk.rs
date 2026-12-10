//! Built-in On-Screen Touch Keyboard (OSK) for portrait phone mode.
//!
//! Renders a sleek 4-row touch keyboard directly in the compositor above the bottom navigation
//! bar and injects real `Event::Key` events into the focused window (including Shift, one-shot
//! Ctrl for Terminal shortcuts like Ctrl+C / Ctrl+D, Backspace, Enter, Tab, Space, and Arrows).

use vibe_gfx::{draw_text_elided, Color, GlyphCache, Point, Rect, Size, Surface, TextStyle};
use vibe_proto::{Key, Modifiers};
use vibe_ui::Scale;

use crate::look::Look;
use crate::phone::NAV_RESERVE;

/// Logical height of the keyboard panel.
pub(crate) const OSK_H: i32 = 208;
const OSK_GAP: i32 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OskAction {
    Char(char),
    Special(Key),
    Shift,
    Ctrl,
    ToggleSymbols,
}

#[derive(Clone, Copy)]
struct KeyDef {
    label: &'static str,
    shift_label: &'static str,
    weight: u8, // relative width units (10 = 1.0 key)
    action: OskAction,
    accent: bool,
}

const fn ck(label: &'static str, shift_label: &'static str, ch: char) -> KeyDef {
    KeyDef {
        label,
        shift_label,
        weight: 10,
        action: OskAction::Char(ch),
        accent: false,
    }
}

const fn sk(label: &'static str, weight: u8, action: OskAction, accent: bool) -> KeyDef {
    KeyDef {
        label,
        shift_label: label,
        weight,
        action,
        accent,
    }
}

const LETTERS_R0: &[KeyDef] = &[
    ck("q", "Q", 'q'),
    ck("w", "W", 'w'),
    ck("e", "E", 'e'),
    ck("r", "R", 'r'),
    ck("t", "T", 't'),
    ck("y", "Y", 'y'),
    ck("u", "U", 'u'),
    ck("i", "I", 'i'),
    ck("o", "O", 'o'),
    ck("p", "P", 'p'),
];

const LETTERS_R1: &[KeyDef] = &[
    ck("a", "A", 'a'),
    ck("s", "S", 's'),
    ck("d", "D", 'd'),
    ck("f", "F", 'f'),
    ck("g", "G", 'g'),
    ck("h", "H", 'h'),
    ck("j", "J", 'j'),
    ck("k", "K", 'k'),
    ck("l", "L", 'l'),
];

const LETTERS_R2: &[KeyDef] = &[
    sk("Shift", 16, OskAction::Shift, false),
    ck("z", "Z", 'z'),
    ck("x", "X", 'x'),
    ck("c", "C", 'c'),
    ck("v", "V", 'v'),
    ck("b", "B", 'b'),
    ck("n", "N", 'n'),
    ck("m", "M", 'm'),
    sk("Del", 16, OskAction::Special(Key::Backspace), false),
];

const LETTERS_R3: &[KeyDef] = &[
    sk("123", 15, OskAction::ToggleSymbols, false),
    sk("Ctrl", 13, OskAction::Ctrl, false),
    sk("space", 42, OskAction::Char(' '), false),
    ck(".", ".", '.'),
    sk("Enter", 20, OskAction::Special(Key::Enter), true),
];

const SYMBOLS_R0: &[KeyDef] = &[
    ck("1", "1", '1'),
    ck("2", "2", '2'),
    ck("3", "3", '3'),
    ck("4", "4", '4'),
    ck("5", "5", '5'),
    ck("6", "6", '6'),
    ck("7", "7", '7'),
    ck("8", "8", '8'),
    ck("9", "9", '9'),
    ck("0", "0", '0'),
];

const SYMBOLS_R1: &[KeyDef] = &[
    ck("-", "-", '-'),
    ck("/", "/", '/'),
    ck(":", ":", ':'),
    ck("|", "|", '|'),
    ck("(", "(", '('),
    ck(")", ")", ')'),
    ck("$", "$", '$'),
    ck("&", "&", '&'),
    ck("~", "~", '~'),
    ck("\"", "\"", '"'),
];

const SYMBOLS_R2: &[KeyDef] = &[
    sk("Esc", 13, OskAction::Special(Key::Escape), false),
    sk("Tab", 13, OskAction::Special(Key::Tab), false),
    ck("_", "_", '_'),
    ck("=", "=", '='),
    ck("+", "+", '+'),
    ck("?", "?", '?'),
    ck("'", "'", '\''),
    ck("*", "*", '*'),
    sk("Del", 15, OskAction::Special(Key::Backspace), false),
];

const SYMBOLS_R3: &[KeyDef] = &[
    sk("ABC", 16, OskAction::ToggleSymbols, false),
    sk("<", 13, OskAction::Special(Key::Left), false),
    sk("v", 13, OskAction::Special(Key::Down), false),
    sk("^", 13, OskAction::Special(Key::Up), false),
    sk(">", 13, OskAction::Special(Key::Right), false),
    sk("Enter", 20, OskAction::Special(Key::Enter), true),
];

pub(crate) struct Osk {
    pub open: bool,
    pub symbols: bool,
    pub shift: bool,
    pub ctrl: bool,
    pub rect: Rect,
    pub s: Scale,
    pub pressed: Option<(usize, usize)>,
    pub cache: Surface<'static>,
    pub dirty: bool,
}

impl Osk {
    pub fn new() -> Self {
        Self {
            open: false,
            symbols: false,
            shift: false,
            ctrl: false,
            rect: Rect::EMPTY,
            s: Scale::ONE,
            pressed: None,
            cache: Surface::new(0, 0),
            dirty: true,
        }
    }

    pub fn place(&mut self, screen: Size, s: Scale) {
        self.s = s;
        let h = s.px(OSK_H);
        let nav = s.px(NAV_RESERVE);
        self.rect = Rect::new(0, screen.h - nav - h, screen.w, h);
        self.dirty = true;
    }

    fn rows(&self) -> [&'static [KeyDef]; 4] {
        if self.symbols {
            [SYMBOLS_R0, SYMBOLS_R1, SYMBOLS_R2, SYMBOLS_R3]
        } else {
            [LETTERS_R0, LETTERS_R1, LETTERS_R2, LETTERS_R3]
        }
    }

    /// How many keys row `row` has (`None` for a row out of range).
    pub(crate) fn row_len(&self, row: usize) -> Option<usize> {
        self.rows().get(row).map(|defs| defs.len())
    }

    pub(crate) fn key_rect(&self, row: usize, col: usize) -> Rect {
        let rows = self.rows();
        let defs = rows[row];
        let pad_x = self.s.px(4);
        let pad_y = self.s.px(6);
        let gap = self.s.px(OSK_GAP);
        let avail_h = (self.rect.h - 2 * pad_y - 3 * gap).max(4);
        let row_h = avail_h / 4;
        let y = pad_y + row as i32 * (row_h + gap);

        // Slight side inset on row 1 of letters (9 keys vs 10) for classic mobile look.
        let extra_inset = if !self.symbols && row == 1 { self.s.px(16) } else { 0 };
        let x0 = pad_x + extra_inset;
        let avail_w = (self.rect.w - 2 * x0 - (defs.len() as i32 - 1) * gap).max(defs.len() as i32);
        let total_w: i32 = defs.iter().map(|k| k.weight as i32).sum();
        let mut x = x0;
        for (i, k) in defs.iter().enumerate() {
            let w = if i + 1 == defs.len() {
                (self.rect.w - x0 - x).max(1)
            } else {
                (avail_w * k.weight as i32 / total_w).max(1)
            };
            if i == col {
                return Rect::new(x, y, w, row_h);
            }
            x += w + gap;
        }
        Rect::EMPTY
    }

    pub fn hit(&self, p: Point) -> Option<(usize, usize)> {
        if !self.open || !self.rect.contains(p) {
            return None;
        }
        let l = Point::new(p.x - self.rect.x, p.y - self.rect.y);
        let rows = self.rows();
        // Snap to the nearest key, not "inside a drawn key or nothing": the gaps between
        // (and around) the drawn keys are part of a finger's target, and a tap there used
        // to be dropped whole. Rows and keys are a few dozen points, so scanning is free
        // next to the drawing this mirrors.
        let mut best: Option<(i64, usize, usize)> = None;
        for (r, defs) in rows.iter().enumerate() {
            for c in 0..defs.len() {
                let k = self.key_rect(r, c);
                let dx = (k.x - l.x).max(l.x - k.right()).max(0);
                let dy = (k.y - l.y).max(l.y - k.bottom()).max(0);
                let d = dx as i64 * dx as i64 + dy as i64 * dy as i64;
                if best.is_none_or(|(bd, _, _)| d < bd) {
                    best = Some((d, r, c));
                }
            }
        }
        best.map(|(_, r, c)| (r, c))
    }

    /// Resolves a key tap into an optional `(Key, Modifiers, Option<char>)` to send to the
    /// focused window, updating internal Shift/Ctrl/Symbols state.
    pub fn activate(&mut self, row: usize, col: usize) -> Option<(Key, Modifiers, Option<char>)> {
        let def = self.rows().get(row)?.get(col)?;
        match def.action {
            OskAction::Shift => {
                self.shift = !self.shift;
                self.dirty = true;
                None
            }
            OskAction::Ctrl => {
                self.ctrl = !self.ctrl;
                self.dirty = true;
                None
            }
            OskAction::ToggleSymbols => {
                self.symbols = !self.symbols;
                self.shift = false;
                self.dirty = true;
                None
            }
            OskAction::Special(key) => {
                let mut mods = Modifiers(0);
                if self.ctrl {
                    mods.0 |= Modifiers::CTRL;
                    self.ctrl = false;
                    self.dirty = true;
                }
                let text = match key {
                    Key::Enter => Some('\r'),
                    Key::Tab => Some('\t'),
                    _ => None,
                };
                Some((key, mods, text))
            }
            OskAction::Char(base_ch) => {
                let mut mods = Modifiers(0);
                let ch = if self.shift && base_ch.is_ascii_alphabetic() {
                    mods.0 |= Modifiers::SHIFT;
                    base_ch.to_ascii_uppercase()
                } else {
                    base_ch
                };
                let text = if self.ctrl {
                    mods.0 |= Modifiers::CTRL;
                    if base_ch.is_ascii_alphabetic() {
                        Some(((base_ch.to_ascii_lowercase() as u8) - b'a' + 1) as char)
                    } else {
                        Some(ch)
                    }
                } else {
                    Some(ch)
                };
                if self.shift || self.ctrl {
                    self.shift = false;
                    self.ctrl = false;
                    self.dirty = true;
                }
                Some((Key::Char(base_ch), mods, text))
            }
        }
    }
}

pub(crate) fn render_osk(osk: &mut Osk, look: &Look, g: &mut GlyphCache) {
    let size = osk.rect.size();
    if osk.cache.size() != size {
        osk.cache = Surface::new(size.w, size.h);
    }
    osk.dirty = false;
    let colors = look.ui.colors;
    let (px, pxf) = (|v: i32| look.px(v), |v: f32| look.pxf(v));
    let rows = osk.rows();
    let rects: alloc::vec::Vec<alloc::vec::Vec<Rect>> = rows
        .iter()
        .enumerate()
        .map(|(r, defs)| (0..defs.len()).map(|col| osk.key_rect(r, col)).collect())
        .collect();
    let (pressed, shift, ctrl) = (osk.pressed, osk.shift, osk.ctrl);
    let mut c = osk.cache.canvas();
    c.clear(Color::TRANSPARENT);

    let full = Rect::new(0, 0, size.w, size.h);
    let panel_bg = if look.dark {
        Color::rgba(16, 22, 25, 242)
    } else {
        Color::rgba(226, 234, 235, 244)
    };
    c.fill_rounded_rect(full, pxf(14.0), panel_bg);
    c.fill_rect(Rect::new(0, 0, size.w, look.line), look.panel_border);

    let key_bg = if look.dark { Color::hex(0x2A3539) } else { Color::hex(0xFFFFFF) };
    let fn_bg = if look.dark { Color::hex(0x1E272A) } else { Color::hex(0xD5E0E1) };
    let key_border = if look.dark {
        Color::rgba(255, 255, 255, 24)
    } else {
        Color::rgba(10, 40, 44, 30)
    };

    for (r, defs) in rows.iter().enumerate() {
        for (col, k) in defs.iter().enumerate() {
            let kr = rects[r][col];
            let is_pressed = pressed == Some((r, col));
            let is_toggled = (matches!(k.action, OskAction::Shift) && shift)
                || (matches!(k.action, OskAction::Ctrl) && ctrl);
            let is_fn = !matches!(k.action, OskAction::Char(_)) || k.label == "space";

            let bg = if is_pressed || k.accent || is_toggled {
                colors.accent
            } else if is_fn && k.label != "space" {
                fn_bg
            } else {
                key_bg
            };
            let fg = if is_pressed || k.accent || is_toggled {
                colors.on_accent
            } else {
                colors.text
            };

            c.fill_rounded_rect(kr, pxf(8.0), bg);
            c.stroke_rounded_rect(kr, pxf(8.0), look.line as f32, key_border);

            let text = if shift { k.shift_label } else { k.label };
            let fsize = if text.len() > 2 { 12.0 } else { 17.0 };
            let st = TextStyle::new(look.ui.fonts.ui, pxf(fsize), fg);
            let e = vibe_gfx::elide(&st, text, (kr.w - px(4)) as f32);
            let tx = kr.x + ((kr.w as f32 - e.width) / 2.0) as i32;
            let lm = st.line_metrics();
            let ty = kr.y + ((kr.h as f32 + lm.ascent - lm.descent) / 2.0) as i32;
            draw_text_elided(&mut c, g, &st, Point::new(tx, ty), text, (kr.w - px(4)) as f32);
        }
    }
}
