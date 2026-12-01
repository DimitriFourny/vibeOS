//! Vector paths and the anti-aliased scanline coverage rasterizer.
//!
//! [`Path`] stores move/line/quadratic/cubic/close commands in user units. [`Rasterizer`]
//! flattens it (through a [`Transform`]) into line segments and computes exact per-pixel area
//! coverage with a signed-area accumulation buffer: every edge adds its signed coverage to the
//! cells it crosses, and a running sum along each row yields the winding-weighted coverage,
//! clamped to `[0, 1]`. For paths whose contours do not cancel each other inside one pixel this
//! is the non-zero fill rule with exact area anti-aliasing (same approach as `font-rs` and
//! `stb_truetype` v2). It serves TrueType glyphs and vector icons alike.
//!
//! Filling is processed in horizontal bands, so scratch memory stays bounded however large the
//! path is, and is reused between calls when the same `Rasterizer` is kept around.

use alloc::vec::Vec;

use crate::color::Color;
use crate::geom::{Point, PointF, Rect};
use crate::mask::Mask;
use crate::math::{ceil, floor, sin_cos, sqrt, to_i32};
use crate::shapes::capsule;
use crate::span::blend_mask_span;
use crate::surface::Canvas;

/// Kappa for approximating a quarter circle with one cubic Bézier.
const KAPPA: f32 = 0.552_284_8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verb {
    Move,
    Line,
    Quad,
    Cubic,
    Close,
}

/// A 2D affine transform: `x' = sx·x + kx·y + tx`, `y' = ky·x + sy·y + ty`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Transform {
    /// X scale.
    pub sx: f32,
    /// X shear (contribution of y to x').
    pub kx: f32,
    /// Y shear (contribution of x to y').
    pub ky: f32,
    /// Y scale.
    pub sy: f32,
    /// X translation.
    pub tx: f32,
    /// Y translation.
    pub ty: f32,
}

impl Default for Transform {
    fn default() -> Self {
        Transform::IDENTITY
    }
}

impl Transform {
    /// The identity transform.
    pub const IDENTITY: Transform = Transform { sx: 1.0, kx: 0.0, ky: 0.0, sy: 1.0, tx: 0.0, ty: 0.0 };

    /// A translation.
    pub const fn translate(tx: f32, ty: f32) -> Transform {
        Transform { tx, ty, ..Transform::IDENTITY }
    }

    /// A scale about the origin.
    pub const fn scale(sx: f32, sy: f32) -> Transform {
        Transform { sx, sy, ..Transform::IDENTITY }
    }

    /// A rotation about the origin by `radians` (clockwise on screen, since y points down).
    pub fn rotate(radians: f32) -> Transform {
        let (s, c) = sin_cos(radians);
        Transform { sx: c, kx: -s, ky: s, sy: c, tx: 0.0, ty: 0.0 }
    }

    /// `self` followed by `next`.
    pub fn then(&self, next: &Transform) -> Transform {
        Transform {
            sx: next.sx * self.sx + next.kx * self.ky,
            kx: next.sx * self.kx + next.kx * self.sy,
            ky: next.ky * self.sx + next.sy * self.ky,
            sy: next.ky * self.kx + next.sy * self.sy,
            tx: next.sx * self.tx + next.kx * self.ty + next.tx,
            ty: next.ky * self.tx + next.sy * self.ty + next.ty,
        }
    }

    /// Applies the transform to a point.
    #[inline]
    pub fn apply(&self, p: PointF) -> PointF {
        PointF::new(self.sx * p.x + self.kx * p.y + self.tx, self.ky * p.x + self.sy * p.y + self.ty)
    }
}

/// A vector path made of subpaths of lines and quadratic/cubic Bézier curves.
///
/// Builder methods return `&mut Self` for chaining:
///
/// ```
/// use vibe_gfx::Path;
/// let mut p = Path::new();
/// p.move_to(2.0, 12.0).line_to(12.0, 2.0).line_to(22.0, 12.0).close(); // a roof
/// p.rect(5.0, 12.0, 14.0, 10.0);
/// ```
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Path {
    verbs: Vec<Verb>,
    pts: Vec<PointF>,
    /// Whether the last subpath has a current point (a `move_to` happened).
    open: bool,
}

impl Path {
    /// An empty path.
    pub fn new() -> Path {
        Path::default()
    }

    /// Removes all commands (keeps the allocations).
    pub fn clear(&mut self) {
        self.verbs.clear();
        self.pts.clear();
        self.open = false;
    }

