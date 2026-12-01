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
    /// `PAD`, `SEP_H` and `POPUP_OVERDRAW` at the theme's scale.
    pad: i32,
    sep_h: i32,
    overdraw: i32,
}

impl Popup {
    /// Builds and positions a popup. `anchor` is the owner's rect (dropdown: opens below it,
    /// at least as wide) or a point-sized rect (context menu: opens at the point).
    pub fn new(t: &Theme, owner: u32, entries: Vec<MenuEntry>, checked: Option<usize>, anchor: Rect, win: Size) -> Popup {
        let row_h = t.row_height;
        let (pad, sep_h) = (t.px(PAD), t.px(SEP_H));
        let px = |v: i32| t.px(v);
        let has_icons = entries.iter().any(|e| e.icon.is_some()) || checked.is_some();
        let lead = if has_icons { px(12) + t.icon_size + px(9) } else { px(14) };
        let mut w = 0;
        for e in &entries {
            let mut ew = lead + ceil(TextRole::Body.measure(t, &e.text)) as i32 + px(18);
            if let Some(s) = &e.shortcut {
                ew += px(28) + ceil(TextRole::Small.measure(t, s)) as i32;
            }
            w = w.max(ew);
        }
        w = w.max(anchor.w).max(px(140));
        let h: i32 = entries.iter().map(|e| if e.separator { sep_h } else { row_h }).sum::<i32>() + 2 * pad;
        let (m, g) = (px(4), px(2));
        let (mut x, mut y) = if anchor.w > 1 { (anchor.x, anchor.bottom() + m) } else { (anchor.x, anchor.y + g) };
        if y + h > win.h - m {
            // Flip above the anchor when it does not fit below.
            let above = if anchor.w > 1 { anchor.y - m - h } else { anchor.y - h };
            y = if above >= m { above } else { (win.h - m - h).max(m) };
        }
        if x + w > win.w - m {
            x = if anchor.w > 1 { anchor.right() - w } else { anchor.x - w };
            x = x.max(m).min((win.w - m - w).max(m));
        }
        let overdraw = px(POPUP_OVERDRAW);
        let mut p = Popup { owner, entries, checked, rect: Rect::new(x, y, w, h), hovered: None, row_h, pad, sep_h, overdraw };
        if let Some(c) = checked {
            p.hovered = Some(c);
        }
        p
    }

    pub fn paint_bounds(&self) -> Rect {
        self.rect.outset(self.overdraw)
    }

    pub fn item_rect(&self, k: usize) -> Rect {
        let pad = self.pad;
        let mut y = self.rect.y + pad;
        for e in &self.entries[..k] {
            y += if e.separator { self.sep_h } else { self.row_h };
        }
        let h = if self.entries[k].separator { self.sep_h } else { self.row_h };
        Rect::new(self.rect.x + pad, y, self.rect.w - 2 * pad, h)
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
        let px = |v: i32| t.px(v);
        let rad = t.radius_large - t.pxf(2.0);
        let shadow = p.shadows.get(rad, px(SHADOW_BLUR));
        p.c.draw_shadow(shadow, r.translate(0, px(6)), c.shadow);
        let border = if t.dark { c.border_strong.fade(160) } else { c.border };
        p.panel(r, rad, c.surface, border);
        let has_icons = self.entries.iter().any(|e| e.icon.is_some()) || self.checked.is_some();
        for (k, e) in self.entries.iter().enumerate() {
            let ir = self.item_rect(k);
            if e.separator {
                let l = t.line();
                p.c.fill_rect(Rect::new(ir.x + px(6), ir.y + (ir.h - l + 1) / 2, ir.w - px(12), l), c.border);
                continue;
            }
            let hov = self.hovered == Some(k);
            if hov {
                p.c.fill_rounded_rect(ir, t.radius - t.pxf(1.0), if e.danger { c.danger.fade(36) } else { c.accent_soft });
            }
            let col = if !e.enabled {
                c.text_disabled
            } else if e.danger {
                c.danger
            } else {
                c.text
            };
            let mut x = ir.x + px(9);
            if has_icons {
                let icon = if self.checked == Some(k) { Some(Icon::Check) } else { e.icon };
                if let Some(i) = icon {
                    let ic = if self.checked == Some(k) { c.accent } else if e.enabled && !e.danger { c.text_dim } else { col };
                    p.icon(i, Rect::new(x, ir.y, t.icon_size, ir.h), t.icon_size, ic);
                }
                x += t.icon_size + px(9);
            }
            let b = TextRole::Body.baseline_in(t, ir.y, ir.h);
            p.text_elided(TextRole::Body, x, b, &e.text, ir.right() - x - px(8), col);
            if let Some(s) = &e.shortcut {
                let w = ceil(TextRole::Small.measure(t, s)) as i32;
                let b = TextRole::Small.baseline_in(t, ir.y, ir.h);
                p.text(TextRole::Small, ir.right() - px(10) - w, b, s, c.text_dim);
            }
        }
    }
}

/// A small text bubble shown after hovering a widget that has a tooltip.
pub(crate) struct Tooltip {
    pub text: String,
    pub rect: Rect,
    /// `TIP_BLUR` and the text inset at the theme's scale.
    blur: i32,
    inset: i32,
}

impl Tooltip {
    pub fn new(t: &Theme, text: &str, anchor: Rect, win: Size) -> Tooltip {
        let px = |v: i32| t.px(v);
        let w = ceil(TextRole::Small.measure(t, text)) as i32 + px(20);
        let h = TextRole::Small.line_height(t) + px(10);
        let mut x = anchor.x + (anchor.w - w) / 2;
        let mut y = anchor.bottom() + px(6);
        if y + h > win.h - px(2) {
            y = anchor.y - px(6) - h;
        }
        x = x.min(win.w - px(4) - w).max(px(4));
        y = y.max(px(2));
        Tooltip { text: String::from(text), rect: Rect::new(x, y, w, h), blur: px(TIP_BLUR), inset: px(10) }
    }

    pub fn paint_bounds(&self) -> Rect {
        // Shadow: offset 2 units down, blurred 6 units.
        self.rect.outset(self.blur + self.blur / 2)
    }

    pub fn paint(&self, p: &mut Painter<'_, '_>) {
        let c = p.t.colors;
        let r5 = p.t.pxf(5.0);
        let sh = p.shadows.get(r5, self.blur);
        p.c.draw_shadow(sh, self.rect.translate(0, p.t.px(2)), Color::rgba(0, 0, 0, 40));
        p.c.fill_rounded_rect(self.rect, r5, c.tooltip);
        let b = TextRole::Small.baseline_in(p.t, self.rect.y, self.rect.h);
        p.text(TextRole::Small, self.rect.x + self.inset, b, &self.text, c.on_tooltip);
    }
}
