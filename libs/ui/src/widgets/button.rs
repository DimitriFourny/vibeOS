//! Buttons, checkboxes and toggle switches.

use alloc::string::String;

use vibe_gfx::{Color, Rect, Size};

use super::{hover_mix, Action, ButtonStyle, State, WCx, WEvent};
use crate::anim::Anim;
use crate::event::{Key, MouseButton};
use crate::icons::Icon;
use crate::math::{ceil, iround};
use crate::paint::{Painter, TextRole};
use crate::theme::Theme;

/// Gap between an icon and its text.
const ICON_GAP: i32 = 7;

pub(crate) struct Button {
    pub text: String,
    pub icon: Option<Icon>,
    pub style: ButtonStyle,
    /// Activated by Enter anywhere in the window.
    pub is_default: bool,
    /// Activated by Escape anywhere in the window.
    pub is_cancel: bool,
}

impl Button {
    pub fn measure(&self, t: &Theme) -> Size {
        let h = t.control_height;
        if self.text.is_empty() {
            return Size::new(h, h);
        }
        let mut w = ceil(TextRole::Body.measure(t, &self.text)) as i32 + 2 * t.control_padding;
        if self.icon.is_some() {
            w += t.icon_size + t.px(ICON_GAP - 4);
        }
        if self.style != ButtonStyle::Flat {
            w = w.max(t.px(80));
        }
        Size::new(w, h)
    }

    fn colors(&self, t: &Theme, s: State) -> (Color, Color) {
        let c = &t.colors;
        if !s.enabled {
            let bg = if self.style == ButtonStyle::Flat { Color::TRANSPARENT } else { c.control.fade(150) };
            return (bg, c.text_disabled);
        }
        let (base, hover, pressed, fg) = match self.style {
            ButtonStyle::Primary => (c.accent, c.accent_hover, c.accent_pressed, c.on_accent),
            ButtonStyle::Secondary => (c.control, c.control_hover, c.control_pressed, c.text),
            ButtonStyle::Destructive => (c.danger, c.danger_hover, c.danger_hover.lerp(Color::BLACK, 30), c.on_danger),
            ButtonStyle::Flat => (Color::TRANSPARENT, c.hover, c.pressed, c.text),
        };
        let bg = if s.pressed { pressed } else { hover_mix(base, hover, s.hover) };
        (bg, fg)
    }

    pub fn paint(&self, p: &mut Painter<'_, '_>, r: Rect, s: State) {
        let (bg, fg) = self.colors(p.t, s);
        let rad = p.t.radius;
        if bg.0 != 0 {
            p.c.fill_rounded_rect(r, rad, bg);
        }
        let isz = p.t.icon_size;
        if self.text.is_empty() {
            if let Some(i) = self.icon {
                p.icon(i, r, isz, fg);
            }
        } else {
            let tw = TextRole::Body.measure(p.t, &self.text);
            let iw = if self.icon.is_some() { isz + p.t.px(ICON_GAP) } else { 0 };
            let total = tw + iw as f32;
            let mut x = r.x + iround((r.w as f32 - total) * 0.5).max(p.t.control_padding / 2);
            if let Some(i) = self.icon {
                p.icon(i, Rect::new(x, r.y, isz, r.h), isz, fg);
                x += iw;
            }
            let b = TextRole::Body.baseline_in(p.t, r.y, r.h);
            p.text_elided(TextRole::Body, x, b, &self.text, r.right() - x - p.t.px(4), fg);
        }
        if s.focused && s.ring {
            p.focus_ring(r, rad);
        }
    }

    pub fn event(&mut self, e: &WEvent<'_>, cx: &mut WCx<'_>) -> bool {
        match *e {
            WEvent::Down { button: MouseButton::Left, .. } => true,
            WEvent::Up { pos, button: MouseButton::Left } => {
                if cx.rect.contains(pos) {
                    cx.action(Action::Click);
                }
                true
            }
            WEvent::Key { key: Key::Enter | Key::Char(' '), mods } if !mods.ctrl && !mods.alt => {
                cx.action(Action::Click);
                true
            }
            _ => false,
        }
    }
}

/// A checkbox (`switch == false`) or a toggle switch.
pub(crate) struct Check {
    pub text: String,
    pub checked: bool,
    pub switch: bool,
    /// 0 = off, 255 = on (animated).
    pub anim: Anim,
}

