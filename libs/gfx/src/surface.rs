//! Pixel buffers: [`Surface`] (owned or borrowed memory), [`View`] (read-only) and
//! [`Canvas`] (the clipped drawing target every drawing operation is a method of).

use alloc::vec;
use alloc::vec::Vec;

use crate::color::Color;
use crate::geom::{Point, Rect, Size};
use crate::span;

/// Largest width or height accepted for any surface or view. Keeping coordinates below this
/// leaves headroom for the 16.16 fixed-point math in the raster loops.
pub const MAX_DIM: i32 = 16384;

/// Checks that a `width × height` image with `stride` fits in `len` pixels.
fn layout_ok(len: usize, width: i32, height: i32, stride: usize) -> bool {
    if !(0..=MAX_DIM).contains(&width) || !(0..=MAX_DIM).contains(&height) {
        return false;
    }
    if stride < width as usize {
        return false;
    }
    if height == 0 || width == 0 {
        return true;
    }
    match (height as usize - 1).checked_mul(stride).and_then(|v| v.checked_add(width as usize)) {
        Some(need) => need <= len,
        None => false,
    }
}

enum Pixels<'a> {
    Owned(Vec<u32>),
    Borrowed(&'a mut [u32]),
}

/// A pixel buffer of premultiplied `0xAARRGGBB` pixels that either owns its memory
/// ([`Surface::new`]) or borrows external memory such as a shared-memory window surface or the
/// framebuffer ([`Surface::from_slice`]).
///
/// Draw into it through [`Surface::canvas`]; read it (e.g. as a blit source) through
/// [`Surface::view`].
pub struct Surface<'a> {
    px: Pixels<'a>,
    width: i32,
    height: i32,
    stride: usize,
}

impl Surface<'static> {
    /// Allocates a `width × height` surface cleared to transparent. Dimensions are clamped to
    /// `0..=MAX_DIM`.
    pub fn new(width: i32, height: i32) -> Surface<'static> {
        let w = width.clamp(0, MAX_DIM);
        let h = height.clamp(0, MAX_DIM);
        Surface { px: Pixels::Owned(vec![0; w as usize * h as usize]), width: w, height: h, stride: w as usize }
    }
}

impl<'a> Surface<'a> {
    /// Wraps external memory. `stride` is in pixels. Returns `None` if the slice is too short
    /// for the layout or a dimension exceeds [`MAX_DIM`].
    pub fn from_slice(px: &'a mut [u32], width: i32, height: i32, stride: usize) -> Option<Surface<'a>> {
        if !layout_ok(px.len(), width, height, stride) {
            return None;
        }
        Some(Surface { px: Pixels::Borrowed(px), width, height, stride })
    }

    /// Width in pixels.
    pub fn width(&self) -> i32 {
        self.width
    }
    /// Height in pixels.
    pub fn height(&self) -> i32 {
        self.height
    }
    /// Distance between rows, in pixels.
    pub fn stride(&self) -> usize {
        self.stride
    }
    /// Width and height.
    pub fn size(&self) -> Size {
        Size::new(self.width, self.height)
    }
    /// `(0, 0, width, height)`.
    pub fn bounds(&self) -> Rect {
        Rect::new(0, 0, self.width, self.height)
    }

    /// The raw pixel memory (rows `stride` apart).
    pub fn pixels(&self) -> &[u32] {
        match &self.px {
            Pixels::Owned(v) => v,
            Pixels::Borrowed(s) => s,
        }
    }

    /// The raw pixel memory, mutable.
    pub fn pixels_mut(&mut self) -> &mut [u32] {
        match &mut self.px {
            Pixels::Owned(v) => v,
            Pixels::Borrowed(s) => s,
        }
    }

    /// Pixel at `(x, y)`, or `None` outside the surface.
    pub fn pixel(&self, x: i32, y: i32) -> Option<u32> {
        self.view().pixel(x, y)
    }

    /// A read-only view of the whole surface (e.g. to use it as a blit source).
    pub fn view(&self) -> View<'_> {
        View { px: self.pixels(), width: self.width, height: self.height, stride: self.stride }
    }

