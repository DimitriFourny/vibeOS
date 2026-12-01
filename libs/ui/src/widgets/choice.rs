//! One-of-many choosers: radio groups, segmented controls / tab bars, dropdowns.

use alloc::string::String;
use alloc::vec::Vec;

use vibe_gfx::{Color, Rect, Size};

use super::{hover_mix, Action, PopupRequest, State, WCx, WEvent};
use crate::anim::Anim;
use crate::event::{Key, MouseButton};
use crate::icons::Icon;
use crate::math::ceil;
use crate::paint::{Painter, TextRole};
use crate::popup::MenuEntry;
use crate::theme::Theme;

fn text_w(t: &Theme, s: &str) -> i32 {
    ceil(TextRole::Body.measure(t, s)) as i32
}

// ---------------------------------------------------------------------------------------------
// Radio group

pub(crate) struct Radio {
    pub items: Vec<String>,
    pub selected: Option<usize>,
    pub horizontal: bool,
    hovered: Option<usize>,
    cursor: usize,
}

const RADIO_H: i32 = 26;
const DOT: i32 = 18;

impl Radio {
    pub fn new(items: Vec<String>, selected: Option<usize>) -> Radio {
        Radio { items, selected, horizontal: false, hovered: None, cursor: selected.unwrap_or(0) }
    }

    fn item_w(&self, t: &Theme, k: usize) -> i32 {
        t.px(DOT + 9) + text_w(t, &self.items[k])
    }

    pub fn measure(&self, t: &Theme) -> Size {
        let n = self.items.len() as i32;
        let rh = t.px(RADIO_H);
        if self.horizontal {
            let w: i32 = (0..self.items.len()).map(|k| self.item_w(t, k)).sum::<i32>() + t.px(20) * (n - 1).max(0);
            Size::new(w, rh)
        } else {
            let w = (0..self.items.len()).map(|k| self.item_w(t, k)).max().unwrap_or(0);
            Size::new(w, n * rh + (n - 1).max(0) * t.px(2))
        }
    }

    fn item_rect(&self, t: &Theme, r: Rect, k: usize) -> Rect {
        if self.horizontal {
            let x: i32 = (0..k).map(|j| self.item_w(t, j) + t.px(20)).sum();
            Rect::new(r.x + x, r.y, self.item_w(t, k), r.h)
        } else {
            let rh = t.px(RADIO_H);
            Rect::new(r.x, r.y + k as i32 * (rh + t.px(2)), r.w, rh)
        }
    }

    fn item_at(&self, t: &Theme, r: Rect, pos: vibe_gfx::Point) -> Option<usize> {
        (0..self.items.len()).find(|&k| self.item_rect(t, r, k).contains(pos))
    }

    pub fn paint(&self, p: &mut Painter<'_, '_>, r: Rect, s: State) {
        let c = p.t.colors;
        let (d, f) = (p.t.px(DOT), |v: f32| p.t.pxf(v));
        for k in 0..self.items.len() {
            let ir = self.item_rect(p.t, r, k);
            let dot = Rect::new(ir.x, ir.y + (ir.h - d) / 2, d, d);
            let (cx, cy) = (dot.x as f32 + d as f32 * 0.5, dot.y as f32 + d as f32 * 0.5);
            let on = self.selected == Some(k);
            let hov = s.enabled && self.hovered == Some(k);
            if on {
                let fill = if !s.enabled { c.text_disabled } else if hov { c.accent_hover } else { c.accent };
                p.c.fill_circle(cx, cy, d as f32 * 0.5, fill);
                p.c.fill_circle(cx, cy, f(3.6), c.on_accent);
            } else {
                let border = if hov { hover_mix(c.border_strong, c.accent, 128) } else if s.enabled { c.border_strong } else { c.border };
                p.c.fill_circle(cx, cy, d as f32 * 0.5, border);
                p.c.fill_circle(cx, cy, d as f32 * 0.5 - p.t.line() as f32, c.input);
            }
            if s.focused && s.ring && k == self.cursor {
                p.focus_ring(dot, d as f32 * 0.5);
            }
            let col = if s.enabled { c.text } else { c.text_disabled };
            let b = TextRole::Body.baseline_in(p.t, ir.y, ir.h);
            let g = p.t.px(9);
            p.text_elided(TextRole::Body, dot.right() + g, b, &self.items[k], ir.right() - dot.right() - g, col);
        }
    }

