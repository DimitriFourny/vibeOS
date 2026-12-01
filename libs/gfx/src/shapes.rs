//! Anti-aliased shapes: rounded rectangles, ellipses/circles and thick lines.
//!
//! Coverage comes from signed distance functions evaluated at pixel centers
//! (`coverage = clamp(0.5 - distance)`), which gives a one-pixel-wide anti-aliasing ramp.
//! Only edge pixels evaluate the distance function; interiors go through the solid span
//! fast path, so large shapes cost about as much as a plain `fill_rect`.

use crate::color::Color;
use crate::geom::{PointF, Rect};
use crate::math::{ceil, clamp01, cov_to_u8, floor, sqrt, to_i32};
use crate::color::mul_alpha;
use crate::span::{blend_px, paint_solid};
use crate::surface::Canvas;

/// Corner radii of a rounded rectangle, in pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Radii {
    /// Top-left.
    pub tl: f32,
    /// Top-right.
    pub tr: f32,
    /// Bottom-right.
    pub br: f32,
    /// Bottom-left.
    pub bl: f32,
}

impl Radii {
    /// The same radius on every corner.
    pub const fn all(r: f32) -> Radii {
        Radii { tl: r, tr: r, br: r, bl: r }
    }

    /// Rounded top corners only (e.g. a title bar).
    pub const fn top(r: f32) -> Radii {
        Radii { tl: r, tr: r, br: 0.0, bl: 0.0 }
    }

    /// Rounded bottom corners only.
    pub const fn bottom(r: f32) -> Radii {
        Radii { tl: 0.0, tr: 0.0, br: r, bl: r }
    }

    /// Radii clamped to `[0, min(w, h) / 2]` (NaN becomes 0).
    fn clamped(self, w: f32, h: f32) -> Radii {
        let m = (w.min(h) * 0.5).max(0.0);
        let c = |r: f32| r.max(0.0).min(m);
        Radii { tl: c(self.tl), tr: c(self.tr), br: c(self.br), bl: c(self.bl) }
    }

    fn shrink(self, d: f32) -> Radii {
        Radii { tl: (self.tl - d).max(0.0), tr: (self.tr - d).max(0.0), br: (self.br - d).max(0.0), bl: (self.bl - d).max(0.0) }
    }
}

impl From<f32> for Radii {
    fn from(r: f32) -> Radii {
        Radii::all(r)
    }
}

/// A rounded rectangle prepared for distance queries (absolute float coordinates).
#[derive(Clone, Copy)]
struct RRect {
    cx: f32,
    cy: f32,
    hw: f32,
    hh: f32,
    r: Radii,
}

impl RRect {
    fn new(x0: f32, y0: f32, x1: f32, y1: f32, r: Radii) -> RRect {
        let (w, h) = ((x1 - x0).max(0.0), (y1 - y0).max(0.0));
        RRect { cx: (x0 + x1) * 0.5, cy: (y0 + y1) * 0.5, hw: w * 0.5, hh: h * 0.5, r: r.clamped(w, h) }
    }

    /// Signed distance from `(px, py)` to the outline (negative inside).
    #[inline]
    fn sdf(&self, px: f32, py: f32) -> f32 {
        let dx = px - self.cx;
        let dy = py - self.cy;
        let r = match (dx < 0.0, dy < 0.0) {
            (true, true) => self.r.tl,
            (false, true) => self.r.tr,
            (false, false) => self.r.br,
            (true, false) => self.r.bl,
        };
        let qx = dx.abs() - (self.hw - r);
        let qy = dy.abs() - (self.hh - r);
        if qx > 0.0 && qy > 0.0 { sqrt(qx * qx + qy * qy) - r } else { qx.max(qy) - r }
    }

    #[inline]
    fn coverage(&self, px: f32, py: f32) -> f32 {
        clamp01(0.5 - self.sdf(px, py))
    }