    /// True if the path has no commands.
    pub fn is_empty(&self) -> bool {
        self.verbs.is_empty()
    }

    fn ensure_start(&mut self) {
        if !self.open {
            let p = self.pts.last().copied().unwrap_or_default();
            self.move_to(p.x, p.y);
        }
    }

    /// Starts a new subpath at `(x, y)`.
    pub fn move_to(&mut self, x: f32, y: f32) -> &mut Self {
        self.verbs.push(Verb::Move);
        self.pts.push(PointF::new(x, y));
        self.open = true;
        self
    }

    /// Adds a straight line to `(x, y)`.
    pub fn line_to(&mut self, x: f32, y: f32) -> &mut Self {
        self.ensure_start();
        self.verbs.push(Verb::Line);
        self.pts.push(PointF::new(x, y));
        self
    }

    /// Adds a quadratic Bézier with control point `(cx, cy)` ending at `(x, y)`.
    pub fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) -> &mut Self {
        self.ensure_start();
        self.verbs.push(Verb::Quad);
        self.pts.push(PointF::new(cx, cy));
        self.pts.push(PointF::new(x, y));
        self
    }

    /// Adds a cubic Bézier with control points `(c1x, c1y)`, `(c2x, c2y)` ending at `(x, y)`.
    pub fn cubic_to(&mut self, c1x: f32, c1y: f32, c2x: f32, c2y: f32, x: f32, y: f32) -> &mut Self {
        self.ensure_start();
        self.verbs.push(Verb::Cubic);
        self.pts.push(PointF::new(c1x, c1y));
        self.pts.push(PointF::new(c2x, c2y));
        self.pts.push(PointF::new(x, y));
        self
    }

    /// Closes the current subpath with a line back to its start.
    pub fn close(&mut self) -> &mut Self {
        if self.open {
            self.verbs.push(Verb::Close);
            self.open = false;
        }
        self
    }

    /// Adds a closed axis-aligned rectangle.
    pub fn rect(&mut self, x: f32, y: f32, w: f32, h: f32) -> &mut Self {
        self.move_to(x, y).line_to(x + w, y).line_to(x + w, y + h).line_to(x, y + h).close()
    }

    /// Adds a closed ellipse made of four cubic arcs.
    pub fn ellipse(&mut self, cx: f32, cy: f32, rx: f32, ry: f32) -> &mut Self {
        let (kx, ky) = (rx * KAPPA, ry * KAPPA);
        self.move_to(cx + rx, cy)
            .cubic_to(cx + rx, cy + ky, cx + kx, cy + ry, cx, cy + ry)
            .cubic_to(cx - kx, cy + ry, cx - rx, cy + ky, cx - rx, cy)
            .cubic_to(cx - rx, cy - ky, cx - kx, cy - ry, cx, cy - ry)
            .cubic_to(cx + kx, cy - ry, cx + rx, cy - ky, cx + rx, cy)
            .close()
    }

    /// Adds a closed circle.
    pub fn circle(&mut self, cx: f32, cy: f32, r: f32) -> &mut Self {
        self.ellipse(cx, cy, r, r)
    }

    /// Adds a closed rounded rectangle with corner radius `r`.
    pub fn rounded_rect(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32) -> &mut Self {
        let r = r.max(0.0).min(w * 0.5).min(h * 0.5);
        let k = r * (1.0 - KAPPA);
        let (x1, y1) = (x + w, y + h);
        self.move_to(x + r, y)
            .line_to(x1 - r, y)
            .cubic_to(x1 - k, y, x1, y + k, x1, y + r)
            .line_to(x1, y1 - r)
            .cubic_to(x1, y1 - k, x1 - k, y1, x1 - r, y1)
            .line_to(x + r, y1)
            .cubic_to(x + k, y1, x, y1 - k, x, y1 - r)
            .line_to(x, y + r)
            .cubic_to(x, y + k, x + k, y, x + r, y)
            .close()
    }

    /// Adds a circular arc around `(cx, cy)` from angle `a0` to `a1` (radians, clockwise on
    /// screen), continuing the current subpath with a line to the arc start if one is open.
    pub fn arc(&mut self, cx: f32, cy: f32, r: f32, a0: f32, a1: f32) -> &mut Self {
        let sweep = a1 - a0;
        if !sweep.is_finite() || !r.is_finite() {
            return self;
        }
        let n = to_i32(ceil(sweep.abs() / (core::f32::consts::FRAC_PI_2) - 1e-4)).clamp(1, 64);
        let step = sweep / n as f32;
        let k = 4.0 / 3.0 * (step / 4.0).abs().min(1.0) * if step < 0.0 { -1.0 } else { 1.0 };
        // tan(step/4) ≈ step/4 is too crude for 90° steps; use sin/cos form instead.
        let (s4, c4) = sin_cos(step / 4.0);
        let k = if c4.abs() > 1e-6 { 4.0 / 3.0 * s4 / c4 } else { k };
        let (s, c) = sin_cos(a0);
        let start = PointF::new(cx + r * c, cy + r * s);
        if self.open {
            self.line_to(start.x, start.y);
        } else {
            self.move_to(start.x, start.y);
        }
        let mut a = a0;
        for _ in 0..n {
            let b = a + step;
            let (sa, ca) = sin_cos(a);
            let (sb, cb) = sin_cos(b);
            self.cubic_to(
                cx + r * (ca - k * sa),
                cy + r * (sa + k * ca),
                cx + r * (cb + k * sb),
                cy + r * (sb - k * cb),
                cx + r * cb,
                cy + r * sb,
            );
            a = b;
        }
        self
    }

    /// Appends all of `other`'s subpaths transformed by `xf`.
    pub fn append(&mut self, other: &Path, xf: &Transform) -> &mut Self {
        let mut i = 0;
        for &v in &other.verbs {
            let n = match v {
                Verb::Move | Verb::Line => 1,
                Verb::Quad => 2,
                Verb::Cubic => 3,
                Verb::Close => 0,
            };
            let p = |j: usize| xf.apply(other.pts[i + j]);
            match v {
                Verb::Move => self.move_to(p(0).x, p(0).y),
                Verb::Line => self.line_to(p(0).x, p(0).y),
                Verb::Quad => self.quad_to(p(0).x, p(0).y, p(1).x, p(1).y),
                Verb::Cubic => self.cubic_to(p(0).x, p(0).y, p(1).x, p(1).y, p(2).x, p(2).y),
                Verb::Close => self.close(),
            };
            i += n;
        }
        self
    }

    /// Bounding box of all points (control points included), or `None` for an empty path.
    pub fn bounds(&self) -> Option<(PointF, PointF)> {
        let first = *self.pts.first()?;
        let (mut lo, mut hi) = (first, first);
        for p in &self.pts {
            lo = PointF::new(lo.x.min(p.x), lo.y.min(p.y));
            hi = PointF::new(hi.x.max(p.x), hi.y.max(p.y));
        }
        Some((lo, hi))
    }

    /// Flattens into line segments (device space). With `close_all`, every subpath is closed
    /// (fill semantics); otherwise only explicitly closed ones are.
    pub(crate) fn flatten(&self, xf: &Transform, tol: f32, close_all: bool, out: &mut Vec<Line>) {
        let mut i = 0;
        let mut start = PointF::default();
        let mut cur = PointF::default();
        let mut has_start = false;
        let push = |out: &mut Vec<Line>, a: PointF, b: PointF| {
            if a != b && a.x.is_finite() && a.y.is_finite() && b.x.is_finite() && b.y.is_finite() {
                out.push(Line { a, b });
            }
        };
        for &v in &self.verbs {
            match v {
                Verb::Move => {
                    if close_all && has_start {
                        push(out, cur, start);
                    }
                    start = xf.apply(self.pts[i]);
                    cur = start;
                    has_start = true;
                    i += 1;
                }
                Verb::Line => {
                    let p = xf.apply(self.pts[i]);
                    push(out, cur, p);
                    cur = p;
                    i += 1;
                }
                Verb::Quad => {
                    let c = xf.apply(self.pts[i]);
                    let p = xf.apply(self.pts[i + 1]);
                    let ddx = cur.x - 2.0 * c.x + p.x;
                    let ddy = cur.y - 2.0 * c.y + p.y;
                    let n = segments(sqrt(ddx * ddx + ddy * ddy) / (4.0 * tol));
                    let mut prev = cur;
                    for k in 1..=n {
                        let t = k as f32 / n as f32;
                        let mt = 1.0 - t;
                        let q = PointF::new(
                            mt * mt * cur.x + 2.0 * mt * t * c.x + t * t * p.x,
                            mt * mt * cur.y + 2.0 * mt * t * c.y + t * t * p.y,
                        );
                        push(out, prev, q);
                        prev = q;
                    }
                    cur = p;
                    i += 2;
                }
                Verb::Cubic => {
                    let c1 = xf.apply(self.pts[i]);
                    let c2 = xf.apply(self.pts[i + 1]);
                    let p = xf.apply(self.pts[i + 2]);
                    let d1 = PointF::new(cur.x - 2.0 * c1.x + c2.x, cur.y - 2.0 * c1.y + c2.y);
                    let d2 = PointF::new(c1.x - 2.0 * c2.x + p.x, c1.y - 2.0 * c2.y + p.y);
                    let m = sqrt((d1.x * d1.x + d1.y * d1.y).max(d2.x * d2.x + d2.y * d2.y));
                    let n = segments(0.75 * m / tol);
                    let mut prev = cur;
                    for k in 1..=n {
                        let t = k as f32 / n as f32;
                        let mt = 1.0 - t;
                        let (a, b, c, d) = (mt * mt * mt, 3.0 * mt * mt * t, 3.0 * mt * t * t, t * t * t);
                        let q = PointF::new(
                            a * cur.x + b * c1.x + c * c2.x + d * p.x,
                            a * cur.y + b * c1.y + c * c2.y + d * p.y,
                        );
                        push(out, prev, q);
                        prev = q;
                    }
                    cur = p;
                    i += 3;
                }
                Verb::Close => {
                    push(out, cur, start);
                    cur = start;
                    has_start = false;
                }
            }
        }
        if close_all && has_start {
            push(out, cur, start);
        }
    }
}

