//! Blits: copying/compositing one image onto a canvas, 1:1 or scaled.

use alloc::vec;
use alloc::vec::Vec;

use crate::color::{blend_over, lerp_px};
use crate::geom::{Point, Rect};
use crate::span;
use crate::surface::{Canvas, View};

/// How [`Canvas::blit`] combines source pixels with the destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlitMode {
    /// Replace destination pixels (alpha included).
    Copy,
    /// Source-over with the source's per-pixel alpha. Fully opaque and fully transparent runs
    /// take fast paths, so this is the right default for compositing windows.
    Over,
    /// Source-over with the source additionally multiplied by a global opacity (0..=255),
    /// e.g. for fading windows. `Opacity(255)` behaves like `Over`.
    Opacity(u8),
}

/// Sampling filter for [`Canvas::blit_scaled`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    /// Nearest neighbour: blocky, fastest.
    Nearest,
    /// Bilinear interpolation: smooth, for wallpapers and thumbnails.
    Bilinear,
}

impl Canvas<'_> {
    /// Draws the `src_rect` part of `src` with its top-left at local `at`.
    ///
    /// Both the source rectangle (against the source bounds) and the destination (against the
    /// clip) are clipped consistently, so any arguments are safe.
    pub fn blit(&mut self, src: &View<'_>, src_rect: Rect, at: Point, mode: BlitMode) {
        let sr = src_rect.intersect(&src.bounds());
        if sr.is_empty() {
            return;
        }
        // Destination of the clipped source rect, in absolute coordinates.
        let dx = at.x as i64 + (sr.x as i64 - src_rect.x as i64) + self.origin.x as i64;
        let dy = at.y as i64 + (sr.y as i64 - src_rect.y as i64) + self.origin.y as i64;
        let (Ok(dx), Ok(dy)) = (i32::try_from(dx), i32::try_from(dy)) else { return };
        let d = Rect::new(dx, dy, sr.w, sr.h).intersect(&self.clip);
        if d.is_empty() {
            return;
        }
        let sx = sr.x + (d.x - dx);
        let sy = sr.y + (d.y - dy);
        for i in 0..d.h {
            let s = src.row(sy + i, sx, sx + d.w);
            let row = self.row_mut(d.y + i, d.x, d.right());
            match mode {
                BlitMode::Copy => row.copy_from_slice(s),
                BlitMode::Over | BlitMode::Opacity(255) => span::blend_over_span(row, s),
                BlitMode::Opacity(0) => return,
                BlitMode::Opacity(o) => span::blend_over_opacity_span(row, s, o as u32),
            }
        }
    }

    /// Draws `src_rect` of `src` stretched to fill `dst_rect` (local), source-over.
    ///
    /// Meant for wallpapers and thumbnails rather than per-frame work. Sample positions use
    /// pixel centers, so a 1:1 scale reproduces the source exactly.
    pub fn blit_scaled(&mut self, src: &View<'_>, src_rect: Rect, dst_rect: Rect, filter: Filter) {
        let sr = src_rect.intersect(&src.bounds());
        if sr.is_empty() || dst_rect.is_empty() {
            return;
        }
        let dabs = self.to_abs(dst_rect);
        let d = dabs.intersect(&self.clip);
        if d.is_empty() {
            return;
        }
        // 16.16 steps (source pixels per destination pixel). Sizes are <= MAX_DIM so the
        // products below stay far from i64 limits.
        let step_x = ((sr.w as i64) << 16) / dst_rect.w as i64;
        let step_y = ((sr.h as i64) << 16) / dst_rect.h as i64;
        if filter == Filter::Bilinear {
            if step_x > 2 << 16 || step_y > 2 << 16 {
                self.blit_box(src, sr, dabs, d, step_x, step_y);
            } else {
                self.blit_bilinear(src, sr, dabs, d, step_x, step_y);
            }
            return;
        }
        let (max_x, max_y) = (sr.w as i64 - 1, sr.h as i64 - 1);
        for y in d.y..d.bottom() {
            let iy = y as i64 - dabs.y as i64;
            let syi = ((iy * step_y + step_y / 2) >> 16).clamp(0, max_y) as i32;
            let srow = src.row(sr.y + syi, sr.x, sr.right());
            let row = self.row_mut(y, d.x, d.right());
            let mut fx = (d.x as i64 - dabs.x as i64) * step_x + step_x / 2;
            for p in row.iter_mut() {
                let sxi = (fx >> 16).clamp(0, max_x) as usize;
                *p = blend_over(*p, srow[sxi]);
                fx += step_x;
            }
        }
    }

    /// Bilinear scaling of `sr` to `dabs`, painting `d` (both absolute). Separable: each
    /// source row is interpolated horizontally once (consecutive destination rows mostly
    /// share a source row) into one of two row buffers, then rows are blended vertically.
    /// The arithmetic per pixel is exactly the 2-D one (`lerp(lerp(a, b, wx), lerp(c, e, wx),
    /// wy)`), just not repeated.
    fn blit_bilinear(&mut self, src: &View<'_>, sr: Rect, dabs: Rect, d: Rect, step_x: i64, step_y: i64) {
        let (max_x, max_y) = (sr.w as i64 - 1, sr.h as i64 - 1);
        // Per destination column: left source column and horizontal weight.
        let cols: Vec<(u32, u32)> = (d.x..d.right())
            .map(|x| {
                let fx = (x as i64 - dabs.x as i64) * step_x + step_x / 2 - 0x8000;
                let fxc = fx.clamp(0, max_x << 16);
                ((fxc >> 16) as u32, ((fxc >> 8) & 0xFF) as u32)
            })
            .collect();
        let w = cols.len();
        let mut bufs = [vec![0u32; w], vec![0u32; w]];
        let mut tags = [i32::MIN; 2];
        let hrow = |buf: &mut [u32], sy: i32| {
            let r = src.row(sr.y + sy, sr.x, sr.right());
            for (o, &(x0, wx)) in buf.iter_mut().zip(&cols) {
                let x0 = x0 as usize;
                let x1 = (x0 + 1).min(max_x as usize);
                *o = lerp_px(r[x0], r[x1], wx);
            }
        };
        for y in d.y..d.bottom() {
            let iy = y as i64 - dabs.y as i64;
            let fyc = (iy * step_y + step_y / 2 - 0x8000).clamp(0, max_y << 16);
            let y0 = (fyc >> 16) as i32;
            let y1 = (y0 + 1).min(max_y as i32);
            let wy = ((fyc >> 8) & 0xFF) as u32;
            for sy in [y0, y1] {
                if tags[0] != sy && tags[1] != sy {
                    // Replace the buffer that is not holding the other row this one needs.
                    let other = if sy == y0 { y1 } else { y0 };
                    let k = if tags[0] == other { 1 } else { 0 };
                    hrow(&mut bufs[k], sy);
                    tags[k] = sy;
                }
            }
            let (top, bot) = (&bufs[(tags[0] != y0) as usize], &bufs[(tags[0] != y1) as usize]);
            let row = self.row_mut(y, d.x, d.right());
            for ((p, &t), &b) in row.iter_mut().zip(top.iter()).zip(bot.iter()) {
                *p = blend_over(*p, lerp_px(t, b, wy));
            }
        }
    }
}