    /// A canvas drawing into the whole surface.
    pub fn canvas(&mut self) -> Canvas<'_> {
        let (w, h, stride) = (self.width, self.height, self.stride);
        let bounds = Rect::new(0, 0, w, h);
        Canvas { px: self.pixels_mut(), stride, origin: Point::ZERO, bounds, clip: bounds }
    }
}

/// A read-only image: borrowed pixels with width, height and stride. Used as the source of
/// blits; can wrap any memory (e.g. a client's shared-memory surface in the compositor).
#[derive(Clone, Copy)]
pub struct View<'a> {
    px: &'a [u32],
    width: i32,
    height: i32,
    stride: usize,
}

impl<'a> View<'a> {
    /// Wraps external memory; `None` if the slice is too short or a dimension is too large.
    pub fn new(px: &'a [u32], width: i32, height: i32, stride: usize) -> Option<View<'a>> {
        if !layout_ok(px.len(), width, height, stride) {
            return None;
        }
        Some(View { px, width, height, stride })
    }

    /// Width in pixels.
    pub fn width(&self) -> i32 {
        self.width
    }
    /// Height in pixels.
    pub fn height(&self) -> i32 {
        self.height
    }
    /// `(0, 0, width, height)`.
    pub fn bounds(&self) -> Rect {
        Rect::new(0, 0, self.width, self.height)
    }

    /// Pixel at `(x, y)`, or `None` outside the view.
    pub fn pixel(&self, x: i32, y: i32) -> Option<u32> {
        if x < 0 || y < 0 || x >= self.width || y >= self.height {
            return None;
        }
        self.px.get(y as usize * self.stride + x as usize).copied()
    }

    /// Row `y` limited to columns `x0..x1` (caller guarantees validity).
    #[inline]
    pub(crate) fn row(&self, y: i32, x0: i32, x1: i32) -> &'a [u32] {
        let s = y as usize * self.stride;
        &self.px[s + x0 as usize..s + x1 as usize]
    }

    /// A sub-view of `r` (clipped to the view).
    pub fn sub(&self, r: Rect) -> View<'a> {
        let r = r.intersect(&self.bounds());
        if r.is_empty() {
            return View { px: &[], width: 0, height: 0, stride: 0 };
        }
        let start = r.y as usize * self.stride + r.x as usize;
        View { px: &self.px[start..], width: r.w, height: r.h, stride: self.stride }
    }
}

/// A drawing target: a mutable pixel buffer plus a clip rectangle and an origin.
///
/// All coordinates passed to drawing methods are relative to the canvas origin. Every
/// operation is clipped against [`Canvas::clip`] and can never write outside it, whatever the
/// arguments. [`Canvas::sub`] creates a nested canvas for a child area (the toolkit gives each
/// widget one), which can only ever narrow the drawable area.
pub struct Canvas<'a> {
    pub(crate) px: &'a mut [u32],
    pub(crate) stride: usize,
    /// Absolute buffer position of local `(0, 0)`.
    pub(crate) origin: Point,
    /// Absolute area this canvas may ever draw to (fixed at creation).
    bounds: Rect,
    /// Absolute current clip, always inside `bounds`.
    pub(crate) clip: Rect,
}