/// Number of line segments for a curve with flatness metric `m` (`m = (dd / tol)`).
fn segments(m: f32) -> usize {
    if !(m > 1.0) {
        return 1;
    }
    (to_i32(ceil(sqrt(m))).clamp(1, 256)) as usize
}

/// A line segment in device space.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Line {
    a: PointF,
    b: PointF,
}

/// Flattening tolerance in device pixels.
const TOLERANCE: f32 = 0.05;
/// Rows processed per band when filling.
const BAND: i32 = 64;
/// Largest mask dimension produced by [`Rasterizer::fill_to_mask`].
pub const MAX_MASK_DIM: i32 = 4096;

/// Accumulates the signed area coverage of one segment into `acc` (rows `stride` apart,
/// `h` rows, visible width `w = stride - 2`). Coordinates are relative to the band.
fn accumulate(acc: &mut [f32], stride: usize, h: f32, l: Line) {
    let (mut p0, mut p1) = (l.a, l.b);
    let mut dir = 1.0f32;
    if p0.y == p1.y {
        return;
    }
    if p0.y > p1.y {
        core::mem::swap(&mut p0, &mut p1);
        dir = -1.0;
    }
    if p1.y <= 0.0 || p0.y >= h {
        return;
    }
    // Clip vertically to the band.
    let dxdy = (p1.x - p0.x) / (p1.y - p0.y);
    if p0.y < 0.0 {
        p0 = PointF::new(p0.x - p0.y * dxdy, 0.0);
    }
    if p1.y > h {
        p1 = PointF::new(p0.x + (h - p0.y) * dxdy, h);
    }
    let w = (stride - 2) as f32;
    // Split at x = 0 and x = w. Parts right of w cannot affect visible pixels; parts left of
    // 0 still contribute their full winding, as a vertical edge at x = 0.
    let mut cuts = [0.0f32, 1.0, 1.0, 1.0];
    let mut n = 1;
    for xc in [0.0, w] {
        if (p0.x < xc) != (p1.x < xc) {
            let t = (xc - p0.x) / (p1.x - p0.x);
            if t > 0.0 && t < 1.0 {
                cuts[n] = t;
                n += 1;
            }
        }
    }
    cuts[n] = 1.0;
    if n == 3 && cuts[1] > cuts[2] {
        cuts.swap(1, 2);
    }
    for k in 0..n {
        let (t0, t1) = (cuts[k], cuts[k + 1]);
        if t1 <= t0 {
            continue;
        }
        let lerp = |t: f32| PointF::new(p0.x + (p1.x - p0.x) * t, p0.y + (p1.y - p0.y) * t);
        let (mut a, mut b) = (lerp(t0), lerp(t1));
        let mid = (a.x + b.x) * 0.5;
        if mid >= w {
            continue;
        }
        if mid <= 0.0 {
            a.x = 0.0;
            b.x = 0.0;
        }
        if k == 0 {
            a = PointF::new(a.x, p0.y);
        }
        if k + 1 == n {
            b = PointF::new(b.x, p1.y);
        }
        accumulate_inner(acc, stride, w, a, b, dir);
    }
}