    /// The columns `[a, b)` of `x0..x1` on the row of pixel-centre `py` where [`RRect::sdf`]
    /// does not depend on x (the straight top or bottom edge): there `qx <= min(qy, 0)`, so
    /// `sdf` is exactly `qy - r` for every column. Empty when the two corners of this side
    /// differ. Checked with the very same float operations as `sdf` at both ends; `qx` is
    /// monotonic in the distance to the centre, so every column in between qualifies too.
    fn flat_cols(&self, py: f32, x0: i32, x1: i32) -> (i32, i32) {
        let dy = py - self.cy;
        let (rl, rr) = if dy < 0.0 { (self.r.tl, self.r.tr) } else { (self.r.bl, self.r.br) };
        if rl != rr {
            return (x0, x0);
        }
        let r = rl;
        let lim = (dy.abs() - (self.hh - r)).min(0.0);
        let flat = |x: i32| (x as f32 + 0.5 - self.cx).abs() - (self.hw - r) <= lim;
        let reach = self.hw - r + lim;
        if !(reach >= 0.0) {
            return (x0, x0);
        }
        let mut a = to_i32(ceil(self.cx - reach - 0.5)).max(x0);
        let mut b = to_i32(floor(self.cx + reach - 0.5)).min(x1 - 1);
        while a <= b && !flat(a) {
            a += 1;
        }
        while b >= a && !flat(b) {
            b -= 1;
        }
        if a > b { (x0, x0) } else { (a, b + 1) }
    }
}

/// Signed distance to an ellipse (exact for circles, first-order approximation otherwise).
#[inline]
fn ellipse_sdf(dx: f32, dy: f32, rx: f32, ry: f32) -> f32 {
    let nx = dx / rx;
    let ny = dy / ry;
    let l = sqrt(nx * nx + ny * ny);
    if l < 1e-6 {
        return -rx.min(ry);
    }
    let gx = nx / (rx * l);
    let gy = ny / (ry * l);
    let g = sqrt(gx * gx + gy * gy);
    (l - 1.0) / g
}

/// Half-width of the ellipse `(rx, ry)` at vertical offset `dy` (0 when outside).
#[inline]
fn ellipse_half_width(dy: f32, rx: f32, ry: f32) -> f32 {
    if rx <= 0.0 || ry <= 0.0 || dy.abs() >= ry {
        return 0.0;
    }
    let t = dy / ry;
    rx * sqrt(1.0 - t * t)
}

