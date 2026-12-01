//! Single-line text field.

use alloc::string::String;
use alloc::vec::Vec;

use vibe_gfx::{Rect, Size};

use super::{hover_mix, Action, State, WCx, WEvent};
use crate::edit::EditBuffer;
use crate::event::{Key, Modifiers, MouseButton, Request};
use crate::math::{ceil, floor, iround};
use crate::paint::{Painter, TextRole};
use crate::textlayout::boundaries;
use crate::theme::Theme;

/// Caret blink half-period.
pub(crate) const BLINK_MS: u64 = 530;
/// The caret stops blinking (stays on) this long after the last input, so an idle window
/// stops waking up.
pub(crate) const BLINK_STOP_MS: u64 = 10_000;

pub(crate) fn blink_on(start: u64, now: u64) -> bool {
    let d = now.saturating_sub(start);
    d >= BLINK_STOP_MS || (d / BLINK_MS).is_multiple_of(2)
}

pub(crate) fn blink_next(start: u64, now: u64) -> Option<u64> {
    let d = now.saturating_sub(start);
    if d >= BLINK_STOP_MS {
        return None;
    }
    Some((start + (d / BLINK_MS + 1) * BLINK_MS).min(start + BLINK_STOP_MS))
}

const PAD: i32 = 10;

pub(crate) struct TextField {
    pub buf: EditBuffer,
    pub placeholder: String,
    /// Enter emits `Submit` (otherwise Enter falls through to the default button).
    pub submits: bool,
    pub blink_start: u64,
    scroll_x: i32,
    inner_w: i32,
    xs: Vec<f32>,
    offs: Vec<u32>,
    drag: bool,
    pub role: TextRole,
    valid: bool,
    /// Caret width in pixels (set at arrange time).
    caret_w: i32,
}

impl TextField {
    pub fn new(text: &str, mono: bool) -> TextField {
        TextField {
            buf: EditBuffer::new(text, false),
            placeholder: String::new(),
            submits: false,
            blink_start: 0,
            scroll_x: 0,
            inner_w: 0,
            xs: Vec::new(),
            offs: Vec::new(),
            drag: false,
            role: if mono { TextRole::Mono } else { TextRole::Body },
            valid: false,
            caret_w: 2,
        }
    }

    pub fn measure(&self, t: &Theme) -> Size {
        Size::new(t.px(200), t.control_height)
    }

    /// Recomputes glyph boundaries after the text changed.
    pub fn text_changed(&mut self, t: &Theme) {
        let st = self.role.style(t, t.colors.text);
        boundaries(&st, self.buf.text(), &mut self.xs, &mut self.offs);
        self.valid = true;
        self.reveal_caret();
    }

    pub fn arranged(&mut self, t: &Theme, r: Rect) {
        self.inner_w = (r.w - 2 * t.px(PAD)).max(0);
        self.caret_w = t.px(2);
        if !self.valid {
            self.text_changed(t);
        }
        self.reveal_caret();
    }

    fn x_of(&self, byte: usize) -> f32 {
        let i = self.offs.partition_point(|&o| (o as usize) < byte);
        self.xs.get(i).copied().unwrap_or(0.0)
    }

    fn index_at(&self, x: f32) -> usize {
        // Nearest boundary.
        let i = self.xs.partition_point(|&v| v < x);
        if i == 0 {
            return 0;
        }
        if i >= self.xs.len() {
            return self.buf.text().len();
        }
        let (a, b) = (self.xs[i - 1], self.xs[i]);
        let k = if x - a < b - x { i - 1 } else { i };
        self.offs[k] as usize
    }

    /// Selects `range` (clamped), caret at its end, and scrolls the caret into view.
    pub fn select(&mut self, range: core::ops::Range<usize>) {
        self.buf.select(range);
        self.reveal_caret();
    }

    fn reveal_caret(&mut self) {
        let cx = iround(self.x_of(self.buf.caret()));
        let total = ceil(self.xs.last().copied().unwrap_or(0.0)) as i32;
        let w = self.inner_w - self.caret_w;
        if cx - self.scroll_x > w {
            self.scroll_x = cx - w;
        }
        if cx < self.scroll_x {
            self.scroll_x = cx;
        }
        if total - self.scroll_x < w {
            self.scroll_x = (total - w).max(0);
        }
        self.scroll_x = self.scroll_x.max(0);
    }