/// The core of [`accumulate`] for a segment with `a.y < b.y`, both inside the band and with
/// x in `[0, w]` (clamped again here against rounding).
fn accumulate_inner(acc: &mut [f32], stride: usize, w: f32, a: PointF, b: PointF, dir: f32) {
    let dy_total = b.y - a.y;
    if !(dy_total > 0.0) {
        return;
    }
    let dxdy = (b.x - a.x) / dy_total;
    let mut x = a.x.max(0.0).min(w);
    let y_start = to_i32(floor(a.y)).max(0) as usize;
    let y_end = to_i32(ceil(b.y)).max(0) as usize;
    let rows = acc.len() / stride;
    for y in y_start..y_end.min(rows) {
        let row = y * stride;
        let yf = y as f32;
        let dy = (yf + 1.0).min(b.y) - yf.max(a.y);
        let xnext = (x + dxdy * dy).max(0.0).min(w);
        let d = dy * dir;
        let (x0, x1) = if x < xnext { (x, xnext) } else { (xnext, x) };
        let x0f = floor(x0);
        let x0i = x0f as usize;
        let x1c = ceil(x1);
        let x1i = x1c as usize;
        if x1i <= x0i + 1 {
            let xmf = 0.5 * (x + xnext) - x0f;
            acc[row + x0i] += d - d * xmf;
            acc[row + x0i + 1] += d * xmf;
        } else {
            let s = 1.0 / (x1 - x0);
            let fr0 = x0 - x0f;
            let a0 = 0.5 * s * (1.0 - fr0) * (1.0 - fr0);
            let fr1 = x1 - x1c + 1.0;
            let am = 0.5 * s * fr1 * fr1;
            acc[row + x0i] += d * a0;
            if x1i == x0i + 2 {
                acc[row + x0i + 1] += d * (1.0 - a0 - am);
            } else {
                let a1 = s * (1.5 - fr0);
                acc[row + x0i + 1] += d * (a1 - a0);
                for c in &mut acc[row + x0i + 2..row + x1i - 1] {
                    *c += d * s;
                }
                let a2 = a1 + (x1i - x0i - 3) as f32 * s;
                acc[row + x1i - 1] += d * (1.0 - a2 - am);
            }
            acc[row + x1i] += d * am;
        }
        x = xnext;
    }
}