    fn select(&mut self, k: usize, cx: &mut WCx<'_>) {
        self.cursor = k;
        if self.selected != Some(k) {
            self.selected = Some(k);
            cx.action(Action::Select(k));
        }
        cx.repaint();
    }

    pub fn event(&mut self, e: &WEvent<'_>, cx: &mut WCx<'_>) -> bool {
        let n = self.items.len();
        match *e {
            WEvent::Move { pos, .. } => {
                let h = self.item_at(cx.t, cx.rect, pos);
                if h != self.hovered {
                    self.hovered = h;
                    cx.repaint();
                }
                true
            }
            WEvent::Leave => {
                if self.hovered.take().is_some() {
                    cx.repaint();
                }
                true
            }
            WEvent::Down { button: MouseButton::Left, .. } => true,
            WEvent::Up { pos, button: MouseButton::Left } => {
                if let Some(k) = self.item_at(cx.t, cx.rect, pos) {
                    self.select(k, cx);
                }
                true
            }
            WEvent::Key { key, .. } if n > 0 => {
                let k = match key {
                    Key::Up | Key::Left => (self.cursor + n - 1) % n,
                    Key::Down | Key::Right => (self.cursor + 1) % n,
                    Key::Char(' ') => self.cursor,
                    _ => return false,
                };
                self.select(k, cx);
                true
            }
            WEvent::Focus(_) => {
                cx.repaint();
                false
            }
            _ => false,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Segmented control / tab bar

pub(crate) struct Segmented {
    pub items: Vec<String>,
    pub selected: usize,
    /// Underlined tab-bar look instead of the pill look.
    pub tabs: bool,
    prev: usize,
    hovered: Option<usize>,
    pub anim: Anim,
    /// Item x ranges relative to the widget (computed at arrange time).
    spans: Vec<(i32, i32)>,
    /// Pill inset and tab indicator height in pixels (set at arrange time).
    inset: i32,
    bar: i32,
    /// Bit `k` set: item `k` is disabled (greyed out, cannot be picked).
    pub disabled: u64,
}

const SEG_PAD: i32 = 16;
const TAB_PAD: i32 = 14;

impl Segmented {
    pub fn new(items: Vec<String>, selected: usize, tabs: bool) -> Segmented {
        Segmented { items, selected, tabs, prev: selected, hovered: None, anim: Anim::new(255), spans: Vec::new(), inset: 2, bar: 3, disabled: 0 }
    }

    pub fn measure(&self, t: &Theme) -> Size {
        let n = self.items.len() as i32;
        if self.tabs {
            let w: i32 = self.items.iter().map(|s| text_w(t, s) + 2 * t.px(TAB_PAD)).sum();
            Size::new(w, t.control_height + t.px(4))
        } else {
            let m = self.items.iter().map(|s| text_w(t, s)).max().unwrap_or(0) + 2 * t.px(SEG_PAD);
            Size::new(n * m + 2 * t.px(2), t.control_height)
        }
    }

    pub fn arranged(&mut self, t: &Theme, r: Rect) {
        self.spans.clear();
        self.inset = t.px(2);
        self.bar = t.px(3);
        let n = self.items.len() as i32;
        if n == 0 {
            return;
        }
        if self.tabs {
            let mut x = 0;
            for s in &self.items {
                let w = text_w(t, s) + 2 * t.px(TAB_PAD);
                self.spans.push((x, x + w));
                x += w;
            }
        } else {
            let i = self.inset;
            let inner = r.w - 2 * i;
            for k in 0..n {
                self.spans.push((i + inner * k / n, i + inner * (k + 1) / n));
            }
        }
    }

    fn item_rect(&self, r: Rect, k: usize) -> Rect {
        let (a, b) = self.spans.get(k).copied().unwrap_or((0, 0));
        let i = self.inset;
        if self.tabs { Rect::new(r.x + a, r.y, b - a, r.h) } else { Rect::new(r.x + a, r.y + i, b - a, r.h - 2 * i) }
    }

    fn item_at(&self, r: Rect, pos: vibe_gfx::Point) -> Option<usize> {
        (0..self.items.len()).find(|&k| self.item_rect(r, k).contains(pos))
    }

    pub fn paint(&self, p: &mut Painter<'_, '_>, r: Rect, s: State) {
        if self.spans.len() != self.items.len() {
            return;
        }
        let c = p.t.colors;
        let t = self.anim.value(p.now) as i32;
        let (a, b) = (self.item_rect(r, self.prev), self.item_rect(r, self.selected));
        let lerp = |x: i32, y: i32| x + (y - x) * t / 255;
        let pill = Rect::new(lerp(a.x, b.x), lerp(a.y, b.y), lerp(a.w, b.w), lerp(a.h, b.h));
        let bar = self.bar;
        if self.tabs {
            let l = p.t.line();
            p.c.fill_rect(Rect::new(r.x, r.bottom() - l, r.w, l), c.border);
            let ind = if s.enabled { c.accent } else { c.text_disabled };
            let m = p.t.px(8);
            p.c.fill_rounded_rect(Rect::new(pill.x + m, r.bottom() - bar, pill.w - 2 * m, bar), bar as f32 * 0.5, ind);
        } else {
            let track = if p.t.dark { c.input } else { c.control };
            p.c.fill_rounded_rect(r, p.t.radius, track);
            let knob = if p.t.dark { c.control_hover } else { c.surface };
            let rad = p.t.radius - p.t.pxf(1.5);
            if !p.t.dark {
                p.c.fill_rounded_rect(pill.translate(0, p.t.line()), rad, Color::rgba(0, 30, 30, 22));
            }
            p.c.fill_rounded_rect(pill, rad, knob);
        }
        for (k, item) in self.items.iter().enumerate() {
            let ir = self.item_rect(r, k);
            let sel = k == self.selected;
            let col = if !s.enabled || self.is_disabled(k) {
                c.text_disabled
            } else if sel || self.hovered == Some(k) {
                c.text
            } else {
                c.text_dim
            };
            let tr = if self.tabs { Rect::new(ir.x, ir.y, ir.w, ir.h - bar) } else { ir };
            p.text_centered(TextRole::Body, tr, item, col);
        }
        if s.focused && s.ring {
            if self.tabs {
                p.focus_ring(self.item_rect(r, self.selected).inset(p.t.px(2), p.t.px(4)), p.t.radius);
            } else {
                p.focus_ring(r, p.t.radius);
            }
        }
    }

    pub fn is_disabled(&self, k: usize) -> bool {
        k < 64 && self.disabled & (1 << k) != 0
    }

    /// The nearest enabled item from `k` in direction `d` (-1 / +1), if any.
    fn step_from(&self, k: usize, d: isize) -> Option<usize> {
        let mut i = k as isize + d;
        while i >= 0 && (i as usize) < self.items.len() {
            if !self.is_disabled(i as usize) {
                return Some(i as usize);
            }
            i += d;
        }
        None
    }

    pub fn select(&mut self, k: usize, now: u64) -> bool {
        if k == self.selected || k >= self.items.len() {
            return false;
        }
        self.prev = self.selected;
        self.selected = k;
        self.anim.snap(0);
        self.anim.set(255, now, 180)
    }

    fn pick(&mut self, k: usize, cx: &mut WCx<'_>) {
        if self.is_disabled(k) {
            return;
        }
        if self.select(k, cx.now) {
            cx.animate();
            cx.action(Action::Select(k));
        }
        cx.repaint();
    }

    pub fn event(&mut self, e: &WEvent<'_>, cx: &mut WCx<'_>) -> bool {
        let n = self.items.len();
        match *e {
            WEvent::Move { pos, .. } => {
                let h = self.item_at(cx.rect, pos);
                if h != self.hovered {
                    self.hovered = h;
                    cx.repaint();
                }
                true
            }
            WEvent::Leave => {
                if self.hovered.take().is_some() {
                    cx.repaint();
                }
                true
            }
            WEvent::Down { pos, button: MouseButton::Left, .. } => {
                if let Some(k) = self.item_at(cx.rect, pos) {
                    self.pick(k, cx);
                }
                true
            }
            WEvent::Key { key: Key::Left, .. } if n > 0 => {
                if let Some(k) = self.step_from(self.selected, -1) {
                    self.pick(k, cx);
                }
                true
            }
            WEvent::Key { key: Key::Right, .. } if n > 0 => {
                if let Some(k) = self.step_from(self.selected, 1) {
                    self.pick(k, cx);
                }
                true
            }
            _ => false,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Dropdown

pub(crate) struct Dropdown {
    pub items: Vec<String>,
    pub selected: usize,
    pub open: bool,
}

impl Dropdown {
    pub fn measure(&self, t: &Theme) -> Size {
        let m = self.items.iter().map(|s| text_w(t, s)).max().unwrap_or(0);
        Size::new((m + t.px(2 * 12 + 22)).max(t.px(120)), t.control_height)
    }

    pub fn paint(&self, p: &mut Painter<'_, '_>, r: Rect, s: State) {
        let c = p.t.colors;
        let border = if !s.enabled {
            c.border
        } else if self.open {
            c.accent
        } else {
            hover_mix(c.border_strong, c.text_dim, s.hover)
        };
        let fill = if s.enabled { c.input } else { c.bg };
        p.panel(r, p.t.radius, fill, border);
        let col = if s.enabled { c.text } else { c.text_disabled };
        if let Some(text) = self.items.get(self.selected) {
            let b = TextRole::Body.baseline_in(p.t, r.y, r.h);
            p.text_elided(TextRole::Body, r.x + p.t.px(12), b, text, r.w - p.t.px(12 + 30), col);
        }
        let chev = Rect::new(r.right() - p.t.px(30), r.y, p.t.px(22), r.h);
        p.icon(Icon::ChevronDown, chev, p.t.px(16), if s.enabled { c.text_dim } else { c.text_disabled });
        if s.focused && s.ring && !self.open {
            p.focus_ring(r, p.t.radius);
        }
    }

    fn open_popup(&mut self, cx: &mut WCx<'_>) {
        let entries = self.items.iter().map(|s| MenuEntry::item(s)).collect();
        cx.out.popup = Some(PopupRequest { entries, anchor: cx.rect, checked: Some(self.selected) });
        self.open = true;
        cx.repaint();
    }

    fn step(&mut self, d: isize, cx: &mut WCx<'_>) {
        let n = self.items.len() as isize;
        if n == 0 {
            return;
        }
        let k = (self.selected as isize + d).clamp(0, n - 1) as usize;
        if k != self.selected {
            self.selected = k;
            cx.action(Action::Select(k));
            cx.repaint();
        }
    }

    pub fn event(&mut self, e: &WEvent<'_>, cx: &mut WCx<'_>) -> bool {
        match *e {
            WEvent::Down { button: MouseButton::Left, .. } => {
                self.open_popup(cx);
                true
            }
            WEvent::Key { key: Key::Char(' ') | Key::Enter, .. } => {
                self.open_popup(cx);
                true
            }
            WEvent::Key { key: Key::Down, mods } if mods.alt => {
                self.open_popup(cx);
                true
            }
            WEvent::Key { key: Key::Up, .. } => {
                self.step(-1, cx);
                true
            }
            WEvent::Key { key: Key::Down, .. } => {
                self.step(1, cx);
                true
            }
            _ => false,
        }
    }
}
