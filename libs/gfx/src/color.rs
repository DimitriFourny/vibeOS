//! Premultiplied `0xAARRGGBB` colors and per-pixel blending.
//!
//! Every pixel in vibeOS is a `u32` laid out as `0xAARRGGBB` with **premultiplied alpha**: each
//! color channel is already multiplied by alpha, so `r, g, b <= a` always holds. Fully
//! transparent is `0`. Source-over is then `dst = src + dst * (255 - src.a) / 255`.

/// A premultiplied `0xAARRGGBB` color. The wrapped value is exactly the pixel stored in surfaces.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Color(pub u32);

/// Multiplies every channel of a pixel by `a / 255` (exact rounding). `a` must be `<= 255`.
///
/// Works on two channels at a time inside a `u32`, which LLVM vectorizes well.
#[inline(always)]
pub fn mul_alpha(px: u32, a: u32) -> u32 {
    let rb = (px & 0x00FF_00FF) * a + 0x0080_0080;
    let rb = ((rb + ((rb >> 8) & 0x00FF_00FF)) >> 8) & 0x00FF_00FF;
    let ag = ((px >> 8) & 0x00FF_00FF) * a + 0x0080_0080;
    let ag = (ag + ((ag >> 8) & 0x00FF_00FF)) & 0xFF00_FF00;
    rb | ag
}

/// Source-over blend of one premultiplied pixel onto another.
#[inline(always)]
pub fn blend_over(dst: u32, src: u32) -> u32 {
    src + mul_alpha(dst, 255 - (src >> 24))
}

/// Linear interpolation between two pixels: `t = 0` gives `a`, `t = 256` gives `b`.
#[inline(always)]
pub(crate) fn lerp_px(a: u32, b: u32, t: u32) -> u32 {
    let it = 256 - t;
    let rb = ((a & 0x00FF_00FF) * it + (b & 0x00FF_00FF) * t) >> 8;
    let ag = ((a >> 8) & 0x00FF_00FF) * it + ((b >> 8) & 0x00FF_00FF) * t;
    (rb & 0x00FF_00FF) | (ag & 0xFF00_FF00)
}

const fn premul(c: u32, a: u32) -> u32 {
    (c * a + 127) / 255
}

impl Color {
    /// Fully transparent (`0x00000000`).
    pub const TRANSPARENT: Color = Color(0);
    /// Opaque black.
    pub const BLACK: Color = Color(0xFF00_0000);
    /// Opaque white.
    pub const WHITE: Color = Color(0xFFFF_FFFF);
    /// Opaque red.
    pub const RED: Color = Color(0xFFFF_0000);
    /// Opaque green.
    pub const GREEN: Color = Color(0xFF00_FF00);
    /// Opaque blue.
    pub const BLUE: Color = Color(0xFF00_00FF);
    /// Opaque yellow.
    pub const YELLOW: Color = Color(0xFFFF_FF00);
    /// Opaque mid gray.
    pub const GRAY: Color = Color(0xFF80_8080);

    /// An opaque color from 8-bit RGB.
    pub const fn rgb(r: u8, g: u8, b: u8) -> Color {
        Color(0xFF00_0000 | (r as u32) << 16 | (g as u32) << 8 | b as u32)
    }

    /// An opaque color from `0xRRGGBB`.
    pub const fn hex(rgb: u32) -> Color {
        Color(0xFF00_0000 | (rgb & 0x00FF_FFFF))
    }

    /// A color from **straight** (non-premultiplied) RGBA; premultiplies it.
    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Color {
        let a32 = a as u32;
        Color(
            a32 << 24
                | premul(r as u32, a32) << 16
                | premul(g as u32, a32) << 8
                | premul(b as u32, a32),
        )
    }

    /// Alpha channel.
    pub const fn a(self) -> u8 {
        (self.0 >> 24) as u8
    }
    /// Premultiplied red channel.
    pub const fn r(self) -> u8 {
        (self.0 >> 16) as u8
    }
    /// Premultiplied green channel.
    pub const fn g(self) -> u8 {
        (self.0 >> 8) as u8
    }
    /// Premultiplied blue channel.
    pub const fn b(self) -> u8 {
        self.0 as u8
    }

    /// True if alpha is 255.
    pub const fn is_opaque(self) -> bool {
        self.0 >= 0xFF00_0000
    }

    /// True if alpha is 0.
    pub const fn is_transparent(self) -> bool {
        self.0 >> 24 == 0
    }