/// Turns one row of accumulated area deltas into 8-bit coverage (running sum, non-zero rule).
/// Only edge columns hold non-zero deltas: runs of 8 zero deltas leave the sum unchanged
/// (adding ±0 never changes the coverage), so they get the current coverage without the
/// serial chain of float additions, which made large shapes cost a few cycles per pixel.
fn coverage_row(src: &[f32], cov: &mut [u8]) {
    let to_u8 = |sum: f32| (sum.abs().min(1.0) * 255.0 + 0.5) as u8;
    let mut sum = 0.0f32;
    let n = src.len().min(cov.len());
    let (sc, sr) = src[..n].as_chunks::<8>();
    let (cc, cr) = cov[..n].as_chunks_mut::<8>();
    for (s, c) in sc.iter().zip(cc.iter_mut()) {
        if s.iter().all(|&v| v == 0.0) {
            *c = [to_u8(sum); 8];
            continue;
        }
        for (c, &v) in c.iter_mut().zip(s) {
            sum += v;
            *c = to_u8(sum);
        }
    }
    for (c, &v) in cr.iter_mut().zip(sr) {
        sum += v;
        *c = to_u8(sum);
    }
}

/// Reusable scratch state for filling and stroking paths. Keep one around (per thread/app) to
/// avoid allocations; buffers grow to the largest job seen and are reused.
#[derive(Default)]
pub struct Rasterizer {
    lines: Vec<Line>,
    acc: Vec<f32>,
    cov: Vec<u8>,
}

impl Rasterizer {
    /// Creates an empty rasterizer (allocates lazily).
    pub fn new() -> Rasterizer {
        Rasterizer::default()
    }

    fn line_bounds(&self) -> Option<(PointF, PointF)> {
        let first = self.lines.first()?;
        let (mut lo, mut hi) = (first.a, first.a);
        for l in &self.lines {
            for p in [l.a, l.b] {
                lo = PointF::new(lo.x.min(p.x), lo.y.min(p.y));
                hi = PointF::new(hi.x.max(p.x), hi.y.max(p.y));
            }
        }
        Some((lo, hi))
    }

