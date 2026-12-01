//! Soft drop shadows for rounded rectangles, computed once and stretched as a nine-patch.
//!
//! A blurred rounded rectangle is uniform along its straight edges, so a single small mask
//! (`(2C+1)²` with `C = radius + 2·blur`) describes the shadow of *any* rectangle at least
//! `2·(radius + blur)` wide and tall: corners are copied, edges repeat the middle row/column
//! and the interior is a solid span. Drawing a cached shadow costs about as much as blending
//! a solid rectangle.

use alloc::vec::Vec;

use crate::color::{mul_alpha, Color};
use crate::geom::Rect;
use crate::mask::Mask;
use crate::math::{ceil, clamp01, sqrt, to_i32};
use crate::span::{blend_mask_span, paint_solid};
use crate::surface::Canvas;

/// A precomputed shadow for one (corner radius, blur) pair. Build it once, draw it many times
/// with [`Canvas::draw_shadow`]; or let a [`ShadowCache`] manage a few of them.
#[derive(Clone, Debug)]
pub struct ShadowMask {
    radius: i32,
    blur: i32,
    /// Corner tile size `C`; a stretched axis of the mask is `2C+1` long.
    corner: i32,
    /// Exact rectangle width / height this mask was rendered for (that axis is not
    /// stretched), or `None`: any length `>= min_size()`.
    fit_w: Option<i32>,
    fit_h: Option<i32>,
    mask: Mask,
}

/// Coverage of a rounded rect `(x0, y0)-(x1, y1)` with radius `r` at pixel center `(px, py)`.
fn rrect_cov(px: f32, py: f32, x0: f32, y0: f32, x1: f32, y1: f32, r: f32) -> f32 {
    let (cx, cy) = ((x0 + x1) * 0.5, (y0 + y1) * 0.5);
    let qx = (px - cx).abs() - ((x1 - x0) * 0.5 - r);
    let qy = (py - cy).abs() - ((y1 - y0) * 0.5 - r);
    let d = if qx > 0.0 && qy > 0.0 { sqrt(qx * qx + qy * qy) - r } else { qx.max(qy) - r };
    clamp01(0.5 - d)
}

/// Integer radius and blur as every mask stores them.
fn key(radius: f32, blur: i32) -> (i32, i32) {
    (to_i32(ceil(radius.max(0.0))).min(256), blur.clamp(0, 256))
}

/// The axes of a `size` rectangle too short for the stretched nine-patch (rendered at their
/// exact length by [`ShadowMask::for_size`]).
fn fit_for(radius: f32, blur: i32, size: crate::Size) -> (Option<i32>, Option<i32>) {
    let (r, b) = key(radius, blur);
    let min = 2 * (r + b);
    let fit = |v: i32| (v > 0 && v < min).then_some(v.min(crate::MAX_DIM));
    (fit(size.w), fit(size.h))
}

/// Rasterizes a blurred rounded rect of `w × h` (radius `r`) with `blur` px padding on every side.
fn render(w: i32, h: i32, r: i32, blur: i32) -> Mask {
    let mut m = Mask::new(w + 2 * blur, h + 2 * blur);
    let mw = m.width();
    let (x0, y0) = (blur as f32, blur as f32);
    let (x1, y1) = ((blur + w) as f32, (blur + h) as f32);
    let r = (r as f32).min(w as f32 * 0.5).min(h as f32 * 0.5);
    for (y, row) in m.data_mut().chunks_exact_mut(mw.max(1) as usize).enumerate() {
        for (x, v) in row.iter_mut().enumerate() {
            *v = (rrect_cov(x as f32 + 0.5, y as f32 + 0.5, x0, y0, x1, y1, r) * 255.0 + 0.5) as u8;
        }
    }
    m.blur(blur);
    m
}

impl ShadowMask {
    /// Precomputes the shadow of a rounded rectangle with corner `radius` whose edge fades out
    /// over `blur` pixels on each side (the shadow extends `blur` px beyond the rectangle).
    /// Values are clamped to `0..=256`.
    pub fn new(radius: f32, blur: i32) -> ShadowMask {
        Self::build(radius, blur, None, None)
    }

