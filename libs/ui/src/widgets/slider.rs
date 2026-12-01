//! Horizontal slider.

use vibe_gfx::{Color, Rect};

use super::{Action, State, WCx, WEvent};
use crate::event::{Key, MouseButton};
use crate::math::{iround, round};
use crate::paint::Painter;
use crate::theme::Theme;

pub(crate) struct Slider {
    pub value: f32,
    pub min: f32,
    pub max: f32,
    /// Snap step (0 = continuous).
    pub step: f32,
}

const KNOB_R: f32 = 8.0;

impl Slider {
    fn span(&self) -> f32 {
        let s = self.max - self.min;
        if s > 0.0 { s } else { 1.0 }
    }

    fn frac(&self) -> f32 {
        ((self.value - self.min) / self.span()).clamp(0.0, 1.0)
    }

    fn track(t: &Theme, r: Rect) -> (f32, f32) {
        let k = t.pxf(KNOB_R + 1.0);
        (r.x as f32 + k, r.right() as f32 - k)
    }

    pub fn clamp_value(&self, v: f32) -> f32 {
        let mut v = v.clamp(self.min.min(self.max), self.max.max(self.min));
        if self.step > 0.0 {
            v = self.min + round((v - self.min) / self.step) * self.step;
            v = v.clamp(self.min.min(self.max), self.max.max(self.min));
        }
        v
    }

    fn set(&mut self, v: f32, cx: &mut WCx<'_>) {
        let v = self.clamp_value(v);
        if v != self.value {
            self.value = v;
            cx.action(Action::Value(v));
            cx.repaint();
        }
    }

    fn set_from_x(&mut self, x: i32, cx: &mut WCx<'_>) {
        let (a, b) = Self::track(cx.t, cx.rect);
        let f = ((x as f32 - a) / (b - a).max(1.0)).clamp(0.0, 1.0);
        self.set(self.min + f * self.span(), cx);
    }

    pub fn paint(&self, p: &mut Painter<'_, '_>, r: Rect, s: State) {
        let c = p.t.colors;
        let (a, b) = Self::track(p.t, r);
        let f = |v: f32| p.t.pxf(v);
        let (two, kr) = (p.t.px(2), f(KNOB_R));
        let cy = r.y + r.h / 2;
        let kx = a + (b - a) * self.frac();
        let tr = Rect::new(r.x + two, cy - two, r.w - 2 * two, 2 * two);
        let bg = if p.t.dark { c.control_hover } else { c.control_pressed };
        p.c.fill_rounded_rect(tr, two as f32, bg);
        let fill = if s.enabled { c.accent } else { c.text_disabled };
        let fw = iround(kx) - tr.x;
        if fw > 0 {
            p.c.fill_rounded_rect(Rect::new(tr.x, tr.y, fw, tr.h), two as f32, fill);
        }
        let ky = cy as f32;
        // Knob: soft shadow, accent rim, light centre that grows a halo on hover.
        if s.hover > 0 && s.enabled {
            p.c.fill_circle(kx, ky, f(KNOB_R + 4.0), c.accent.fade(s.hover / 6));
        }
        p.c.fill_circle(kx, ky + f(0.7), f(KNOB_R + 0.6), Color::rgba(0, 0, 0, if p.t.dark { 70 } else { 34 }));
        p.c.fill_circle(kx, ky, kr, fill);
        let inner = if p.t.dark { Color::hex(0xF2F6F6) } else { Color::WHITE };
        p.c.fill_circle(kx, ky, if s.pressed { f(KNOB_R - 3.4) } else { f(KNOB_R - 2.2) }, inner);
        if s.focused && s.ring {
            let d = 2 * kr as i32;
            let k = Rect::new(iround(kx - kr), iround(ky - kr), d, d);
            p.focus_ring(k, kr);
        }
    }

    pub fn event(&mut self, e: &WEvent<'_>, cx: &mut WCx<'_>) -> bool {
        let fine = if self.step > 0.0 { self.step } else { self.span() / 100.0 };
        match *e {
            WEvent::Down { pos, button: MouseButton::Left, .. } => {
                self.set_from_x(pos.x, cx);
                cx.repaint();
                true
            }
            WEvent::Move { pos, captured: true } => {
                self.set_from_x(pos.x, cx);
                true
            }
            WEvent::Up { .. } => {
                cx.repaint();
                true
            }
            WEvent::Key { key, .. } => {
                let v = match key {
                    Key::Left | Key::Down => self.value - fine,
                    Key::Right | Key::Up => self.value + fine,
                    Key::PageDown => self.value - self.span() / 10.0,
                    Key::PageUp => self.value + self.span() / 10.0,
                    Key::Home => self.min,
                    Key::End => self.max,
                    _ => return false,
                };
                self.set(v, cx);
                true
            }
            _ => false,
        }
    }
}