    /// Coverage of the current `lines` over the absolute rectangle `r`, delivered row by row
    /// as `sink(y, coverage_row)` where the row starts at `r.x`.
    fn render(&mut self, r: Rect, sink: &mut dyn FnMut(i32, &[u8])) {
        if r.is_empty() {
            return;
        }
        let w = r.w as usize;
        let stride = w + 2;
        let band = r.h.min(BAND);
        self.acc.clear();
        self.acc.resize(stride * band as usize, 0.0);
        self.cov.clear();
        self.cov.resize(w, 0);
        let mut by = r.y;
        while by < r.bottom() {
            let bh = band.min(r.bottom() - by);
            let acc = &mut self.acc[..stride * bh as usize];
            acc.fill(0.0);
            let (ox, oy) = (r.x as f32, by as f32);
            for l in &self.lines {
                if l.a.y.max(l.b.y) <= oy || l.a.y.min(l.b.y) >= oy + bh as f32 {
                    continue;
                }
                let rel = Line {
                    a: PointF::new(l.a.x - ox, l.a.y - oy),
                    b: PointF::new(l.b.x - ox, l.b.y - oy),
                };
                accumulate(acc, stride, bh as f32, rel);
            }
            for row in 0..bh as usize {
                let src = &acc[row * stride..row * stride + w];
                coverage_row(src, &mut self.cov);
                sink(by + row as i32, &self.cov);
            }
            by += bh;
        }
    }

    /// Fills `path` (transformed by `xf`, then placed in the canvas' local coordinates) with
    /// `color` using the non-zero rule.
    pub fn fill_path(&mut self, canvas: &mut Canvas<'_>, path: &Path, xf: &Transform, color: Color) {
        let to_abs = xf.then(&Transform::translate(canvas.origin.x as f32, canvas.origin.y as f32));
        self.lines.clear();
        path.flatten(&to_abs, TOLERANCE, true, &mut self.lines);
        let Some((lo, hi)) = self.line_bounds() else { return };
        let bb = Rect::from_ltrb(to_i32(floor(lo.x)), to_i32(floor(lo.y)), to_i32(ceil(hi.x)), to_i32(ceil(hi.y)));
        // Coverage reaches from the leftmost edge to the right end of the clip, but
        // nothing exists right of the rightmost edge.
        let r = bb.intersect(&canvas.clip);
        let (x0, x1) = (r.x, r.right());
        let c = color.0;
        self.render(r, &mut |y, cov| {
            let row = canvas.row_mut(y, x0, x1);
            blend_mask_span(row, cov, c);
        });
    }

    /// Strokes `path` with round joins and caps, `width` pixels wide (after transformation;
    /// the width itself is not scaled by `xf`).
    pub fn stroke_path(&mut self, canvas: &mut Canvas<'_>, path: &Path, xf: &Transform, width: f32, color: Color) {
        if !(width > 0.0) || !width.is_finite() {
            return;
        }
        let to_abs = xf.then(&Transform::translate(canvas.origin.x as f32, canvas.origin.y as f32));
        self.lines.clear();
        path.flatten(&to_abs, TOLERANCE, false, &mut self.lines);
        // Single points (move_to only) produce no segment; that is fine for strokes.
        let Some((lo, hi)) = self.line_bounds() else { return };
        let m = width * 0.5 + 1.0;
        let bb = Rect::from_ltrb(
            to_i32(floor(lo.x - m)),
            to_i32(floor(lo.y - m)),
            to_i32(ceil(hi.x + m)),
            to_i32(ceil(hi.y + m)),
        );
        let r = bb.intersect(&canvas.clip);
        if r.is_empty() {
            return;
        }
        let w = r.w as usize;
        self.cov.clear();
        self.cov.resize(w * r.h as usize, 0);
        let cov = &mut self.cov;
        for l in &self.lines {
            capsule(l.a, l.b, width, r, &mut |x, y, c| {
                let i = (y - r.y) as usize * w + (x - r.x) as usize;
                if c as u8 > cov[i] {
                    cov[i] = c as u8;
                }
            });
        }
        for y in 0..r.h {
            let m = &cov[y as usize * w..(y as usize + 1) * w];
            blend_mask_span(canvas.row_mut(r.y + y, r.x, r.right()), m, color.0);
        }
    }

