//! [`Mask`]: an 8-bit coverage (alpha) image, with box/Gaussian-like blur.

use alloc::vec;
use alloc::vec::Vec;

use crate::surface::MAX_DIM;

/// An 8-bit coverage image (`0` = transparent, `255` = fully covered), rows tightly packed.
///
/// Produced by the path rasterizer and used for glyphs and shadows; painted with
/// [`Canvas::fill_mask`](crate::Canvas::fill_mask).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Mask {
    width: i32,
    height: i32,
    data: Vec<u8>,
}

impl Mask {
    /// A zeroed mask; dimensions are clamped to `0..=MAX_DIM`.
    pub fn new(width: i32, height: i32) -> Mask {
        let w = width.clamp(0, MAX_DIM);
        let h = height.clamp(0, MAX_DIM);
        Mask { width: w, height: h, data: vec![0; w as usize * h as usize] }
    }

    /// Wraps existing data (`None` if `data.len() != width * height` or dimensions are invalid).
    pub fn from_vec(width: i32, height: i32, data: Vec<u8>) -> Option<Mask> {
        if !(0..=MAX_DIM).contains(&width) || !(0..=MAX_DIM).contains(&height) {
            return None;
        }
        (data.len() == width as usize * height as usize).then_some(Mask { width, height, data })
    }

    /// Width in pixels.
    pub fn width(&self) -> i32 {
        self.width
    }
    /// Height in pixels.
    pub fn height(&self) -> i32 {
        self.height
    }
    /// Coverage bytes, row-major.
    pub fn data(&self) -> &[u8] {
        &self.data
    }
    /// Coverage bytes, mutable.
    pub fn data_mut(&mut self) -> &mut [u8] {
        &mut self.data
    }
    /// Coverage at `(x, y)` (0 outside).
    pub fn get(&self, x: i32, y: i32) -> u8 {
        if x < 0 || y < 0 || x >= self.width || y >= self.height {
            return 0;
        }
        self.data[y as usize * self.width as usize + x as usize]
    }

    /// One box-blur pass of `radius` in both directions (pixels outside count as 0).
    pub fn box_blur(&mut self, radius: i32) {
        box_blur(&mut self.data, self.width as usize, self.height as usize, radius);
    }

    /// Approximates a Gaussian blur with three box passes whose radii add up to `extent`:
    /// coverage spreads at most `extent` pixels (σ ≈ extent / 2.5).
    pub fn blur(&mut self, extent: i32) {
        let e = extent.max(0);
        let r1 = e / 3;
        let r3 = e - 2 * r1;
        for r in [r1, r1, r3] {
            self.box_blur(r);
        }
    }
}

/// Blurs `w × h` bytes in place with a `(2r+1)`-wide box filter, horizontally then vertically.
pub(crate) fn box_blur(data: &mut [u8], w: usize, h: usize, radius: i32) {
    if radius <= 0 || w == 0 || h == 0 || data.len() < w * h {
        return;
    }
    let r = (radius as usize).min(w.max(h));
    let div = 2 * r as u32 + 1;
    // Reciprocal in 0.24 fixed point; error < 1/2 LSB for the sums we see (<= 255 * div).
    let inv = (1u64 << 24) / div as u64;
    let scale = |s: u32| ((s as u64 * inv + (1 << 23)) >> 24).min(255) as u8;
    let mut tmp = vec![0u8; w.max(h)];
    // Horizontal.
    for row in data.chunks_exact_mut(w).take(h) {
        let mut sum: u32 = row[..r.min(w)].iter().map(|&v| v as u32).sum();
        for x in 0..w {
            if x + r < w {
                sum += row[x + r] as u32;
            }
            tmp[x] = scale(sum);
            if x >= r {
                sum -= row[x - r] as u32;
            }
        }
        row.copy_from_slice(&tmp[..w]);
    }
    // Vertical.
    for x in 0..w {
        let mut sum: u32 = (0..r.min(h)).map(|y| data[y * w + x] as u32).sum();
        for y in 0..h {
            if y + r < h {
                sum += data[(y + r) * w + x] as u32;
            }
            tmp[y] = scale(sum);
            if y >= r {
                sum -= data[(y - r) * w + x] as u32;
            }
        }
        for y in 0..h {
            data[y * w + x] = tmp[y];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blur_preserves_mass_and_spreads() {
        let mut m = Mask::new(41, 41);
        for y in 15..26 {
            for x in 15..26 {
                m.data_mut()[y * 41 + x] = 255;
            }
        }
        let before: u32 = m.data().iter().map(|&v| v as u32).sum();
        m.blur(9);
        let after: u32 = m.data().iter().map(|&v| v as u32).sum();
        assert!((before as i64 - after as i64).abs() < before as i64 / 50, "{before} {after}");
        assert_eq!(m.get(15 - 10, 20), 0);
        assert!(m.get(15 - 8, 20) > 0);
        assert!(m.get(20, 20) > 180);
        // Symmetric.
        assert_eq!(m.get(10, 20), m.get(30, 20));
        assert_eq!(m.get(20, 10), m.get(20, 30));
    }

    #[test]
    fn blur_degenerate() {
        let mut m = Mask::new(1, 1);
        m.data_mut()[0] = 200;
        m.blur(1000);
        let mut e = Mask::new(0, 5);
        e.blur(3);
        assert!(Mask::from_vec(2, 2, alloc::vec![0; 3]).is_none());
    }
}