impl<'a> Canvas<'a> {
    /// A canvas over external memory (`None` if the layout does not fit the slice).
    pub fn new(px: &'a mut [u32], width: i32, height: i32, stride: usize) -> Option<Canvas<'a>> {
        if !layout_ok(px.len(), width, height, stride) {
            return None;
        }
        let bounds = Rect::new(0, 0, width, height);
        Some(Canvas { px, stride, origin: Point::ZERO, bounds, clip: bounds })
    }

    /// The drawable area in local coordinates (what [`Canvas::set_clip`] can at most restore).
    pub fn bounds(&self) -> Rect {
        self.bounds.translate(-self.origin.x, -self.origin.y)
    }

    /// Size of the drawable area.
    pub fn size(&self) -> Size {
        self.bounds.size()
    }

    /// The current clip in local coordinates.
    pub fn clip(&self) -> Rect {
        self.clip.translate(-self.origin.x, -self.origin.y)
    }

    /// Sets the clip to `r ∩ bounds` (local coordinates).
    pub fn set_clip(&mut self, r: Rect) {
        self.clip = self.to_abs(r).intersect(&self.bounds);
    }

    /// Narrows the clip to `clip ∩ r` (local coordinates).
    pub fn intersect_clip(&mut self, r: Rect) {
        self.clip = self.to_abs(r).intersect(&self.clip);
    }

    /// Resets the clip to the full bounds.
    pub fn reset_clip(&mut self) {
        self.clip = self.bounds;
    }

    /// A nested canvas whose origin is `r`'s top-left corner and whose bounds are
    /// `r ∩ current clip`. Drawing through it can never touch pixels outside that area.
    pub fn sub(&mut self, r: Rect) -> Canvas<'_> {
        let abs = self.to_abs(r);
        let bounds = abs.intersect(&self.clip);
        Canvas {
            px: self.px,
            stride: self.stride,
            origin: abs.origin(),
            bounds,
            clip: bounds,
        }
    }

    #[inline]
    pub(crate) fn to_abs(&self, r: Rect) -> Rect {
        r.translate(self.origin.x, self.origin.y)
    }

    /// Local rect → clipped absolute rect.
    #[inline]
    pub(crate) fn clip_abs(&self, r: Rect) -> Rect {
        self.to_abs(r).intersect(&self.clip)
    }

    /// Absolute row `y`, columns `x0..x1` (must lie inside the clip).
    #[inline]
    pub(crate) fn row_mut(&mut self, y: i32, x0: i32, x1: i32) -> &mut [u32] {
        let s = y as usize * self.stride;
        &mut self.px[s + x0 as usize..s + x1 as usize]
    }

    /// Pixel at local `(x, y)`, or `None` if outside the clip.
    pub fn pixel(&self, x: i32, y: i32) -> Option<u32> {
        let p = Point::new(x.saturating_add(self.origin.x), y.saturating_add(self.origin.y));
        if !self.clip.contains(p) {
            return None;
        }
        Some(self.px[p.y as usize * self.stride + p.x as usize])
    }

    /// Writes one pixel (no blending) if it is inside the clip.
    pub fn set_pixel(&mut self, x: i32, y: i32, c: Color) {
        let p = Point::new(x.saturating_add(self.origin.x), y.saturating_add(self.origin.y));
        if self.clip.contains(p) {
            self.px[p.y as usize * self.stride + p.x as usize] = c.0;
        }
    }

    /// Replaces every pixel in the clip with `c` (no blending).
    pub fn clear(&mut self, c: Color) {
        let r = self.clip;
        for y in r.y..r.bottom() {
            self.row_mut(y, r.x, r.right()).fill(c.0);
        }
    }

    /// Replaces the pixels of `r` with `c` (no blending), e.g. to punch transparent holes.
    pub fn fill_rect_copy(&mut self, r: Rect, c: Color) {
        let r = self.clip_abs(r);
        for y in r.y..r.bottom() {
            self.row_mut(y, r.x, r.right()).fill(c.0);
        }
    }

    /// Fills `r` with `c`, blending (source-over) if `c` is not opaque.
    pub fn fill_rect(&mut self, r: Rect, c: Color) {
        let r = self.clip_abs(r);
        if r.is_empty() || c.0 == 0 {
            return;
        }
        for y in r.y..r.bottom() {
            span::paint_solid(self.row_mut(y, r.x, r.right()), c.0);
        }
    }

    /// Horizontal 1-pixel line from `(x, y)` covering `len` pixels to the right.
    pub fn hline(&mut self, x: i32, y: i32, len: i32, c: Color) {
        self.fill_rect(Rect::new(x, y, len, 1), c);
    }

    /// Vertical 1-pixel line from `(x, y)` covering `len` pixels downwards.
    pub fn vline(&mut self, x: i32, y: i32, len: i32, c: Color) {
        self.fill_rect(Rect::new(x, y, 1, len), c);
    }