    /// Like [`ShadowMask::new`], specialized for rectangles of `size`: an axis shorter than
    /// [`ShadowMask::min_size`] (a thin bar such as a panel) is rendered at exactly that length
    /// and only the other axis is stretched, so drawing such a rectangle stays a cheap
    /// stretched copy instead of a full render and blur on every call. The result is
    /// identical to the exact render; rectangles of another size fall back to it.
    pub fn for_size(radius: f32, blur: i32, size: crate::Size) -> ShadowMask {
        let (w, h) = fit_for(radius, blur, size);
        Self::build(radius, blur, w, h)
    }

    fn build(radius: f32, blur: i32, fit_w: Option<i32>, fit_h: Option<i32>) -> ShadowMask {
        let (radius, blur) = key(radius, blur);
        let corner = radius + 2 * blur;
        // Shape size inside the mask along a stretched axis: its middle column/row then lies
        // where every column/row is identical (see `draw_shadow_occluded`).
        let inner = 2 * (radius + blur) + 1;
        let mask = render(fit_w.unwrap_or(inner), fit_h.unwrap_or(inner), radius, blur);
        ShadowMask { radius, blur, corner, fit_w, fit_h, mask }
    }

    /// True if [`Canvas::draw_shadow`] of a `w × h` rectangle uses this mask as is (no exact
    /// render).
    fn fits(&self, w: i32, h: i32) -> bool {
        let min = self.min_size();
        let ok = |fit: Option<i32>, v: i32| match fit {
            Some(f) => f == v,
            None => v >= min,
        };
        ok(self.fit_w, w) && ok(self.fit_h, h)
    }

    /// The corner radius this mask was built for.
    pub fn radius(&self) -> i32 {
        self.radius
    }

    /// The blur extent this mask was built for.
    pub fn blur(&self) -> i32 {
        self.blur
    }

    /// Smallest rectangle width/height drawn through the fast nine-patch path; smaller
    /// rectangles are rendered from scratch on every call (unless the mask was made for that
    /// size with [`ShadowMask::for_size`]).
    pub fn min_size(&self) -> i32 {
        2 * (self.radius + self.blur)
    }

    /// Bytes of mask data held.
    pub fn bytes(&self) -> usize {
        self.mask.data().len()
    }
}