    /// Straight (un-premultiplied) `[r, g, b, a]`.
    pub fn to_rgba(self) -> [u8; 4] {
        let a = self.a() as u32;
        if a == 0 {
            return [0, 0, 0, 0];
        }
        let un = |c: u8| ((c as u32 * 255 + a / 2) / a).min(255) as u8;
        [un(self.r()), un(self.g()), un(self.b()), a as u8]
    }

    /// The same hue with its alpha replaced by `a` (as if built with [`Color::rgba`]).
    pub fn with_alpha(self, a: u8) -> Color {
        let [r, g, b, _] = self.to_rgba();
        Color::rgba(r, g, b, a)
    }

    /// Multiplies the whole color (alpha included) by `opacity / 255`.
    pub fn fade(self, opacity: u8) -> Color {
        Color(mul_alpha(self.0, opacity as u32))
    }

    /// Linear interpolation in premultiplied space: `t = 0` is `self`, `t = 255` is `other`.
    pub fn lerp(self, other: Color, t: u8) -> Color {
        Color(mul_alpha(self.0, 255 - t as u32) + mul_alpha(other.0, t as u32))
    }

    /// `self` composited over `dst` (source-over).
    pub fn over(self, dst: Color) -> Color {
        Color(blend_over(dst.0, self.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ref_mul(c: u32, a: u32) -> u32 {
        ((c * a) as f64 / 255.0).round() as u32
    }

    #[test]
    fn mul_alpha_exact() {
        for a in 0..=255u32 {
            for c in 0..=255u32 {
                let px = (c << 24) | (c << 16) | ((255 - c) << 8) | (c / 2);
                let got = mul_alpha(px, a);
                let want = ref_mul(c, a) << 24
                    | ref_mul(c, a) << 16
                    | ref_mul(255 - c, a) << 8
                    | ref_mul(c / 2, a);
                assert_eq!(got, want, "c={c} a={a}");
            }
        }
    }

    #[test]
    fn over_matches_reference() {
        // Reference in f64 with straight math on premultiplied values.
        let mut seed = 12345u32;
        let mut rnd = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        for _ in 0..100_000 {
            let s = Color::rgba(rnd() as u8, rnd() as u8, rnd() as u8, rnd() as u8).0;
            let d = Color::rgba(rnd() as u8, rnd() as u8, rnd() as u8, rnd() as u8).0;
            let got = blend_over(d, s);
            let sa = (s >> 24) as f64 / 255.0;
            for sh in [0, 8, 16, 24] {
                let sc = ((s >> sh) & 255) as f64;
                let dc = ((d >> sh) & 255) as f64;
                let want = sc + dc * (1.0 - sa);
                let g = ((got >> sh) & 255) as f64;
                assert!((g - want).abs() <= 1.0, "s={s:08x} d={d:08x} sh={sh}");
            }
            // Premultiplied invariant holds.
            let a = got >> 24;
            assert!((got >> 16) & 255 <= a && (got >> 8) & 255 <= a && got & 255 <= a);
        }
    }

    #[test]
    fn constructors() {
        assert_eq!(Color::rgba(255, 0, 0, 128), Color(0x8080_0000));
        assert_eq!(Color::rgba(10, 20, 30, 0), Color::TRANSPARENT);
        assert_eq!(Color::hex(0x123456), Color(0xFF12_3456));
        assert_eq!(Color::rgb(1, 2, 3).to_rgba(), [1, 2, 3, 255]);
        assert_eq!(Color::WHITE.with_alpha(128), Color(0x8080_8080));
        assert_eq!(Color::WHITE.fade(0), Color::TRANSPARENT);
        assert_eq!(Color::BLACK.lerp(Color::WHITE, 255), Color::WHITE);
        assert_eq!(Color::BLACK.lerp(Color::WHITE, 0), Color::BLACK);
        assert_eq!(Color::rgba(0, 0, 255, 128).over(Color::RED), Color(0xFF7F_0080));
        let c = Color::rgba(200, 100, 50, 77);
        let [r, g, b, a] = c.to_rgba();
        assert!(r.abs_diff(200) <= 2 && g.abs_diff(100) <= 2 && b.abs_diff(50) <= 2 && a == 77);
    }

    #[test]
    fn lerp_px_endpoints() {
        let a = 0xFF10_2030;
        let b = 0x8040_0000;
        assert_eq!(lerp_px(a, b, 0), a);
        assert_eq!(lerp_px(a, b, 256), b);
    }
}