    /// Outline of `r` drawn inside it, `width` pixels thick (pixel-aligned, not anti-aliased).
    pub fn stroke_rect(&mut self, r: Rect, width: i32, c: Color) {
        if r.is_empty() || width <= 0 {
            return;
        }
        let w = width.min(r.w).min(r.h);
        if 2 * w as i64 >= r.w as i64 || 2 * w as i64 >= r.h as i64 {
            self.fill_rect(r, c);
            return;
        }
        self.fill_rect(Rect::new(r.x, r.y, r.w, w), c);
        self.fill_rect(Rect::new(r.x, r.bottom() - w, r.w, w), c);
        self.fill_rect(Rect::new(r.x, r.y + w, w, r.h - 2 * w), c);
        self.fill_rect(Rect::new(r.right() - w, r.y + w, w, r.h - 2 * w), c);
    }

    /// Moves the pixels of `src` (local) so its top-left lands at `dst` (local), like a
    /// terminal scroll. Overlap is handled; both rectangles are clipped.
    pub fn copy_within(&mut self, src: Rect, dst: Point) {
        let src_abs = self.clip_abs(src);
        if src_abs.is_empty() {
            return;
        }
        // Where the clipped source lands, then clip the destination too.
        let dx = dst.x as i64 - src.x as i64;
        let dy = dst.y as i64 - src.y as i64;
        let (Ok(dx), Ok(dy)) = (i32::try_from(dx), i32::try_from(dy)) else { return };
        let d = src_abs.translate(dx, dy).intersect(&self.clip);
        if d.is_empty() {
            return;
        }
        let s = d.translate(-dx, -dy);
        let w = d.w as usize;
        let rows: &mut dyn Iterator<Item = i32> =
            if dy > 0 { &mut (0..d.h).rev() } else { &mut (0..d.h) };
        for i in rows {
            let so = (s.y + i) as usize * self.stride + s.x as usize;
            let dofs = (d.y + i) as usize * self.stride + d.x as usize;
            self.px.copy_within(so..so + w, dofs);
        }
    }

    /// Paints `c` through an 8-bit coverage mask whose top-left lands at local `at`.
    pub fn fill_mask(&mut self, mask: &crate::Mask, at: Point, c: Color) {
        self.fill_coverage(mask.data(), mask.width(), mask.height(), at, c);
    }

    /// Paints `c` through raw coverage rows (`w × h`, tightly packed).
    pub(crate) fn fill_coverage(&mut self, cov: &[u8], w: i32, h: i32, at: Point, c: Color) {
        self.fill_coverage_lut(cov, w, h, at, c, None);
    }