impl Canvas<'_> {
    /// Draws the soft shadow of the rounded rectangle `r` (local) in `color`.
    ///
    /// The shadow covers `r` grown by `mask.blur()` on every side, including the area under
    /// `r` itself (the caller normally paints the window on top). Offset `r` to cast the
    /// shadow, e.g. `window_rect.translate(0, 8)`.
    pub fn draw_shadow(&mut self, mask: &ShadowMask, r: Rect, color: Color) {
        self.draw_shadow_occluded(mask, r, color, Rect::EMPTY);
    }

    /// Like [`Canvas::draw_shadow`], but may skip pixels inside `occluder` (local), which the
    /// caller promises to paint over opaquely afterwards — typically the window rectangle
    /// inset by its corner radius. Saves blending the (large) hidden interior of window
    /// shadows every frame.
    pub fn draw_shadow_occluded(&mut self, mask: &ShadowMask, r: Rect, color: Color, occluder: Rect) {
        if r.is_empty() || color.0 == 0 {
            return;
        }
        let out = self.to_abs(r).outset(mask.blur);
        let vis = out.intersect(&self.clip);
        if vis.is_empty() {
            return;
        }
        if !mask.fits(r.w, r.h) {
            // Slow path: exact mask for this size.
            let m = render(r.w, r.h, mask.radius, mask.blur);
            let at = r.origin().offset(-mask.blur, -mask.blur);
            self.fill_mask(&m, at, color);
            return;
        }
        // A blurred rounded rect is uniform along its straight edges: every column (row) at
        // least `C` from both ends of the blurred shape is identical, so a stretched axis
        // repeats the mask's middle column (row) `C`. The blur is translation invariant and
        // the input columns depend only on the distance to the nearer edge (exact in f32), so
        // the stretched result equals an exact render bit for bit.
        let hole = self.to_abs(occluder);
        let c = mask.corner;
        let (nx, ny) = (mask.mask.width() as usize, mask.mask.height() as usize);
        let data = mask.mask.data();
        let c64 = c as i64;
        let map = |o: i64, len: i64, n: usize| -> usize {
            if o < c64 { o as usize } else if o >= len - c64 { n - (len - o) as usize } else { c as usize }
        };
        let stretch_x = mask.fit_w.is_none();
        // Column segments in absolute x: [left corner][solid middle][right corner].
        let (lx0, lx1) = (out.x, out.x.saturating_add(c));
        let (rx0, rx1) = (out.right().saturating_sub(c), out.right());
        /// Blends mask span `m` (absolute columns `[a, b)`) except where it crosses the hole.
        /// Out of line: the common, hole-free spans keep their inlined blend.
        #[inline(never)]
        fn blend_around(cv: &mut Canvas<'_>, y: i32, a: i32, b: i32, m: &[u8], hole: Rect, color: u32) {
            if a < hole.x {
                blend_mask_span(cv.row_mut(y, a, hole.x), &m[..(hole.x - a) as usize], color);
            }
            if hole.right() < b {
                blend_mask_span(cv.row_mut(y, hole.right(), b), &m[(hole.right() - a) as usize..], color);
            }
        }
        let in_hole = |y: i32, a: i32, b: i32| y >= hole.y && y < hole.bottom() && hole.x < b && hole.right() > a;
        for y in vis.y..vis.bottom() {
            let o = y as i64 - out.y as i64;
            let my = if mask.fit_h.is_some() { o as usize } else { map(o, (out.bottom() as i64 - out.y as i64).max(2 * c64), ny) };
            let mrow = &data[my * nx..my * nx + nx];
            if !stretch_x {
                let (a, b) = (vis.x, vis.right());
                let m = &mrow[(a - out.x) as usize..(b - out.x) as usize];
                if in_hole(y, a, b) {
                    blend_around(self, y, a, b, m, hole, color.0);
                } else {
                    blend_mask_span(self.row_mut(y, a, b), m, color.0);
                }
                continue;
            }
            // Left corner columns (a window's corner tiles reach `radius + blur` px under the
            // window itself: skip the occluder there too).
            let (a, b) = (lx0.max(vis.x), lx1.min(vis.right()));
            if a < b {
                let m = &mrow[(a - out.x) as usize..(b - out.x) as usize];
                if in_hole(y, a, b) {
                    blend_around(self, y, a, b, m, hole, color.0);
                } else {
                    blend_mask_span(self.row_mut(y, a, b), m, color.0);
                }
            }
            let (a, b) = (lx1.max(vis.x), rx0.min(vis.right()));
            if a < b {
                let s = mul_alpha(color.0, mrow[c as usize] as u32);
                if y >= hole.y && y < hole.bottom() && hole.x < b && hole.right() > a {
                    if a < hole.x {
                        paint_solid(self.row_mut(y, a, hole.x), s);
                    }
                    if hole.right() < b {
                        paint_solid(self.row_mut(y, hole.right(), b), s);
                    }
                } else {
                    paint_solid(self.row_mut(y, a, b), s);
                }
            }
            let (a, b) = (rx0.max(vis.x), rx1.min(vis.right()));
            if a < b {
                let off = nx - (out.right() - a) as usize;
                let m = &mrow[off..off + (b - a) as usize];
                if in_hole(y, a, b) {
                    blend_around(self, y, a, b, m, hole, color.0);
                } else {
                    blend_mask_span(self.row_mut(y, a, b), m, color.0);
                }
            }
        }
    }
}

