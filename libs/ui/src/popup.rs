//! In-window popups: menus (dropdown lists and context menus) and tooltips. They live in an
//! overlay layer painted above the widget tree.

use alloc::string::String;
use alloc::vec::Vec;

use vibe_gfx::{Color, Point, Rect, Size};

use crate::icons::Icon;
use crate::math::ceil;
use crate::paint::{Painter, TextRole};
use crate::theme::Theme;

/// One entry of a popup menu as stored by the core.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct MenuEntry {
    pub text: String,
    pub icon: Option<Icon>,
    pub shortcut: Option<String>,
    pub enabled: bool,
    pub separator: bool,
    pub danger: bool,
}

impl MenuEntry {
    pub fn item(text: &str) -> MenuEntry {
        MenuEntry { text: String::from(text), enabled: true, ..Default::default() }
    }
}

/// A menu entry built by the app for [`Ui::popup_menu`](crate::Ui::popup_menu), carrying
/// the message sent when it is picked.
pub struct MenuItem<M> {
    pub(crate) entry: MenuEntry,
    pub(crate) msg: Option<M>,
}

impl<M> MenuItem<M> {
    /// An entry that sends `msg` when picked.
    pub fn new(text: &str, msg: M) -> MenuItem<M> {
        MenuItem { entry: MenuEntry::item(text), msg: Some(msg) }
    }

    /// A separator line.
    pub fn separator() -> MenuItem<M> {
        MenuItem { entry: MenuEntry { separator: true, ..Default::default() }, msg: None }
    }

    /// Adds a leading icon.
    pub fn icon(mut self, icon: Icon) -> Self {
        self.entry.icon = Some(icon);
        self
    }

    /// Shows a keyboard shortcut hint on the right (display only).
    pub fn shortcut(mut self, s: &str) -> Self {
        self.entry.shortcut = Some(String::from(s));
        self
    }

    /// Greys the entry out.
    pub fn enabled(mut self, on: bool) -> Self {
        self.entry.enabled = on;
        self
    }

    /// Draws the entry in the danger colour (Delete, ...).
    pub fn danger(mut self) -> Self {
        self.entry.danger = true;
        self
    }
}

const PAD: i32 = 5;
const TIP_BLUR: i32 = 6;
const SEP_H: i32 = 9;
const SHADOW_BLUR: i32 = 18;
/// How far the popup's shadow reaches beyond its rect.
pub(crate) const POPUP_OVERDRAW: i32 = SHADOW_BLUR + 6;

pub(crate) struct Popup {
    /// Widget that opened it (a dropdown), or `NIL` for app menus.
    pub owner: u32,
    pub entries: Vec<MenuEntry>,
    pub checked: Option<usize>,
    pub rect: Rect,
    pub hovered: Option<usize>,
    row_h: i32,
}

impl Popup {
    /// Builds and positions a popup. `anchor` is the owner's rect (dropdown: opens below it,
    /// at least as wide) or a point-sized rect (context menu: opens at the point).
    pub fn new(t: &Theme, owner: u32, entries: Vec<MenuEntry>, checked: Option<usize>, anchor: Rect, win: Size) -> Popup {
        let row_h = t.row_height;
        let has_icons = entries.iter().any(|e| e.icon.is_some()) || checked.is_some();
        let lead = if has_icons { 12 + t.icon_size + 9 } else { 14 };
        let mut w = 0;
        for e in &entries {
            let mut ew = lead + ceil(TextRole::Body.measure(t, &e.text)) as i32 + 18;
            if let Some(s) = &e.shortcut {
                ew += 28 + ceil(TextRole::Small.measure(t, s)) as i32;
            }
            w = w.max(ew);
        }
        w = w.max(anchor.w).max(140);
        let h: i32 = entries.iter().map(|e| if e.separator { SEP_H } else { row_h }).sum::<i32>() + 2 * PAD;
        let (mut x, mut y) = if anchor.w > 1 { (anchor.x, anchor.bottom() + 4) } else { (anchor.x, anchor.y + 2) };
        if y + h > win.h - 4 {
            // Flip above the anchor when it does not fit below.
            let above = if anchor.w > 1 { anchor.y - 4 - h } else { anchor.y - h };
            y = if above >= 4 { above } else { (win.h - 4 - h).max(4) };
        }
        if x + w > win.w - 4 {
            x = if anchor.w > 1 { anchor.right() - w } else { anchor.x - w };
            x = x.max(4).min((win.w - 4 - w).max(4));
        }
        let mut p = Popup { owner, entries, checked, rect: Rect::new(x, y, w, h), hovered: None, row_h };
        if let Some(c) = checked {
            p.hovered = Some(c);
        }
        p
    }

    pub fn paint_bounds(&self) -> Rect {
        self.rect.outset(POPUP_OVERDRAW)
    }