impl Canvas<'_> {
    /// Area-averaging downscale (used by `Filter::Bilinear` when shrinking by more than 2×,
    /// where bilinear sampling would alias).
    fn blit_box(&mut self, src: &View<'_>, sr: Rect, dabs: Rect, d: Rect, step_x: i64, step_y: i64) {
        let span = |i: i64, step: i64, max: i64| -> (usize, usize) {
            let a = ((i * step) >> 16).clamp(0, max);
            let b = (((i + 1) * step) >> 16).clamp(a + 1, max + 1);
            (a as usize, b as usize)
        };
        // Source columns any destination pixel of `d` reads.
        let first = span(d.x as i64 - dabs.x as i64, step_x, sr.w as i64 - 1).0;
        let last = span(d.right() as i64 - 1 - dabs.x as i64, step_x, sr.w as i64 - 1).1;
        let n_cols = last - first;
        // Per source column, the channel sums over the destination row's source rows
        // (at most 255 * MAX_DIM each: fits u32). Integer sums, so the order of additions
        // does not change the averages.
        let mut sums = vec![0u32; 4 * n_cols];
        for y in d.y..d.bottom() {
            let (y0, y1) = span(y as i64 - dabs.y as i64, step_y, sr.h as i64 - 1);
            sums.fill(0);
            {
                let (sa, rest) = sums.split_at_mut(n_cols);
                let (sr_, rest) = rest.split_at_mut(n_cols);
                let (sg, sb) = rest.split_at_mut(n_cols);
                for sy in y0..y1 {
                    let row = &src.row(sr.y + sy as i32, sr.x, sr.right())[first..last];
                    for ((((&p, a), r), g), b) in row.iter().zip(sa.iter_mut()).zip(sr_.iter_mut()).zip(sg.iter_mut()).zip(sb.iter_mut()) {
                        *a += p >> 24;
                        *r += (p >> 16) & 255;
                        *g += (p >> 8) & 255;
                        *b += p & 255;
                    }
                }
            }
            for x in d.x..d.right() {
                let (x0, x1) = span(x as i64 - dabs.x as i64, step_x, sr.w as i64 - 1);
                let n = ((y1 - y0) * (x1 - x0)) as u64;
                let (c0, c1) = (x0 - first, x1 - first);
                let sum = |k: usize| sums[k * n_cols + c0..k * n_cols + c1].iter().map(|&v| v as u64).sum::<u64>();
                let avg = |v: u64| ((v + n / 2) / n) as u32;
                let px = avg(sum(0)) << 24 | avg(sum(1)) << 16 | avg(sum(2)) << 8 | avg(sum(3));
                let i = y as usize * self.stride + x as usize;
                self.px[i] = blend_over(self.px[i], px);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::color::{blend_over, lerp_px};
    use crate::surface::{Canvas, View};
    use crate::{BlitMode, Color, Filter, Point, Rect, Surface};

    /// The previous implementation (2-D bilinear per pixel, per-pixel box sums).
    trait Reference {
        fn ref_scaled(&mut self, src: &View<'_>, src_rect: Rect, dst_rect: Rect, filter: Filter);
        fn ref_box(&mut self, src: &View<'_>, sr: Rect, dabs: Rect, d: Rect, step_x: i64, step_y: i64);
    }

    impl Reference for Canvas<'_> {
        fn ref_scaled(&mut self, src: &View<'_>, src_rect: Rect, dst_rect: Rect, filter: Filter) {
            let sr = src_rect.intersect(&src.bounds());
            if sr.is_empty() || dst_rect.is_empty() {
                return;
            }
            let dabs = self.to_abs(dst_rect);
            let d = dabs.intersect(&self.clip);
            if d.is_empty() {
                return;
            }
            // 16.16 steps (source pixels per destination pixel). Sizes are <= MAX_DIM so the
            // products below stay far from i64 limits.
            let step_x = ((sr.w as i64) << 16) / dst_rect.w as i64;
            let step_y = ((sr.h as i64) << 16) / dst_rect.h as i64;
            let max_x = sr.w as i64 - 1;
            let max_y = sr.h as i64 - 1;
            if filter == Filter::Bilinear && (step_x > 2 << 16 || step_y > 2 << 16) {
                self.ref_box(src, sr, dabs, d, step_x, step_y);
                return;
            }
            for y in d.y..d.bottom() {
                let iy = y as i64 - dabs.y as i64;
                // Source coordinate of this pixel's center, minus 0.5 for bilinear sampling.
                let fy = iy * step_y + step_y / 2 - 0x8000;
                let row = self.row_mut(y, d.x, d.right());
                match filter {
                    Filter::Nearest => {
                        let syi = ((fy + 0x8000) >> 16).clamp(0, max_y) as i32;
                        let srow = src.row(sr.y + syi, sr.x, sr.right());
                        let mut fx = (d.x as i64 - dabs.x as i64) * step_x + step_x / 2;
                        for p in row.iter_mut() {
                            let sxi = (fx >> 16).clamp(0, max_x) as usize;
                            *p = blend_over(*p, srow[sxi]);
                            fx += step_x;
                        }
                    }
                    Filter::Bilinear => {
                        let fyc = fy.clamp(0, max_y << 16);
                        let y0 = (fyc >> 16) as i32;
                        let y1 = (y0 + 1).min(max_y as i32);
                        let wy = ((fyc >> 8) & 0xFF) as u32;
                        let r0 = src.row(sr.y + y0, sr.x, sr.right());
                        let r1 = src.row(sr.y + y1, sr.x, sr.right());
                        let mut fx = (d.x as i64 - dabs.x as i64) * step_x + step_x / 2 - 0x8000;
                        for p in row.iter_mut() {
                            let fxc = fx.clamp(0, max_x << 16);
                            let x0 = (fxc >> 16) as usize;
                            let x1 = (x0 + 1).min(max_x as usize);
                            let wx = ((fxc >> 8) & 0xFF) as u32;
                            let top = lerp_px(r0[x0], r0[x1], wx);
                            let bot = lerp_px(r1[x0], r1[x1], wx);
                            *p = blend_over(*p, lerp_px(top, bot, wy));
                            fx += step_x;
                        }
                    }
                }
            }
        }

        fn ref_box(&mut self, src: &View<'_>, sr: Rect, dabs: Rect, d: Rect, step_x: i64, step_y: i64) {
            let span = |i: i64, step: i64, max: i64| -> (usize, usize) {
                let a = ((i * step) >> 16).clamp(0, max);
                let b = (((i + 1) * step) >> 16).clamp(a + 1, max + 1);
                (a as usize, b as usize)
            };
            for y in d.y..d.bottom() {
                let (y0, y1) = span(y as i64 - dabs.y as i64, step_y, sr.h as i64 - 1);
                for x in d.x..d.right() {
                    let (x0, x1) = span(x as i64 - dabs.x as i64, step_x, sr.w as i64 - 1);
                    let n = ((y1 - y0) * (x1 - x0)) as u64;
                    let mut ch = [0u64; 4];
                    for sy in y0..y1 {
                        for &p in &src.row(sr.y + sy as i32, sr.x, sr.right())[x0..x1] {
                            ch[0] += (p >> 24) as u64;
                            ch[1] += ((p >> 16) & 255) as u64;
                            ch[2] += ((p >> 8) & 255) as u64;
                            ch[3] += (p & 255) as u64;
                        }
                    }
                    let avg = |v: u64| ((v + n / 2) / n) as u32;
                    let px = avg(ch[0]) << 24 | avg(ch[1]) << 16 | avg(ch[2]) << 8 | avg(ch[3]);
                    let i = y as usize * self.stride + x as usize;
                    self.px[i] = blend_over(self.px[i], px);
                }
            }
        }
        }


    #[test]
    fn scaled_paths_match_reference() {
        let mut seed = 0x2545_F491u32;
        let mut rnd = move |n: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed % n.max(1)
        };
        for i in 0..600 {
            let (sw, sh) = (1 + rnd(90) as i32, 1 + rnd(70) as i32);
            let mut src = Surface::new(sw, sh);
            for p in src.pixels_mut() {
                let a = [0u32, 255, 255, rnd(256)][rnd(4) as usize];
                *p = Color::rgba(rnd(256) as u8, rnd(256) as u8, rnd(256) as u8, a as u8).0;
            }
            let sr = if i % 3 == 0 { Rect::new(rnd(10) as i32 - 3, rnd(10) as i32 - 3, 1 + rnd(90) as i32, 1 + rnd(70) as i32) } else { src.bounds() };
            // Every fifth case shrinks by more than 2x (the box-filter path).
            let big = if i % 5 == 0 { 30 } else { 200 };
            let dst = Rect::new(rnd(30) as i32 - 10, rnd(30) as i32 - 10, 1 + rnd(big) as i32, 1 + rnd(big * 4 / 5) as i32);
            let (cw, ch) = (180, 150);
            let bg: alloc::vec::Vec<u32> = (0..cw * ch).map(|_| rnd(u32::MAX) | 0xFF00_0000).collect();
            let clip = if i % 4 == 0 { Rect::new(rnd(60) as i32, rnd(60) as i32, rnd(120) as i32, rnd(100) as i32) } else { Rect::new(0, 0, cw, ch) };
            for f in [Filter::Bilinear, Filter::Nearest] {
                let mut a = Surface::new(cw, ch);
                a.pixels_mut().copy_from_slice(&bg);
                let mut b = Surface::new(cw, ch);
                b.pixels_mut().copy_from_slice(&bg);
                {
                    let mut c = a.canvas();
                    c.set_clip(clip);
                    c.blit_scaled(&src.view(), sr, dst, f);
                }
                {
                    let mut c = b.canvas();
                    c.set_clip(clip);
                    c.ref_scaled(&src.view(), sr, dst, f);
                }
                assert!(a.pixels() == b.pixels(), "case {i} {f:?}: src {sw}x{sh} {sr:?} -> {dst:?} clip {clip:?}");
            }
        }
    }

    fn pattern(w: i32, h: i32) -> Surface<'static> {
        let mut s = Surface::new(w, h);
        for (i, p) in s.pixels_mut().iter_mut().enumerate() {
            let a = [0u32, 255, 128, 255, 40][i % 5];
            *p = Color::rgba((i * 7) as u8, (i * 13) as u8, (i * 3) as u8, a as u8).0;
        }
        s
    }

    #[test]
    fn blit_clipping_matches_reference() {
        let src = pattern(7, 5);
        for &(x, y) in &[(-3, -2), (0, 0), (4, 3), (8, 8), (-7, 0), (i32::MAX, 0), (i32::MIN, i32::MIN)] {
            for mode in [BlitMode::Copy, BlitMode::Over, BlitMode::Opacity(100)] {
                let mut dst = Surface::new(9, 6);
                dst.canvas().clear(Color::rgb(10, 20, 30));
                let src_rect = Rect::new(-1, 1, 6, 10);
                dst.canvas().blit(&src.view(), src_rect, Point::new(x, y), mode);
                for dy in 0..6 {
                    for dx in 0..9 {
                        let sx = dx as i64 - x as i64 + src_rect.x as i64;
                        let sy = dy as i64 - y as i64 + src_rect.y as i64;
                        let base = Color::rgb(10, 20, 30).0;
                        let in_src = sx >= 0 && sy >= 0 && sx < 7 && sy < 5
                            && sx >= src_rect.x as i64 && sx < src_rect.right() as i64
                            && sy >= src_rect.y as i64 && sy < src_rect.bottom() as i64;
                        let want = if in_src {
                            let s = src.pixel(sx as i32, sy as i32).unwrap();
                            match mode {
                                BlitMode::Copy => s,
                                BlitMode::Over => crate::blend_over(base, s),
                                BlitMode::Opacity(o) => crate::blend_over(base, crate::mul_alpha(s, o as u32)),
                            }
                        } else {
                            base
                        };
                        assert_eq!(dst.pixel(dx, dy), Some(want), "at {x},{y} px {dx},{dy} {mode:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn scaled_identity_and_bounds() {
        let mut src = pattern(6, 4);
        for p in src.pixels_mut() {
            *p |= 0xFF00_0000;
        }
        for f in [Filter::Nearest, Filter::Bilinear] {
            let mut dst = Surface::new(6, 4);
            let db = dst.bounds();
            dst.canvas().blit_scaled(&src.view(), src.bounds(), db, f);
            assert_eq!(dst.pixels(), src.pixels(), "{f:?}");
            // Huge and degenerate targets must not panic.
            let mut c = dst.canvas();
            c.blit_scaled(&src.view(), src.bounds(), Rect::new(-16000, -16000, 32000, 32000), f);
            c.blit_scaled(&src.view(), Rect::new(5, 3, 100, 100), Rect::new(0, 0, 3, 3), f);
            c.blit_scaled(&src.view(), src.bounds(), Rect::new(0, 0, 0, 3), f);
        }
    }
}