/// A small LRU cache of [`ShadowMask`]s keyed by (radius, blur) — and, for masks made with
/// [`ShadowCache::get_for`], the rectangle size — for compositors and toolkits that draw a
/// handful of shadow styles every frame.
pub struct ShadowCache {
    entries: Vec<(u64, ShadowMask)>,
    capacity: usize,
    tick: u64,
}

impl ShadowCache {
    /// A cache holding at most `capacity` masks (at least 1).
    pub fn new(capacity: usize) -> ShadowCache {
        ShadowCache { entries: Vec::new(), capacity: capacity.max(1), tick: 0 }
    }

    /// The mask for `(radius, blur)`, computing it on a miss (evicting the least recently used).
    pub fn get(&mut self, radius: f32, blur: i32) -> &ShadowMask {
        self.lookup(radius, blur, (None, None))
    }

    /// The mask for drawing the shadow of rectangles of `size`: the same as
    /// [`ShadowCache::get`] unless a side is shorter than the mask's `min_size`, in which case
    /// a mask made with [`ShadowMask::for_size`] is cached (drawing stays a stretched copy,
    /// with exactly the pixels of the slow path).
    pub fn get_for(&mut self, radius: f32, blur: i32, size: crate::Size) -> &ShadowMask {
        self.lookup(radius, blur, fit_for(radius, blur, size))
    }

    fn lookup(&mut self, radius: f32, blur: i32, fit: (Option<i32>, Option<i32>)) -> &ShadowMask {
        self.tick += 1;
        let (r, b) = key(radius, blur);
        let pos = self.entries.iter().position(|(_, m)| m.radius == r && m.blur == b && (m.fit_w, m.fit_h) == fit);
        let i = match pos {
            Some(i) => i,
            None => {
                let m = ShadowMask::build(r as f32, b, fit.0, fit.1);
                if self.entries.len() >= self.capacity {
                    let lru = (0..self.entries.len()).min_by_key(|&i| self.entries[i].0).unwrap_or(0);
                    self.entries.swap_remove(lru);
                }
                self.entries.push((0, m));
                self.entries.len() - 1
            }
        };
        self.entries[i].0 = self.tick;
        &self.entries[i].1
    }

    /// Number of cached masks.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True if nothing is cached.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Bytes of mask data held (the cache's memory bound is `capacity` times the largest mask).
    pub fn bytes(&self) -> usize {
        self.entries.iter().map(|(_, m)| m.bytes()).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Point, Surface};

    /// The nine-patch result must match an exact render of the same rectangle.
    #[test]
    fn nine_patch_matches_exact() {
        for &(rad, blur, w, h) in &[(8.0f32, 6, 60, 40), (0.0, 4, 20, 30), (12.0, 10, 70, 50), (5.0, 0, 30, 30)] {
            let sm = ShadowMask::new(rad, blur);
            let mut s = Surface::new(w + 2 * blur + 10, h + 2 * blur + 10);
            let r = Rect::new(blur + 5, blur + 5, w, h);
            s.canvas().draw_shadow(&sm, r, Color::BLACK);
            let exact = render(w, h, sm.radius, blur);
            let mut e = Surface::new(w + 2 * blur + 10, h + 2 * blur + 10);
            e.canvas().fill_mask(&exact, Point::new(5, 5), Color::BLACK);
            let mut maxdiff = 0;
            for (a, b) in s.pixels().iter().zip(e.pixels()) {
                maxdiff = maxdiff.max(((a >> 24) as i32 - (b >> 24) as i32).abs());
            }
            assert!(maxdiff <= 2, "rad={rad} blur={blur} diff={maxdiff}");
        }
    }

