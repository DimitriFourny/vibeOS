//! Linear gradients (any angle, any number of stops).

use crate::color::{mul_alpha, Color};
use crate::geom::{PointF, Rect};
use crate::math::{clamp01, to_i32};
use crate::span::{blend_over_span, paint_solid};
use crate::surface::Canvas;

/// One color stop: `pos` in `[0, 1]` along the gradient line.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GradientStop {
    /// Position along the gradient (0 = start point, 1 = end point).
    pub pos: f32,
    /// Color at that position.
    pub color: Color,
}

impl GradientStop {
    /// Creates a stop.
    pub const fn new(pos: f32, color: Color) -> GradientStop {
        GradientStop { pos, color }
    }
}

/// A linear gradient from `start` to `end` (local coordinates). Colors are clamped beyond the
/// ends. Stops must be sorted by position; interpolation happens in premultiplied space.
#[derive(Clone, Copy, Debug)]
pub struct LinearGradient<'a> {
    /// Point where the gradient has its first stop's color.
    pub start: PointF,
    /// Point where the gradient has its last stop's color.
    pub end: PointF,
    /// Color stops, sorted by `pos`.
    pub stops: &'a [GradientStop],
}

/// Resolution of the color lookup table.
const LUT: usize = 256;

impl LinearGradient<'_> {
    /// A top-to-bottom gradient over `r`.
    pub fn vertical(r: Rect, stops: &[GradientStop]) -> LinearGradient<'_> {
        LinearGradient {
            start: PointF::new(r.x as f32, r.y as f32),
            end: PointF::new(r.x as f32, r.bottom() as f32),
            stops,
        }
    }

    /// A left-to-right gradient over `r`.
    pub fn horizontal(r: Rect, stops: &[GradientStop]) -> LinearGradient<'_> {
        LinearGradient {
            start: PointF::new(r.x as f32, r.y as f32),
            end: PointF::new(r.right() as f32, r.y as f32),
            stops,
        }
    }

    fn color_at(&self, t: f32) -> u32 {
        let s = self.stops;
        let Some(first) = s.first() else { return 0 };
        if t <= first.pos || s.len() == 1 {
            return first.color.0;
        }
        for w in s.windows(2) {
            if t <= w[1].pos {
                let span = w[1].pos - w[0].pos;
                let f = if span > 1e-6 { clamp01((t - w[0].pos) / span) } else { 1.0 };
                let k = (f * 255.0 + 0.5) as u32;
                return mul_alpha(w[0].color.0, 255 - k) + mul_alpha(w[1].color.0, k);
            }
        }
        s[s.len() - 1].color.0
    }

    fn build_lut(&self) -> [u32; LUT] {
        let mut lut = [0u32; LUT];
        for (i, v) in lut.iter_mut().enumerate() {
            *v = self.color_at(i as f32 / (LUT - 1) as f32);
        }
        lut
    }
}

