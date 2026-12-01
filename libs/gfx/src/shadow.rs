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
    /// Corner tile size `C`; the mask is `(2C+1)²`.
    corner: i32,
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
        let radius = to_i32(ceil(radius.max(0.0))).min(256);
        let blur = blur.clamp(0, 256);
        let corner = radius + 2 * blur;
        let inner = 2 * (radius + blur) + 1; // shape size inside the (2C+1)² mask
        ShadowMask { radius, blur, corner, mask: render(inner, inner, radius, blur) }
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
    /// rectangles are rendered from scratch on every call.
    pub fn min_size(&self) -> i32 {
        2 * (self.radius + self.blur)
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
        if r.w < mask.min_size() || r.h < mask.min_size() {
            // Slow path: exact mask for this size.
            let m = render(r.w, r.h, mask.radius, mask.blur);
            let at = r.origin().offset(-mask.blur, -mask.blur);
            self.fill_mask(&m, at, color);
            return;
        }
        let hole = self.to_abs(occluder);
        let c = mask.corner;
        let n = (2 * c + 1) as usize;
        let data = mask.mask.data();
        let c64 = c as i64;
        let map = |o: i64, len: i64| -> usize {
            if o < c64 { o as usize } else if o >= len - c64 { n - (len - o) as usize } else { c as usize }
        };
        // Column segments in absolute x: [left corner][solid middle][right corner].
        let (lx0, lx1) = (out.x, out.x.saturating_add(c));
        let (rx0, rx1) = (out.right().saturating_sub(c), out.right());
        for y in vis.y..vis.bottom() {
            let my = map(y as i64 - out.y as i64, (out.bottom() as i64 - out.y as i64).max(2 * c64));
            let mrow = &data[my * n..my * n + n];
            // Left corner columns.
            let (a, b) = (lx0.max(vis.x), lx1.min(vis.right()));
            if a < b {
                let m = &mrow[(a - out.x) as usize..(b - out.x) as usize];
                blend_mask_span(self.row_mut(y, a, b), m, color.0);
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
                let off = n - (out.right() - a) as usize;
                let m = &mrow[off..off + (b - a) as usize];
                blend_mask_span(self.row_mut(y, a, b), m, color.0);
            }
        }
    }
}

/// A small LRU cache of [`ShadowMask`]s keyed by (radius, blur), for compositors and toolkits
/// that draw a handful of shadow styles every frame.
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
        self.tick += 1;
        let r = to_i32(ceil(radius.max(0.0))).min(256);
        let b = blur.clamp(0, 256);
        let pos = self.entries.iter().position(|(_, m)| m.radius == r && m.blur == b);
        let i = match pos {
            Some(i) => i,
            None => {
                let m = ShadowMask::new(r as f32, b);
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