    /// Rasterizes `path` (transformed by `xf`) into a new coverage mask tightly around it.
    /// Returns the mask and the device position of its top-left pixel, or `None` for an empty
    /// path. Masks are limited to [`MAX_MASK_DIM`] pixels per side.
    pub fn fill_to_mask(&mut self, path: &Path, xf: &Transform) -> Option<(Mask, Point)> {
        self.lines.clear();
        path.flatten(xf, TOLERANCE, true, &mut self.lines);
        let (lo, hi) = self.line_bounds()?;
        let x0 = to_i32(floor(lo.x));
        let y0 = to_i32(floor(lo.y));
        let r = Rect::from_ltrb(x0, y0, to_i32(ceil(hi.x)), to_i32(ceil(hi.y)));
        let r = Rect::new(r.x, r.y, r.w.min(MAX_MASK_DIM), r.h.min(MAX_MASK_DIM));
        if r.is_empty() {
            return None;
        }
        let mut mask = Mask::new(r.w, r.h);
        let w = r.w as usize;
        let data = mask.data_mut();
        self.render(r, &mut |y, cov| {
            let o = (y - r.y) as usize * w;
            data[o..o + w].copy_from_slice(cov);
        });
        Some((mask, r.origin()))
    }
}

impl Canvas<'_> {
    /// Fills `path` (local coordinates) with `color` (non-zero rule). Convenience wrapper that
    /// allocates scratch memory; keep a [`Rasterizer`] and use [`Rasterizer::fill_path`] in
    /// hot code.
    pub fn fill_path(&mut self, path: &Path, color: Color) {
        Rasterizer::new().fill_path(self, path, &Transform::IDENTITY, color);
    }

    /// Strokes `path` (local coordinates) with round joins and caps. Convenience wrapper; see
    /// [`Rasterizer::stroke_path`].
    pub fn stroke_path(&mut self, path: &Path, width: f32, color: Color) {
        Rasterizer::new().stroke_path(self, path, &Transform::IDENTITY, width, color);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Surface;

    fn area(path: &Path, xf: &Transform) -> f64 {
        let mut r = Rasterizer::new();
        match r.fill_to_mask(path, xf) {
            Some((m, _)) => m.data().iter().map(|&v| v as f64 / 255.0).sum(),
            None => 0.0,
        }
    }

    /// The zero-run shortcut gives exactly the plain running sum.
    #[test]
    fn coverage_row_matches_running_sum() {
        let mut seed = 0x51ED_2701u32;
        let mut rnd = move |n: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed % n.max(1)
        };
        for len in [0usize, 1, 7, 8, 9, 15, 16, 17, 33, 100, 257] {
            for _ in 0..200 {
                let src: alloc::vec::Vec<f32> = (0..len)
                    .map(|_| match rnd(6) {
                        0 => (rnd(2001) as f32 - 1000.0) / 997.0,
                        1 => -0.0,
                        _ => 0.0,
                    })
                    .collect();
                let mut fast = alloc::vec![0u8; len];
                coverage_row(&src, &mut fast);
                let mut sum = 0.0f32;
                let slow: alloc::vec::Vec<u8> = src
                    .iter()
                    .map(|&v| {
                        sum += v;
                        (sum.abs().min(1.0) * 255.0 + 0.5) as u8
                    })
                    .collect();
                assert_eq!(fast, slow);
            }
        }
    }

    #[test]
    fn known_areas() {
        let mut p = Path::new();
        p.rect(0.3, 0.7, 10.0, 5.5);
        assert!((area(&p, &Transform::IDENTITY) - 55.0).abs() < 0.2);
        let mut p = Path::new();
        p.move_to(0.0, 0.0).line_to(20.0, 0.0).line_to(0.0, 10.0);
        assert!((area(&p, &Transform::IDENTITY) - 100.0).abs() < 0.3);
        let mut p = Path::new();
        p.circle(50.0, 50.0, 30.0);
        let want = core::f64::consts::PI * 900.0;
        let got = area(&p, &Transform::IDENTITY);
        assert!((got - want).abs() < want * 0.003, "{got} {want}");
        // Quadratic: area under parabola from (0,0) ctrl (10,20) to (20,0) closed = 2/3*20*10.
        let mut p = Path::new();
        p.move_to(0.0, 0.0).quad_to(10.0, 20.0, 20.0, 0.0).close();
        let got = area(&p, &Transform::IDENTITY);
        assert!((got - 133.33).abs() < 1.0, "{got}");
        // Scaled transform scales area.
        let mut p = Path::new();
        p.rect(0.0, 0.0, 4.0, 4.0);
        assert!((area(&p, &Transform::scale(2.5, 2.5)) - 100.0).abs() < 0.2);
        // Rotated square keeps its area.
        let xf = Transform::rotate(0.7).then(&Transform::translate(30.0, 30.0));
        let mut p = Path::new();
        p.rect(-10.0, -10.0, 20.0, 20.0);
        assert!((area(&p, &xf) - 400.0).abs() < 0.5);
    }

    #[test]
    fn winding_holes_and_overlaps() {
        // Opposite-direction inner contour makes a hole.
        let mut p = Path::new();
        p.rect(0.0, 0.0, 20.0, 20.0);
        p.move_to(5.0, 5.0).line_to(5.0, 15.0).line_to(15.0, 15.0).line_to(15.0, 5.0).close();
        assert!((area(&p, &Transform::IDENTITY) - 300.0).abs() < 0.5);
        // Same-direction overlap is a union under non-zero.
        let mut p = Path::new();
        p.rect(0.0, 0.0, 20.0, 20.0);
        p.rect(10.0, 0.0, 20.0, 20.0);
        assert!((area(&p, &Transform::IDENTITY) - 600.0).abs() < 0.5);
    }

    #[test]
    fn clipped_fill_matches_unclipped() {
        let mut p = Path::new();
        p.circle(20.0, 20.0, 18.0).rect(-30.0, 10.0, 100.0, 3.0);
        let mut full = Surface::new(40, 40);
        full.canvas().fill_path(&p, Color::WHITE);
        let mut clipped = Surface::new(40, 40);
        let mut c = clipped.canvas();
        c.set_clip(Rect::new(7, 3, 20, 30));
        c.fill_path(&p, Color::WHITE);
        for y in 0..40 {
            for x in 0..40 {
                let inside = Rect::new(7, 3, 20, 30).contains(Point::new(x, y));
                let want = if inside { full.pixel(x, y) } else { Some(0) };
                assert_eq!(clipped.pixel(x, y), want, "{x},{y}");
            }
        }
        // Sub-canvas offset equals a translated path.
        let mut a = Surface::new(40, 40);
        a.canvas().sub(Rect::new(5, 6, 40, 40)).fill_path(&p, Color::WHITE);
        let mut b = Surface::new(40, 40);
        let mut moved = Path::new();
        moved.append(&p, &Transform::translate(5.0, 6.0));
        let mut bc = b.canvas();
        bc.set_clip(Rect::new(5, 6, 40, 40));
        bc.fill_path(&moved, Color::WHITE);
        assert_eq!(a.pixels(), b.pixels());
    }

    #[test]
    fn big_path_banding() {
        let mut p = Path::new();
        p.rect(0.0, 0.0, 300.0, 300.0);
        let mut s = Surface::new(300, 300);
        s.canvas().fill_path(&p, Color::WHITE);
        assert!(s.pixels().iter().all(|&v| v == 0xFFFF_FFFF));
    }

    #[test]
    fn stroke_area() {
        let mut p = Path::new();
        p.move_to(10.0, 10.0).line_to(50.0, 10.0).line_to(50.0, 50.0);
        let mut s = Surface::new(64, 64);
        s.canvas().stroke_path(&p, 2.0, Color::WHITE);
        let got: f64 = s.pixels().iter().map(|&v| (v >> 24) as f64 / 255.0).sum();
        let want = 80.0 * 2.0 + core::f64::consts::PI; // two caps + join, minus overlap ≈
        assert!((got - want).abs() < 4.0, "{got} {want}");
    }

    #[test]
    fn hostile_paths() {
        let mut s = Surface::new(32, 32);
        let mut c = s.canvas();
        let mut p = Path::new();
        p.move_to(f32::NAN, 0.0).line_to(1e30, -1e30).quad_to(f32::INFINITY, 3.0, 5.0, 5.0);
        p.cubic_to(-1e38, 1e38, 1e38, -1e38, 0.0, 0.0).close();
        p.line_to(3.0, 3.0); // implicit move_to
        p.arc(10.0, 10.0, 5.0, 0.0, f32::NAN);
        p.arc(10.0, 10.0, 5.0, 0.0, 1e9);
        c.fill_path(&p, Color::WHITE);
        c.stroke_path(&p, 2.0, Color::WHITE);
        c.stroke_path(&p, f32::NAN, Color::WHITE);
        let mut r = Rasterizer::new();
        let _ = r.fill_to_mask(&p, &Transform::scale(1e20, 1e20));
        let mut q = Path::new();
        q.rect(-1e7, -1e7, 2e7, 2e7);
        let (m, _) = r.fill_to_mask(&q, &Transform::IDENTITY).unwrap();
        assert_eq!(m.width(), MAX_MASK_DIM);
        assert!(Path::new().bounds().is_none());
    }
}