impl Canvas<'_> {
    /// Fills `r` with a linear gradient (source-over if any stop is translucent).
    pub fn fill_gradient(&mut self, r: Rect, g: &LinearGradient<'_>) {
        let d = self.clip_abs(r);
        if d.is_empty() || g.stops.is_empty() {
            return;
        }
        let lut = g.build_lut();
        let opaque = lut.iter().all(|&c| c >= 0xFF00_0000);
        let (ox, oy) = (self.origin.x as f32, self.origin.y as f32);
        let (sx, sy) = (g.start.x + ox, g.start.y + oy);
        let (vx, vy) = (g.end.x - g.start.x, g.end.y - g.start.y);
        let len2 = vx * vx + vy * vy;
        if !(len2 > 1e-12) || !len2.is_finite() || !sx.is_finite() || !sy.is_finite() {
            let c = lut[0];
            for y in d.y..d.bottom() {
                paint_solid(self.row_mut(y, d.x, d.right()), c);
            }
            return;
        }
        // t(x, y) = ((p - start) · v) / |v|², scaled to LUT index in 16.16 fixed point.
        let scale = (LUT - 1) as f32 * 65536.0 / len2;
        let dt = to_i32(vx * scale);
        let max_t = ((LUT - 1) << 16) as i32;
        let mut buf = [0u32; 256];
        for y in d.y..d.bottom() {
            let fy = y as f32 + 0.5;
            let fx = d.x as f32 + 0.5;
            let t0f = ((fx - sx) * vx + (fy - sy) * vy) * scale;
            let t0 = to_i32(t0f.clamp(-1e9, 1e9));
            let row = self.row_mut(y, d.x, d.right());
            if dt == 0 {
                let c = lut[(t0.clamp(0, max_t) >> 16) as usize];
                paint_solid(row, c);
                continue;
            }
            let mut t = t0 as i64;
            for chunk in row.chunks_mut(256) {
                let b = &mut buf[..chunk.len()];
                for v in b.iter_mut() {
                    *v = lut[(t.clamp(0, max_t as i64) >> 16) as usize];
                    t += dt as i64;
                }
                if opaque {
                    chunk.copy_from_slice(b);
                } else {
                    blend_over_span(chunk, b);
                }
            }
        }
    }

    /// Fills `r` with a gradient at `angle_deg` degrees (0 = left→right, 90 = top→bottom),
    /// spanning the rectangle corner to corner along that direction.
    pub fn fill_gradient_angle(&mut self, r: Rect, angle_deg: f32, stops: &[GradientStop]) {
        let (s, c) = crate::math::sin_cos(angle_deg * (core::f32::consts::PI / 180.0));
        let (cx, cy) = (r.x as f32 + r.w as f32 * 0.5, r.y as f32 + r.h as f32 * 0.5);
        // Half-length so the gradient reaches the far corners.
        let half = (r.w as f32 * c.abs() + r.h as f32 * s.abs()) * 0.5;
        let g = LinearGradient {
            start: PointF::new(cx - c * half, cy - s * half),
            end: PointF::new(cx + c * half, cy + s * half),
            stops,
        };
        self.fill_gradient(r, &g);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Surface;

    #[test]
    fn vertical_endpoints() {
        let mut s = Surface::new(4, 256);
        let stops = [GradientStop::new(0.0, Color::BLACK), GradientStop::new(1.0, Color::WHITE)];
        let b = s.bounds();
        s.canvas().fill_gradient(b, &LinearGradient::vertical(b, &stops));
        assert_eq!(s.pixel(0, 0), Some(0xFF00_0000));
        assert!(s.pixel(3, 255).unwrap() & 0xFF >= 0xFD);
        let mid = s.pixel(2, 128).unwrap() & 0xFF;
        assert!((125..=131).contains(&mid), "{mid}");
        // Monotonic.
        let mut last = 0;
        for y in 0..256 {
            let v = s.pixel(1, y).unwrap() & 0xFF;
            assert!(v >= last);
            last = v;
        }
    }

    #[test]
    fn angled_and_degenerate() {
        let stops = [
            GradientStop::new(0.0, Color::RED),
            GradientStop::new(0.5, Color::rgba(0, 255, 0, 128)),
            GradientStop::new(1.0, Color::BLUE),
        ];
        let mut s = Surface::new(64, 32);
        let mut c = s.canvas();
        c.fill_gradient_angle(Rect::new(0, 0, 64, 32), 30.0, &stops);
        c.fill_gradient_angle(Rect::new(-10, -10, 1000, 1000), f32::NAN, &stops);
        let g = LinearGradient { start: PointF::new(1e30, 0.0), end: PointF::new(-1e30, 0.0), stops: &stops };
        c.fill_gradient(Rect::new(0, 0, 64, 32), &g);
        let g = LinearGradient { start: PointF::new(3.0, 3.0), end: PointF::new(3.0, 3.0), stops: &stops };
        c.fill_gradient(Rect::new(0, 0, 64, 32), &g);
        c.fill_gradient(Rect::new(0, 0, 64, 32), &LinearGradient { stops: &[], ..g });
        assert_eq!(s.pixel(5, 5), Some(Color::RED.0));
        let mut s = Surface::new(300, 2);
        let st = [GradientStop::new(0.0, Color::BLACK), GradientStop::new(1.0, Color::WHITE)];
        s.canvas().fill_gradient_angle(Rect::new(0, 0, 300, 2), 0.0, &st);
        assert!(s.pixel(0, 0).unwrap() & 0xFF <= 1);
        assert!(s.pixel(299, 0).unwrap() & 0xFF >= 254);
    }
}