const BOX: i32 = 18;
const TRACK_W: i32 = 36;
const TRACK_H: i32 = 20;

impl Check {
    pub fn new(text: &str, checked: bool, switch: bool) -> Check {
        Check { text: String::from(text), checked, switch, anim: Anim::new(if checked { 255 } else { 0 }) }
    }

    fn indicator(&self, t: &Theme) -> Size {
        if self.switch { Size::new(t.px(TRACK_W), t.px(TRACK_H)) } else { Size::new(t.px(BOX), t.px(BOX)) }
    }

    pub fn measure(&self, t: &Theme) -> Size {
        let ind = self.indicator(t);
        let lh = TextRole::Body.line_height(t);
        let h = ind.h.max(lh).max(t.px(24));
        if self.text.is_empty() {
            return Size::new(ind.w, h);
        }
        Size::new(ind.w + t.px(9) + ceil(TextRole::Body.measure(t, &self.text)) as i32, h)
    }

    pub fn set(&mut self, on: bool, now: u64) -> bool {
        if self.checked == on {
            return false;
        }
        self.checked = on;
        self.anim.set(if on { 255 } else { 0 }, now, if self.switch { 150 } else { 110 })
    }

    pub fn paint(&self, p: &mut Painter<'_, '_>, r: Rect, s: State) {
        let ind = self.indicator(p.t);
        let ir = Rect::new(r.x, r.y + (r.h - ind.h) / 2, ind.w, ind.h);
        let t = self.anim.value(p.now);
        let c = p.t.colors;
        let th = ind.h;
        if self.switch {
            let off = if p.t.dark { c.control_hover } else { c.border_strong };
            let on = if s.hover > 0 && s.enabled { hover_mix(c.accent, c.accent_hover, s.hover) } else { c.accent };
            let mut track = off.lerp(on, t);
            if !s.enabled {
                track = track.fade(110);
            }
            p.c.fill_rounded_rect(ir, th as f32 * 0.5, track);
            let x0 = (ir.x + th / 2) as f32;
            let x1 = (ir.right() - th / 2) as f32;
            let kx = x0 + (x1 - x0) * t as f32 / 255.0;
            let ky = ir.y as f32 + th as f32 * 0.5;
            let knob = if p.t.dark { Color::hex(0xF2F6F6) } else { Color::WHITE };
            let f = |v: f32| p.t.pxf(v);
            p.c.fill_circle(kx, ky + f(0.6), f(8.2), Color::rgba(0, 0, 0, 40));
            p.c.fill_circle(kx, ky, f(7.5), if s.enabled { knob } else { knob.fade(200) });
            if s.focused && s.ring {
                p.focus_ring(ir, th as f32 * 0.5);
            }
        } else {
            let rad = p.t.pxf(4.5);
            let border = if s.enabled { hover_mix(c.border_strong, c.accent, s.hover / 2) } else { c.border };
            p.panel(ir, rad, c.input, border);
            if t > 0 {
                let fill = if s.enabled { hover_mix(c.accent, c.accent_hover, s.hover) } else { c.text_disabled };
                p.c.fill_rounded_rect(ir, rad, fill.fade(t));
                p.icon(Icon::Check, ir, p.t.px(14), c.on_accent.fade(t));
            }
            if s.focused && s.ring {
                p.focus_ring(ir, rad);
            }
        }
        if !self.text.is_empty() {
            let x = ir.right() + p.t.px(9);
            let col = if s.enabled { c.text } else { c.text_disabled };
            let b = TextRole::Body.baseline_in(p.t, r.y, r.h);
            p.text_elided(TextRole::Body, x, b, &self.text, r.right() - x, col);
        }
    }

    fn toggle(&mut self, cx: &mut WCx<'_>) {
        let on = !self.checked;
        if self.set(on, cx.now) {
            cx.animate();
        }
        cx.action(Action::Toggle(on));
        cx.repaint();
    }

    pub fn event(&mut self, e: &WEvent<'_>, cx: &mut WCx<'_>) -> bool {
        match *e {
            WEvent::Down { button: MouseButton::Left, .. } => true,
            WEvent::Up { pos, button: MouseButton::Left } => {
                if cx.rect.contains(pos) {
                    self.toggle(cx);
                }
                true
            }
            WEvent::Key { key: Key::Char(' '), mods } if !mods.ctrl => {
                self.toggle(cx);
                true
            }
            _ => false,
        }
    }
}