impl Canvas<'_> {
    /// Visits absolute pixels `(x0..x1, y)` inside the clip, painting `c` with `cov(px, py)`.
    #[inline]
    fn aa_span<F: Fn(f32, f32) -> f32>(&mut self, y: i32, x0: i32, x1: i32, c: u32, cov: &F) {
        let x0 = x0.max(self.clip.x);
        let x1 = x1.min(self.clip.right());
        if x0 >= x1 {
            return;
        }
        let fy = y as f32 + 0.5;
        let row = self.row_mut(y, x0, x1);
        for (i, p) in row.iter_mut().enumerate() {
            let a = cov_to_u8(cov((x0 + i as i32) as f32 + 0.5, fy));
            if a != 0 {
                blend_px(p, c, a);
            }
        }
    }

    #[inline]
    fn solid_span(&mut self, y: i32, x0: i32, x1: i32, c: u32) {
        let x0 = x0.max(self.clip.x);
        let x1 = x1.min(self.clip.right());
        if x0 < x1 {
            paint_solid(self.row_mut(y, x0, x1), c);
        }
    }

    /// Fills `r` with anti-aliased rounded corners.
    pub fn fill_rounded_rect(&mut self, r: Rect, radii: impl Into<Radii>, c: Color) {
        let a = self.to_abs(r);
        let rows = a.intersect(&self.clip);
        if rows.is_empty() || c.0 == 0 {
            return;
        }
        let rr = RRect::new(a.x as f32, a.y as f32, a.right() as f32, a.bottom() as f32, radii.into());
        let (top_l, top_r) = (to_i32(ceil(rr.r.tl)), to_i32(ceil(rr.r.tr)));
        let (bot_l, bot_r) = (to_i32(ceil(rr.r.bl)), to_i32(ceil(rr.r.br)));
        for y in rows.y..rows.bottom() {
            let fy = y as f32 + 0.5;
            let lz = if fy < a.y as f32 + rr.r.tl { top_l } else if fy > a.bottom() as f32 - rr.r.bl { bot_l } else { 0 };
            let rz = if fy < a.y as f32 + rr.r.tr { top_r } else if fy > a.bottom() as f32 - rr.r.br { bot_r } else { 0 };
            let (mut l1, mut r0) = (a.x.saturating_add(lz), a.right().saturating_sub(rz));
            if l1 > r0 {
                l1 = a.right();
                r0 = a.right();
            }
            let cov = |px: f32, py: f32| rr.coverage(px, py);
            if lz > 0 || l1 == r0 {
                self.aa_span(y, a.x, l1, c.0, &cov);
            }
            self.solid_span(y, l1, r0, c.0);
            if rz > 0 {
                self.aa_span(y, r0, a.right(), c.0, &cov);
            }
        }
    }

    /// Strokes the outline of a rounded rectangle; the stroke of `width` pixels lies inside `r`.
    pub fn stroke_rounded_rect(&mut self, r: Rect, radii: impl Into<Radii>, width: f32, c: Color) {
        let a = self.to_abs(r);
        let rows = a.intersect(&self.clip);
        if rows.is_empty() || c.0 == 0 || !(width > 0.0) {
            return;
        }
        let (x0, y0, x1, y1) = (a.x as f32, a.y as f32, a.right() as f32, a.bottom() as f32);
        let outer = RRect::new(x0, y0, x1, y1, radii.into());
        let w = width.min(outer.hw.min(outer.hh));
        let inner = RRect::new(x0 + w, y0 + w, x1 - w, y1 - w, outer.r.shrink(w));
        let cov = |px: f32, py: f32| clamp01(outer.coverage(px, py) - inner.coverage(px, py));
        let band = to_i32(ceil(w)) + 1;
        let top_band = y0 + w + outer.r.tl.max(outer.r.tr);
        let bot_band = y1 - w - outer.r.bl.max(outer.r.br);
        for y in rows.y..rows.bottom() {
            let fy = y as f32;
            if fy >= top_band && fy + 1.0 <= bot_band && a.w > 2 * band {
                // Straight section: only the left and right borders have coverage.
                self.aa_span(y, a.x, a.x + band, c.0, &cov);
                self.aa_span(y, a.right() - band, a.right(), c.0, &cov);
            } else {
                // Top / bottom rows: between the corners coverage depends on y only, so it
                // is computed once and painted as a solid span (same pixels as per-pixel).
                let py = fy + 0.5;
                let (o0, o1) = outer.flat_cols(py, a.x, a.right());
                let (i0, i1) = inner.flat_cols(py, a.x, a.right());
                let (f0, f1) = (o0.max(i0).max(self.clip.x), o1.min(i1).min(self.clip.right()));
                if f0 < f1 {
                    self.aa_span(y, a.x, f0, c.0, &cov);
                    let k = cov_to_u8(cov(f0 as f32 + 0.5, py));
                    if k != 0 {
                        paint_solid(self.row_mut(y, f0, f1), mul_alpha(c.0, k));
                    }
                    self.aa_span(y, f1, a.right(), c.0, &cov);
                } else {
                    self.aa_span(y, a.x, a.right(), c.0, &cov);
                }
            }
        }
    }

    /// Fills an anti-aliased ellipse centred on `(cx, cy)` (local, sub-pixel) with radii
    /// `rx`, `ry`.
    pub fn fill_ellipse(&mut self, cx: f32, cy: f32, rx: f32, ry: f32, c: Color) {
        if !(rx > 0.0 && ry > 0.0) || c.0 == 0 || !cx.is_finite() || !cy.is_finite() {
            return;
        }
        let cx = cx + self.origin.x as f32;
        let cy = cy + self.origin.y as f32;
        let y0 = to_i32(floor(cy - ry - 1.0)).max(self.clip.y);
        let y1 = to_i32(ceil(cy + ry + 1.0)).min(self.clip.bottom());
        let cov = |px: f32, py: f32| clamp01(0.5 - ellipse_sdf(px - cx, py - cy, rx, ry));
        for y in y0..y1 {
            let dy = y as f32 + 0.5 - cy;
            let ho = ellipse_half_width(dy, rx + 1.0, ry + 1.0);
            if ho <= 0.0 {
                continue;
            }
            let hi = ellipse_half_width(dy, rx - 1.5, ry - 1.5);
            let xo0 = to_i32(floor(cx - ho));
            let xo1 = to_i32(ceil(cx + ho));
            if hi > 0.5 {
                let xi0 = to_i32(ceil(cx - hi));
                let xi1 = to_i32(floor(cx + hi));
                self.aa_span(y, xo0, xi0, c.0, &cov);
                self.solid_span(y, xi0, xi1, c.0);
                self.aa_span(y, xi1, xo1, c.0, &cov);
            } else {
                self.aa_span(y, xo0, xo1, c.0, &cov);
            }
        }
    }

    /// Strokes an ellipse outline (`width` pixels, centred on the ellipse).
    pub fn stroke_ellipse(&mut self, cx: f32, cy: f32, rx: f32, ry: f32, width: f32, c: Color) {
        if !(rx > 0.0 && ry > 0.0 && width > 0.0) || c.0 == 0 || !cx.is_finite() || !cy.is_finite() {
            return;
        }
        let cx = cx + self.origin.x as f32;
        let cy = cy + self.origin.y as f32;
        let hw = width * 0.5;
        let y0 = to_i32(floor(cy - ry - hw - 1.0)).max(self.clip.y);
        let y1 = to_i32(ceil(cy + ry + hw + 1.0)).min(self.clip.bottom());
        let cov = |px: f32, py: f32| {
            let d = ellipse_sdf(px - cx, py - cy, rx, ry);
            clamp01(hw + 0.5 - d.abs()).min(width)
        };
        for y in y0..y1 {
            let dy = y as f32 + 0.5 - cy;
            let ho = ellipse_half_width(dy, rx + hw + 1.0, ry + hw + 1.0);
            if ho <= 0.0 {
                continue;
            }
            let hi = ellipse_half_width(dy, rx - hw - 1.5, ry - hw - 1.5);
            let xo0 = to_i32(floor(cx - ho));
            let xo1 = to_i32(ceil(cx + ho));
            if hi > 0.5 {
                self.aa_span(y, xo0, to_i32(ceil(cx - hi)), c.0, &cov);
                self.aa_span(y, to_i32(floor(cx + hi)), xo1, c.0, &cov);
            } else {
                self.aa_span(y, xo0, xo1, c.0, &cov);
            }
        }
    }

    /// Fills an anti-aliased circle.
    pub fn fill_circle(&mut self, cx: f32, cy: f32, r: f32, c: Color) {
        self.fill_ellipse(cx, cy, r, r, c);
    }

    /// Strokes a circle outline (`width` pixels, centred on the radius).
    pub fn stroke_circle(&mut self, cx: f32, cy: f32, r: f32, width: f32, c: Color) {
        self.stroke_ellipse(cx, cy, r, r, width, c);
    }

    /// Draws an anti-aliased line of `width` pixels with round caps from `p0` to `p1`
    /// (local, sub-pixel coordinates). Pixel centers are at `.5`, so a crisp 1-px horizontal
    /// line goes through `y = n + 0.5`.
    pub fn draw_line(&mut self, p0: PointF, p1: PointF, width: f32, c: Color) {
        if c.0 == 0 {
            return;
        }
        let o = PointF::new(self.origin.x as f32, self.origin.y as f32);
        let a = PointF::new(p0.x + o.x, p0.y + o.y);
        let b = PointF::new(p1.x + o.x, p1.y + o.y);
        let clip = self.clip;
        let stride = self.stride;
        let px = &mut *self.px;
        capsule(a, b, width, clip, &mut |x, y, cov| {
            blend_px(&mut px[y as usize * stride + x as usize], c.0, cov);
        });
    }
}