    /// Masks made for thin rectangles (one side below `min_size`) give exactly the pixels of
    /// the exact render, also clipped and over arbitrary backgrounds.
    #[test]
    fn sized_masks_are_exact() {
        let mut seed = 0x1234_5678u32;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let cases = [
            (14.0f32, 16, 1264, 48),
            (28.0, 32, 2544, 96),
            (21.0, 24, 1904, 72),
            (10.0, 6, 200, 7),
            (0.0, 4, 300, 3),
            (5.0, 3, 9, 120),
            (8.0, 9, 13, 11),
            (3.0, 0, 40, 4),
            (12.0, 10, 90, 1),
        ];
        for &(rad, blur, w, h) in &cases {
            for color in [Color::rgba(8, 36, 40, 60), Color::BLACK, Color::rgba(200, 10, 40, 255)] {
                let sm = ShadowMask::for_size(rad, blur, crate::Size::new(w, h));
                let (sw, shh) = (w + 2 * blur + 12, h + 2 * blur + 12);
                let bg: alloc::vec::Vec<u32> = (0..sw * shh).map(|_| if rnd() % 3 == 0 { 0 } else { rnd() | 0xFF00_0000 }).collect();
                let r = Rect::new(blur + 6, blur + 6, w, h);
                for clip in [Rect::new(0, 0, sw, shh), Rect::new(3, blur + 2, sw / 2, h)] {
                    let mut a = Surface::new(sw, shh);
                    a.pixels_mut().copy_from_slice(&bg);
                    let mut b = Surface::new(sw, shh);
                    b.pixels_mut().copy_from_slice(&bg);
                    {
                        let mut c = a.canvas();
                        c.set_clip(clip);
                        c.draw_shadow(&sm, r, color);
                    }
                    {
                        let mut c = b.canvas();
                        c.set_clip(clip);
                        let exact = render(w, h, sm.radius, blur);
                        c.fill_mask(&exact, Point::new(6, 6), color);
                    }
                    assert!(a.pixels() == b.pixels(), "rad={rad} blur={blur} {w}x{h} clip={clip:?}");
                }
            }
        }
        // The cache keys sized masks apart and reuses the plain one for big rectangles.
        let mut cache = ShadowCache::new(4);
        let big = cache.get_for(14.0, 16, crate::Size::new(500, 500)).bytes();
        assert_eq!(big, cache.get(14.0, 16).bytes());
        assert_eq!(cache.len(), 1);
        cache.get_for(14.0, 16, crate::Size::new(1264, 48));
        assert_eq!(cache.len(), 2);
        cache.get_for(14.0, 16, crate::Size::new(1264, 48));
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn occluded_matches_outside_hole() {
        let sm = ShadowMask::new(10.0, 16);
        let r = Rect::new(30, 30, 140, 100);
        let hole = r.inset(10, 10);
        let mut a = Surface::new(200, 170);
        a.canvas().draw_shadow(&sm, r, Color::BLACK);
        let mut b = Surface::new(200, 170);
        b.canvas().draw_shadow_occluded(&sm, r, Color::BLACK, hole);
        for y in 0..170 {
            for x in 0..200 {
                if !hole.contains(Point::new(x, y)) {
                    assert_eq!(a.pixel(x, y), b.pixel(x, y), "{x},{y}");
                }
            }
        }
        assert_eq!(b.pixel(100, 80), Some(0));
    }

    #[test]
    fn small_and_clipped() {
        let sm = ShadowMask::new(10.0, 12);
        let mut s = Surface::new(50, 50);
        let mut c = s.canvas();
        c.draw_shadow(&sm, Rect::new(10, 10, 5, 5), Color::BLACK);
        c.draw_shadow(&sm, Rect::new(-1000, -1000, 5000, 1020), Color::BLACK);
        c.draw_shadow(&sm, Rect::new(i32::MIN, i32::MIN, i32::MAX, i32::MAX), Color::BLACK);
        c.draw_shadow(&sm, Rect::new(i32::MAX - 10, 0, i32::MAX, 100), Color::BLACK);
        let mut cache = ShadowCache::new(2);
        cache.get(4.0, 4);
        cache.get(4.0, 4);
        cache.get(5.0, 4);
        cache.get(6.0, 4);
        assert_eq!(cache.len(), 2);
    }
}