    pub fn item_rect(&self, k: usize) -> Rect {
        let mut y = self.rect.y + PAD;
        for e in &self.entries[..k] {
            y += if e.separator { SEP_H } else { self.row_h };
        }
        let h = if self.entries[k].separator { SEP_H } else { self.row_h };
        Rect::new(self.rect.x + PAD, y, self.rect.w - 2 * PAD, h)
    }

    pub fn item_at(&self, p: Point) -> Option<usize> {
        if !self.rect.contains(p) {
            return None;
        }
        (0..self.entries.len()).find(|&k| {
            let e = &self.entries[k];
            !e.separator && e.enabled && self.item_rect(k).contains(p)
        })
    }

    /// Moves the keyboard highlight by `d`, skipping separators and disabled entries.
    pub fn step(&mut self, d: isize) {
        let n = self.entries.len() as isize;
        if n == 0 {
            return;
        }
        let mut k = self.hovered.map_or(if d > 0 { -1 } else { n }, |h| h as isize);
        for _ in 0..n {
            k = (k + d).rem_euclid(n);
            let e = &self.entries[k as usize];
            if !e.separator && e.enabled {
                self.hovered = Some(k as usize);
                return;
            }
        }
    }

    pub fn paint(&self, p: &mut Painter<'_, '_>) {
        let t = p.t;
        let c = t.colors;
        let r = self.rect;
        let rad = t.radius_large - 2.0;
        let shadow = p.shadows.get(rad, SHADOW_BLUR);
        p.c.draw_shadow(shadow, r.translate(0, 6), c.shadow);
        let border = if t.dark { c.border_strong.fade(160) } else { c.border };
        p.panel(r, rad, c.surface, border);
        let has_icons = self.entries.iter().any(|e| e.icon.is_some()) || self.checked.is_some();
        for (k, e) in self.entries.iter().enumerate() {
            let ir = self.item_rect(k);
            if e.separator {
                p.c.fill_rect(Rect::new(ir.x + 6, ir.y + ir.h / 2, ir.w - 12, 1), c.border);
                continue;
            }
            let hov = self.hovered == Some(k);
            if hov {
                p.c.fill_rounded_rect(ir, t.radius - 1.0, if e.danger { c.danger.fade(36) } else { c.accent_soft });
            }
            let col = if !e.enabled {
                c.text_disabled
            } else if e.danger {
                c.danger
            } else {
                c.text
            };
            let mut x = ir.x + 9;
            if has_icons {
                let icon = if self.checked == Some(k) { Some(Icon::Check) } else { e.icon };
                if let Some(i) = icon {
                    let ic = if self.checked == Some(k) { c.accent } else if e.enabled && !e.danger { c.text_dim } else { col };
                    p.icon(i, Rect::new(x, ir.y, t.icon_size, ir.h), t.icon_size, ic);
                }
                x += t.icon_size + 9;
            }
            let b = TextRole::Body.baseline_in(t, ir.y, ir.h);
            p.text_elided(TextRole::Body, x, b, &e.text, ir.right() - x - 8, col);
            if let Some(s) = &e.shortcut {
                let w = ceil(TextRole::Small.measure(t, s)) as i32;
                let b = TextRole::Small.baseline_in(t, ir.y, ir.h);
                p.text(TextRole::Small, ir.right() - 10 - w, b, s, c.text_dim);
            }
        }
    }
}

/// A small text bubble shown after hovering a widget that has a tooltip.
pub(crate) struct Tooltip {
    pub text: String,
    pub rect: Rect,
}

impl Tooltip {
    pub fn new(t: &Theme, text: &str, anchor: Rect, win: Size) -> Tooltip {
        let w = ceil(TextRole::Small.measure(t, text)) as i32 + 20;
        let h = TextRole::Small.line_height(t) + 10;
        let mut x = anchor.x + (anchor.w - w) / 2;
        let mut y = anchor.bottom() + 6;
        if y + h > win.h - 2 {
            y = anchor.y - 6 - h;
        }
        x = x.min(win.w - 4 - w).max(4);
        y = y.max(2);
        Tooltip { text: String::from(text), rect: Rect::new(x, y, w, h) }
    }

    pub fn paint_bounds(&self) -> Rect {
        // Shadow: offset 2 px down, blurred 6 px.
        self.rect.outset(TIP_BLUR + 3)
    }

    pub fn paint(&self, p: &mut Painter<'_, '_>) {
        let c = p.t.colors;
        let sh = p.shadows.get(5.0, TIP_BLUR);
        p.c.draw_shadow(sh, self.rect.translate(0, 2), Color::rgba(0, 0, 0, 40));
        p.c.fill_rounded_rect(self.rect, 5.0, c.tooltip);
        let b = TextRole::Small.baseline_in(p.t, self.rect.y, self.rect.h);
        p.text(TextRole::Small, self.rect.x + 10, b, &self.text, c.on_tooltip);
    }
}