    /// Paints `c` through raw coverage rows, optionally remapping coverage through `lut`.
    pub(crate) fn fill_coverage_lut(&mut self, cov: &[u8], w: i32, h: i32, at: Point, c: Color, lut: Option<&[u8; 256]>) {
        if w <= 0 || h <= 0 || c.0 == 0 || cov.len() < w as usize * h as usize {
            return;
        }
        let dst = self.clip_abs(Rect::new(at.x, at.y, w, h));
        if dst.is_empty() {
            return;
        }
        let ax = at.x.saturating_add(self.origin.x);
        let ay = at.y.saturating_add(self.origin.y);
        let mx = (dst.x - ax) as usize;
        for y in dst.y..dst.bottom() {
            let my = (y - ay) as usize;
            let m0 = my * w as usize + mx;
            let m = &cov[m0..m0 + dst.w as usize];
            let row = self.row_mut(y, dst.x, dst.right());
            match lut {
                Some(l) => span::blend_mask_span_lut(row, m, l, c.0),
                None => span::blend_mask_span(row, m, c.0),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surface_layouts() {
        let mut mem = [0u32; 100];
        assert!(Surface::from_slice(&mut mem, 10, 10, 10).is_some());
        assert!(Surface::from_slice(&mut mem, 10, 11, 10).is_none());
        assert!(Surface::from_slice(&mut mem, 10, 10, 9).is_none());
        assert!(Surface::from_slice(&mut mem, 9, 10, 11).is_none());
        assert!(Surface::from_slice(&mut mem, 9, 9, 11).is_some());
        assert!(Surface::from_slice(&mut mem, -1, 10, 10).is_none());
        assert!(Surface::from_slice(&mut mem, 0, 0, 0).is_some());
        assert!(View::new(&mem, 1, usize::MAX as i32, usize::MAX).is_none());
        let s = Surface::new(-5, i32::MAX);
        assert_eq!(s.width(), 0);
        assert_eq!(s.height(), MAX_DIM);
    }

    #[test]
    fn clipping_edge_cases() {
        let mut s = Surface::new(8, 8);
        let mut c = s.canvas();
        c.fill_rect(Rect::new(-100, -100, 102, 101), Color::WHITE);
        c.fill_rect(Rect::new(i32::MIN, i32::MIN, i32::MAX, i32::MAX), Color::RED);
        c.fill_rect(Rect::new(i32::MAX - 1, 0, i32::MAX, 5), Color::RED);
        c.fill_rect(Rect::new(7, 7, i32::MAX, i32::MAX), Color::BLUE);
        c.fill_rect(Rect::new(20, 20, 4, 4), Color::RED);
        c.fill_rect(Rect::new(2, 2, 0, 4), Color::RED);
        c.fill_rect(Rect::new(2, 2, -3, 4), Color::RED);
        c.stroke_rect(Rect::new(i32::MIN, 0, 5, 5), 3, Color::RED);
        c.hline(-5, 3, 7, Color::GREEN);
        c.copy_within(Rect::new(-1000, -1000, i32::MAX, i32::MAX), Point::new(i32::MAX, 3));
        c.copy_within(Rect::new(i32::MIN, 0, i32::MAX, 2), Point::new(i32::MAX, 0));
        assert_eq!(s.pixel(0, 0), Some(0xFFFF_FFFF));
        assert_eq!(s.pixel(1, 0), Some(0xFFFF_FFFF));
        assert_eq!(s.pixel(2, 0), Some(0));
        assert_eq!(s.pixel(1, 3), Some(Color::GREEN.0));
        assert_eq!(s.pixel(2, 3), Some(0));
        assert_eq!(s.pixel(7, 7), Some(Color::BLUE.0));
        assert_eq!(s.pixel(6, 7), Some(0));
    }

    #[test]
    fn sub_canvas_cannot_escape() {
        let mut s = Surface::new(10, 10);
        {
            let mut c = s.canvas();
            c.set_clip(Rect::new(2, 2, 6, 6));
            let mut sub = c.sub(Rect::new(4, 4, 100, 100));
            assert_eq!(sub.bounds(), Rect::new(0, 0, 4, 4));
            sub.set_clip(Rect::new(-50, -50, 500, 500));
            sub.clear(Color::WHITE);
            sub.fill_rect(Rect::new(-1, -1, 1, 1), Color::RED);
            let mut sub2 = sub.sub(Rect::new(1, 1, 1, 1));
            sub2.fill_rect(Rect::new(0, 0, 50, 50), Color::BLUE);
            assert_eq!(sub2.pixel(0, 0), Some(Color::BLUE.0));
            assert_eq!(sub2.pixel(1, 0), None);
        }
        for y in 0..10 {
            for x in 0..10 {
                let inside = (4..8).contains(&x) && (4..8).contains(&y);
                let p = s.pixel(x, y).unwrap();
                if x == 5 && y == 5 {
                    assert_eq!(p, Color::BLUE.0);
                } else if inside {
                    assert_eq!(p, 0xFFFF_FFFF, "{x},{y}");
                } else {
                    assert_eq!(p, 0, "{x},{y}");
                }
            }
        }
    }

    #[test]
    fn copy_within_overlap() {
        let mut s = Surface::new(4, 4);
        for (i, p) in s.pixels_mut().iter_mut().enumerate() {
            *p = i as u32;
        }
        s.canvas().copy_within(Rect::new(0, 0, 4, 3), Point::new(0, 1));
        assert_eq!(&s.pixels()[4..8], &[0, 1, 2, 3]);
        assert_eq!(&s.pixels()[12..16], &[8, 9, 10, 11]);
        s.canvas().copy_within(Rect::new(1, 0, 3, 4), Point::new(0, 0));
        assert_eq!(&s.pixels()[0..4], &[1, 2, 3, 3]);
    }
}