/// Rasterizes a round-capped segment of `width`, calling `f(x, y, coverage)` for every pixel
/// inside `clip` with non-zero coverage (each pixel at most once).
pub(crate) fn capsule(a: PointF, b: PointF, width: f32, clip: Rect, f: &mut dyn FnMut(i32, i32, u32)) {
    if !(width > 0.0) || ![a.x, a.y, b.x, b.y, width].iter().all(|v| v.is_finite()) {
        return;
    }
    let hw = width * 0.5;
    let reach = hw + 0.5; // coverage support radius
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    let len2 = dx * dx + dy * dy;
    let inv_len2 = if len2 > 1e-12 { 1.0 / len2 } else { 0.0 };
    let len = sqrt(len2);
    let peak = width.min(1.0);
    let y0 = to_i32(floor(a.y.min(b.y) - reach)).max(clip.y);
    let y1 = to_i32(ceil(a.y.max(b.y) + reach)).min(clip.bottom());
    for y in y0..y1 {
        let fy = y as f32 + 0.5;
        // x-interval of the capsule on this row: union of both end disks and the strip.
        let mut lo = f32::INFINITY;
        let mut hi = f32::NEG_INFINITY;
        for p in [a, b] {
            let t = fy - p.y;
            if t.abs() < reach {
                let h = sqrt(reach * reach - t * t);
                lo = lo.min(p.x - h);
                hi = hi.max(p.x + h);
            }
        }
        if len > 1e-6 && dy.abs() > 1e-6 {
            // Perpendicular distance |(-dy, dx)·(p - a)| / len < reach.
            let k = dx * (fy - a.y);
            let s0 = (k - reach * len) / dy; // solving -dy*(x-ax) + k = ±reach*len
            let s1 = (k + reach * len) / dy;
            let (mut slo, mut shi) = (a.x + s0.min(s1), a.x + s0.max(s1));
            // Projection parameter within [0, 1].
            if dx.abs() > 1e-6 {
                let t0 = (0.0 - (fy - a.y) * dy) / dx + a.x;
                let t1 = (len2 - (fy - a.y) * dy) / dx + a.x;
                slo = slo.max(t0.min(t1));
                shi = shi.min(t0.max(t1));
            } else if !((fy - a.y) * dy >= 0.0 && (fy - a.y) * dy <= len2) {
                slo = f32::INFINITY;
            }
            if slo < shi {
                lo = lo.min(slo);
                hi = hi.max(shi);
            }
        }
        if !(lo < hi) {
            continue;
        }
        let x0 = to_i32(floor(lo - 0.5)).max(clip.x);
        let x1 = to_i32(ceil(hi + 0.5)).min(clip.right());
        for x in x0..x1 {
            let fx = x as f32 + 0.5;
            let t = clamp01(((fx - a.x) * dx + (fy - a.y) * dy) * inv_len2);
            let ex = fx - (a.x + t * dx);
            let ey = fy - (a.y + t * dy);
            let d = sqrt(ex * ex + ey * ey);
            let cov = cov_to_u8((reach - d).min(peak));
            if cov != 0 {
                f(x, y, cov);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Point, Surface};
    use crate::math::to_i32;

    fn coverage_sum(s: &Surface) -> f64 {
        s.pixels().iter().map(|p| (p >> 24) as f64 / 255.0).sum()
    }

    #[test]
    fn rounded_rect_area() {
        for r in [0.0f32, 3.0, 10.0, 40.0] {
            let mut s = Surface::new(120, 100);
            s.canvas().fill_rounded_rect(Rect::new(10, 10, 100, 80), r, Color::WHITE);
            let rr = r.min(40.0);
            let want = 100.0 * 80.0 - (4.0 - core::f64::consts::PI) * (rr as f64).powi(2);
            let got = coverage_sum(&s);
            assert!((got - want).abs() < 2.0 + want * 0.002, "r={r} got={got} want={want}");
            // Nothing outside the rect.
            assert_eq!(s.pixel(9, 50), Some(0));
            assert_eq!(s.pixel(110, 50), Some(0));
        }
    }

    #[test]
    fn stroke_rect_area() {
        let mut s = Surface::new(120, 100);
        s.canvas().stroke_rounded_rect(Rect::new(10, 10, 100, 80), 0.0, 2.0, Color::WHITE);
        let want = 100.0 * 80.0 - 96.0 * 76.0;
        let got = coverage_sum(&s);
        assert!((got - want).abs() < 1.0, "{got} {want}");
        let mut s = Surface::new(120, 100);
        s.canvas().stroke_rounded_rect(Rect::new(10, 10, 100, 80), 12.0, 1.5, Color::WHITE);
        let got = coverage_sum(&s);
        // Perimeter of the rounded rect (centre line) times width, roughly.
        let p = 2.0 * (100.0 + 80.0 - 4.0 * 12.0) + 2.0 * core::f64::consts::PI * (12.0 - 0.75);
        assert!((got - p * 1.5).abs() < p * 1.5 * 0.03, "{got} {}", p * 1.5);
    }

    /// The previous stroke loop, pixel by pixel (every row of the top/bottom bands evaluated
    /// in full): the solid-span fast path must give exactly these pixels.
    fn stroke_reference(cv: &mut Canvas<'_>, r: Rect, radii: Radii, width: f32, c: Color) {
        let a = cv.to_abs(r);
        let rows = a.intersect(&cv.clip);
        if rows.is_empty() || c.0 == 0 || !(width > 0.0) {
            return;
        }
        let (x0, y0, x1, y1) = (a.x as f32, a.y as f32, a.right() as f32, a.bottom() as f32);
        let outer = RRect::new(x0, y0, x1, y1, radii);
        let w = width.min(outer.hw.min(outer.hh));
        let inner = RRect::new(x0 + w, y0 + w, x1 - w, y1 - w, outer.r.shrink(w));
        let cov = |px: f32, py: f32| clamp01(outer.coverage(px, py) - inner.coverage(px, py));
        let band = to_i32(ceil(w)) + 1;
        let top_band = y0 + w + outer.r.tl.max(outer.r.tr);
        let bot_band = y1 - w - outer.r.bl.max(outer.r.br);
        let clip = cv.clip;
        for y in rows.y..rows.bottom() {
            let fy = y as f32;
            let straight = fy >= top_band && fy + 1.0 <= bot_band && a.w > 2 * band;
            for x in a.x.max(clip.x)..a.right().min(clip.right()) {
                if straight && x >= a.x + band && x < a.right() - band {
                    continue;
                }
                let k = cov_to_u8(cov(x as f32 + 0.5, fy + 0.5));
                if k != 0 {
                    blend_px(&mut cv.row_mut(y, x, x + 1)[0], c.0, k);
                }
            }
        }
    }

    #[test]
    fn stroke_fast_path_is_exact() {
        let mut seed = 0x9E37_79B9u32;
        let mut rnd = move |n: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed % n.max(1)
        };
        for i in 0..3000 {
            let (w, h) = (1 + rnd(300) as i32, 1 + rnd(120) as i32);
            let r = Rect::new(rnd(20) as i32 - 5, rnd(20) as i32 - 5, w, h);
            let rad = |k: u32| [0.0, 0.5, 1.0, 3.0, 9.5, 14.0, 18.0, 40.0][k as usize % 8];
            let radii = match i % 3 {
                0 => Radii::all(rad(rnd(8))),
                1 => Radii::top(rad(rnd(8))),
                _ => Radii { tl: rad(rnd(8)), tr: rad(rnd(8)), br: rad(rnd(8)), bl: rad(rnd(8)) },
            };
            let width = [1.0f32, 1.5, 2.0, 3.0, 0.75, 6.0][rnd(6) as usize];
            let col = [Color::WHITE, Color::rgba(20, 50, 52, 46), Color::rgba(255, 255, 255, 150)][rnd(3) as usize];
            let (sw, sh) = (w + 40, h + 40);
            let bg: alloc::vec::Vec<u32> = (0..sw * sh).map(|_| rnd(u32::MAX) | 0xFF00_0000).collect();
            let clip = if i % 4 == 0 { Rect::new(rnd(40) as i32, rnd(40) as i32, rnd(200) as i32, rnd(80) as i32) } else { Rect::new(0, 0, sw, sh) };
            let mut s1 = Surface::new(sw, sh);
            s1.pixels_mut().copy_from_slice(&bg);
            let mut s2 = Surface::new(sw, sh);
            s2.pixels_mut().copy_from_slice(&bg);
            {
                let mut c = s1.canvas();
                c.set_clip(clip);
                c.stroke_rounded_rect(r, radii, width, col);
            }
            {
                let mut c = s2.canvas();
                c.set_clip(clip);
                stroke_reference(&mut c, r, radii, width, col);
            }
            assert!(s1.pixels() == s2.pixels(), "case {i}: {r:?} {radii:?} w={width} clip={clip:?}");
        }
    }

    #[test]
    fn circle_area() {
        for r in [0.5f32, 2.0, 7.3, 30.0] {
            let mut s = Surface::new(80, 80);
            s.canvas().fill_circle(40.2, 39.7, r, Color::WHITE);
            let want = core::f64::consts::PI * (r as f64).powi(2);
            let got = coverage_sum(&s);
            assert!((got - want).abs() < 0.5 + want * 0.01, "r={r} got={got} want={want}");
        }
        let mut s = Surface::new(80, 80);
        s.canvas().fill_ellipse(40.0, 40.0, 30.0, 10.0, Color::WHITE);
        let want = core::f64::consts::PI * 300.0;
        assert!((coverage_sum(&s) - want).abs() < want * 0.01);
        let mut s = Surface::new(80, 80);
        s.canvas().stroke_circle(40.0, 40.0, 20.0, 2.0, Color::WHITE);
        let want = 2.0 * core::f64::consts::PI * 20.0 * 2.0;
        assert!((coverage_sum(&s) - want).abs() < want * 0.02, "{}", coverage_sum(&s));
    }

    #[test]
    fn line_area() {
        for &(a, b, w) in &[
            ((10.0f32, 10.5f32), (70.0f32, 10.5f32), 1.0f32),
            ((10.0, 10.0), (60.0, 50.0), 3.0),
            ((30.0, 5.0), (30.0, 70.0), 2.0),
            ((20.0, 20.0), (20.0, 20.0), 4.0),
        ] {
            let mut s = Surface::new(80, 80);
            s.canvas().draw_line(PointF::new(a.0, a.1), PointF::new(b.0, b.1), w, Color::WHITE);
            let len = (((b.0 - a.0) as f64).powi(2) + ((b.1 - a.1) as f64).powi(2)).sqrt();
            let want = len * w as f64 + core::f64::consts::PI * (w as f64 / 2.0).powi(2);
            let got = coverage_sum(&s);
            assert!((got - want).abs() < want * 0.04 + 0.5, "{a:?} {b:?} {w} got={got} want={want}");
        }
    }

    #[test]
    fn hostile_shape_args() {
        let mut s = Surface::new(16, 16);
        let mut c = s.canvas();
        c.fill_rounded_rect(Rect::new(i32::MIN, i32::MIN, i32::MAX, i32::MAX), f32::NAN, Color::WHITE);
        c.fill_rounded_rect(Rect::new(-5, -5, 100, 3), 1e30, Color::WHITE);
        c.stroke_rounded_rect(Rect::new(2, 2, 10, 10), 3.0, f32::INFINITY, Color::WHITE);
        c.stroke_rounded_rect(Rect::new(2, 2, 10, 10), -3.0, 1e9, Color::WHITE);
        c.fill_ellipse(f32::NAN, 3.0, 4.0, 4.0, Color::WHITE);
        c.fill_ellipse(1e30, -1e30, 1e30, 1e30, Color::WHITE);
        c.fill_circle(8.0, 8.0, 1e9, Color::WHITE);
        c.stroke_ellipse(8.0, 8.0, 1e-30, 5.0, 1.0, Color::WHITE);
        c.draw_line(PointF::new(-1e30, 0.0), PointF::new(1e30, 1e30), 3.0, Color::WHITE);
        c.draw_line(PointF::new(f32::NAN, 0.0), PointF::new(1.0, 1.0), 3.0, Color::WHITE);
        c.draw_line(PointF::new(0.0, 0.0), PointF::new(1.0, 1.0), 1e30, Color::WHITE);
        let mut sub = c.sub(Rect::new(4, 4, 4, 4));
        sub.fill_circle(0.0, 0.0, 100.0, Color::RED);
        assert_eq!(sub.pixel(4, 0), None);
        let _ = Point::ZERO;
    }
}