    pub fn paint(&self, p: &mut Painter<'_, '_>, r: Rect, s: State) {
        let c = p.t.colors;
        let rad = p.t.radius;
        let active = s.focused && s.active;
        let two = p.t.px(2);
        if active {
            p.c.fill_rounded_rect(r, rad, c.accent);
            p.c.fill_rounded_rect(r.inset(two, two), rad - p.t.pxf(1.5), c.input);
        } else {
            let border = if s.enabled { hover_mix(c.border_strong, c.text_dim, s.hover) } else { c.border };
            p.panel(r, rad, if s.enabled { c.input } else { c.bg }, border);
        }
        let saved = p.c.clip();
        p.c.intersect_clip(r.inset(p.t.px(3), two));
        let pad = p.t.px(PAD);
        let x0 = r.x + pad - self.scroll_x;
        let role = self.role;
        let b = role.baseline_in(p.t, r.y, r.h);
        let lh = role.line_height(p.t);
        let ty = r.y + (r.h - lh) / 2;
        let sel = self.buf.selection();
        if !sel.is_empty() {
            let (a, e) = (floor(self.x_of(sel.start)) as i32, ceil(self.x_of(sel.end)) as i32);
            let col = if active { c.accent_soft } else { c.control };
            p.c.fill_rect(Rect::new(x0 + a, ty, e - a, lh), col);
        }
        if self.buf.text().is_empty() {
            if !self.placeholder.is_empty() {
                p.text(role, r.x + pad, b, &self.placeholder, c.text_dim);
            }
        } else {
            let col = if s.enabled { c.text } else { c.text_disabled };
            p.text(role, x0, b, self.buf.text(), col);
        }
        if active && blink_on(self.blink_start, p.now) {
            let x = x0 + iround(self.x_of(self.buf.caret()));
            p.c.fill_rect(Rect::new(x, ty, two, lh), c.accent);
        }
        p.c.set_clip(saved);
    }

    fn changed(&mut self, cx: &mut WCx<'_>) {
        self.text_changed(cx.t);
        cx.action(Action::Changed);
    }

    fn touched(&mut self, cx: &mut WCx<'_>) {
        self.reveal_caret();
        self.blink_start = cx.now;
        cx.out.reset_blink = true;
        cx.repaint();
    }

    fn key(&mut self, key: Key, mods: Modifiers, cx: &mut WCx<'_>) -> bool {
        let b = &mut self.buf;
        let ext = mods.shift;
        let mut edited = false;
        match key {
            Key::Left => b.move_left(mods.word(), ext),
            Key::Right => b.move_right(mods.word(), ext),
            Key::Home | Key::Up => b.set_caret(0, ext),
            Key::End | Key::Down => b.set_caret(b.text().len(), ext),
            Key::Backspace => edited = b.backspace(mods.word()),
            Key::Delete => edited = b.delete(mods.word()),
            Key::Enter if self.submits => {
                cx.action(Action::Submit);
                return true;
            }
            Key::Char(ch) if mods.ctrl => match ch {
                'a' => b.select_all(),
                'c' | 'x' => {
                    if b.has_selection() {
                        cx.request(Request::SetClipboard(String::from(b.selected_text())));
                        if ch == 'x' {
                            edited = b.delete_selection();
                        }
                    }
                }
                'v' => cx.request(Request::GetClipboard),
                'z' if mods.shift => edited = b.redo(),
                'z' => edited = b.undo(),
                'y' => edited = b.redo(),
                _ => return false,
            },
            _ => return false,
        }
        if edited {
            self.changed(cx);
        }
        self.touched(cx);
        true
    }

    pub fn event(&mut self, e: &WEvent<'_>, cx: &mut WCx<'_>) -> bool {
        let x0 = cx.rect.x + cx.t.px(PAD) - self.scroll_x;
        match *e {
            WEvent::Down { pos, button: MouseButton::Left, mods, clicks } => {
                let i = self.index_at((pos.x - x0) as f32);
                match clicks {
                    1 => self.buf.set_caret(i, mods.shift),
                    2 => {
                        let w = self.buf.word_at(i);
                        self.buf.select(w);
                    }
                    _ => self.buf.select_all(),
                }
                self.drag = clicks == 1;
                self.touched(cx);
                true
            }
            WEvent::Move { pos, captured: true } if self.drag => {
                let i = self.index_at((pos.x - x0) as f32);
                if i != self.buf.caret() {
                    self.buf.set_caret(i, true);
                    self.touched(cx);
                }
                true
            }
            WEvent::Up { .. } => {
                self.drag = false;
                true
            }
            WEvent::Key { key, mods } => self.key(key, mods, cx),
            WEvent::Text(ch) => {
                let mut s = [0u8; 4];
                if self.buf.insert(ch.encode_utf8(&mut s)) {
                    self.changed(cx);
                }
                self.touched(cx);
                true
            }
            WEvent::Paste(s) => {
                if self.buf.insert(s) {
                    self.changed(cx);
                }
                self.touched(cx);
                true
            }
            WEvent::Focus(on) => {
                if on {
                    self.blink_start = cx.now;
                    cx.out.reset_blink = true;
                }
                cx.repaint();
                true
            }
            _ => false,
        }
    }
}
