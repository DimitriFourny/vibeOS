//! Mouse cursor images: vector shapes rasterized once at start-up into premultiplied ARGB
//! images for the hardware cursor (or the software-cursor fallback).
//!
//! Every cursor is a dark body with a white rim and a soft shadow, so it reads on any
//! background. Images are `size × size` (default 32, at most 64) with a hotspot.

use alloc::vec::Vec;
use core::f32::consts::{FRAC_PI_2, FRAC_PI_4, PI};

use vibe_gfx::{Color, Mask, Path, Point, Rasterizer, Surface, Transform};
use vibe_proto::CursorShape;

/// The cursor images the compositor provides.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CursorKind {
    /// Normal arrow.
    #[default]
    Arrow,
    /// Text I-beam.
    Text,
    /// Pointing hand.
    Hand,
    /// Vertical resize (top/bottom edges).
    ResizeNs,
    /// Horizontal resize (left/right edges).
    ResizeEw,
    /// Diagonal resize, top-left / bottom-right corners.
    ResizeNwse,
    /// Diagonal resize, top-right / bottom-left corners.
    ResizeNesw,
    /// Move (four arrows).
    Move,
    /// Busy / progress.
    Busy,
    /// Crosshair.
    Crosshair,
    /// Not allowed.
    NotAllowed,
}

impl CursorKind {
    /// Every kind, in declaration order.
    pub const ALL: [CursorKind; 11] = [
        CursorKind::Arrow,
        CursorKind::Text,
        CursorKind::Hand,
        CursorKind::ResizeNs,
        CursorKind::ResizeEw,
        CursorKind::ResizeNwse,
        CursorKind::ResizeNesw,
        CursorKind::Move,
        CursorKind::Busy,
        CursorKind::Crosshair,
        CursorKind::NotAllowed,
    ];

    /// The image for a client-requested shape (`None` = hidden).
    pub fn from_shape(s: CursorShape) -> Option<CursorKind> {
        Some(match s {
            CursorShape::Default => CursorKind::Arrow,
            CursorShape::Pointer => CursorKind::Hand,
            CursorShape::Text => CursorKind::Text,
            CursorShape::ResizeH => CursorKind::ResizeEw,
            CursorShape::ResizeV => CursorKind::ResizeNs,
            CursorShape::Crosshair => CursorKind::Crosshair,
            CursorShape::NotAllowed => CursorKind::NotAllowed,
            CursorShape::Busy => CursorKind::Busy,
            CursorShape::Hidden => return None,
            CursorShape::ResizeNwse => CursorKind::ResizeNwse,
            CursorShape::ResizeNesw => CursorKind::ResizeNesw,
            CursorShape::Move => CursorKind::Move,
        })
    }
}

/// A rasterized cursor: `width × height` premultiplied `0xAARRGGBB` pixels (rows tightly
/// packed) and the hotspot (the pixel that is "the pointer position").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CursorImage {
    /// Width in pixels.
    pub width: i32,
    /// Height in pixels.
    pub height: i32,
    /// Hotspot inside the image.
    pub hotspot: Point,
    /// Pixels.
    pub pixels: Vec<u32>,
}

impl CursorImage {
    /// A read-only view (blit source for the software cursor).
    pub fn view(&self) -> vibe_gfx::View<'_> {
        vibe_gfx::View::new(&self.pixels, self.width, self.height, self.width as usize).unwrap_or_else(|| {
            // Unreachable by construction; an empty view keeps this total.
            vibe_gfx::View::new(&[], 0, 0, 0).expect("empty view")
        })
    }
}

/// All cursor images at one size.
pub struct CursorSet {
    images: Vec<CursorImage>,
}

enum Op {
    Fill(Path),
    Stroke(Path, f32),
}

const BODY: Color = Color::hex(0x1B2426);
const RIM: Color = Color::WHITE;
const ACCENT: Color = Color::hex(0x2EBBAA);

fn rect(p: &mut Path, x: f32, y: f32, w: f32, h: f32) {
    p.rect(x, y, w, h);
}

/// Double-headed horizontal arrow centred on (16, 16) in a 32 grid: tips at `16 ± reach`,
/// heads `head` long and `2·half` wide, shaft `2·shaft` thick.
fn arrow(reach: f32, head: f32, half: f32, shaft: f32) -> Path {
    let (l, r) = (16.0 - reach, 16.0 + reach);
    let pts = [
        (l, 16.0),
        (l + head, 16.0 - half),
        (l + head, 16.0 - shaft),
        (r - head, 16.0 - shaft),
        (r - head, 16.0 - half),
        (r, 16.0),
        (r - head, 16.0 + half),
        (r - head, 16.0 + shaft),
        (l + head, 16.0 + shaft),
        (l + head, 16.0 + half),
    ];
    let mut p = Path::new();
    p.move_to(pts[0].0, pts[0].1);
    for &(x, y) in &pts[1..] {
        p.line_to(x, y);
    }
    p.close();
    p
}

fn double_arrow() -> Path {
    arrow(12.0, 6.5, 6.5, 1.8)
}

fn rotated(p: &Path, angle: f32) -> Path {
    let xf = Transform::translate(-16.0, -16.0).then(&Transform::rotate(angle)).then(&Transform::translate(16.0, 16.0));
    let mut out = Path::new();
    out.append(p, &xf);
    out
}

/// Body operations and hotspot of each kind on a 32-unit grid.
fn shape(kind: CursorKind) -> (Vec<Op>, (f32, f32)) {
    let mut ops = Vec::new();
    let hot = match kind {
        CursorKind::Arrow => {
            let mut p = Path::new();
            p.move_to(4.0, 3.0)
                .line_to(4.0, 25.0)
                .line_to(9.4, 19.9)
                .line_to(13.0, 28.0)
                .line_to(16.6, 26.5)
                .line_to(13.1, 18.6)
                .line_to(20.4, 18.6)
                .close();
            ops.push(Op::Fill(p));
            (4.0, 3.0)
        }
        CursorKind::Text => {
            let mut p = Path::new();
            rect(&mut p, 15.0, 6.0, 2.0, 20.0);
            p.rounded_rect(11.5, 4.0, 9.0, 2.2, 1.1);
            p.rounded_rect(11.5, 25.8, 9.0, 2.2, 1.1);
            ops.push(Op::Fill(p));
            (16.0, 16.0)
        }
        CursorKind::Hand => {
            let mut p = Path::new();
            p.rounded_rect(10.0, 2.5, 5.2, 16.0, 2.6); // index finger
            p.rounded_rect(15.0, 9.5, 4.6, 9.0, 2.3); // middle
            p.rounded_rect(19.4, 11.0, 4.4, 8.0, 2.2); // ring
            p.rounded_rect(23.2, 13.0, 3.8, 7.0, 1.9); // little
            p.rounded_rect(10.0, 14.0, 17.0, 14.5, 5.0); // palm
            let mut t = Path::new();
            t.rounded_rect(3.5, 15.0, 9.5, 4.6, 2.3); // thumb, tilted
            let xf = Transform::translate(-11.0, -17.0).then(&Transform::rotate(0.75)).then(&Transform::translate(10.5, 18.5));
            p.append(&t, &xf);
            ops.push(Op::Fill(p));
            (12.5, 3.0)
        }
        CursorKind::ResizeEw => {
            ops.push(Op::Fill(double_arrow()));
            (16.0, 16.0)
        }
        CursorKind::ResizeNs => {
            ops.push(Op::Fill(rotated(&double_arrow(), FRAC_PI_2)));
            (16.0, 16.0)
        }
        CursorKind::ResizeNwse => {
            ops.push(Op::Fill(rotated(&double_arrow(), FRAC_PI_4)));
            (16.0, 16.0)
        }
        CursorKind::ResizeNesw => {
            ops.push(Op::Fill(rotated(&double_arrow(), -FRAC_PI_4)));
            (16.0, 16.0)
        }
        CursorKind::Move => {
            let a = arrow(12.5, 5.0, 4.6, 1.6);
            let mut p = a.clone();
            p.append(&rotated(&a, FRAC_PI_2), &Transform::IDENTITY);
            ops.push(Op::Fill(p));
            (16.0, 16.0)
        }
        CursorKind::Busy => {
            let mut p = Path::new();
            p.circle(16.0, 16.0, 9.5);
            ops.push(Op::Stroke(p, 4.2));
            (16.0, 16.0)
        }
        CursorKind::Crosshair => {
            let mut p = Path::new();
            rect(&mut p, 4.0, 15.0, 9.5, 2.0);
            rect(&mut p, 18.5, 15.0, 9.5, 2.0);
            rect(&mut p, 15.0, 4.0, 2.0, 9.5);
            rect(&mut p, 15.0, 18.5, 2.0, 9.5);
            ops.push(Op::Fill(p));
            (16.0, 16.0)
        }
        CursorKind::NotAllowed => {
            let mut p = Path::new();
            p.circle(16.0, 16.0, 9.5);
            ops.push(Op::Stroke(p, 3.4));
            let mut s = Path::new();
            s.move_to(9.3, 9.3).line_to(22.7, 22.7);
            ops.push(Op::Stroke(s, 3.4));
            (16.0, 16.0)
        }
    };
    (ops, hot)
}

/// Rasterizes `ops` (white) on a `size²` surface and returns the alpha as a mask.
fn body_mask(ops: &[Op], size: i32, raster: &mut Rasterizer) -> Mask {
    let mut s = Surface::new(size, size);
    let k = size as f32 / 32.0;
    let xf = Transform::scale(k, k);
    {
        let mut c = s.canvas();
        for op in ops {
            match op {
                Op::Fill(p) => raster.fill_path(&mut c, p, &xf, Color::WHITE),
                Op::Stroke(p, w) => raster.stroke_path(&mut c, p, &xf, w * k, Color::WHITE),
            }
        }
    }
    let data = s.pixels().iter().map(|&p| (p >> 24) as u8).collect();
    Mask::from_vec(size, size, data).unwrap_or_default()
}

/// Grows coverage by about `r` pixels (max filter over a disk), for the white rim.
fn dilate(m: &Mask, r: i32) -> Mask {
    let (w, h) = (m.width(), m.height());
    let mut out = Mask::new(w, h);
    let r2 = r * r + r; // a slightly rounder disk than r²
    for y in 0..h {
        for x in 0..w {
            let mut v = 0;
            for dy in -r..=r {
                for dx in -r..=r {
                    if dx * dx + dy * dy <= r2 {
                        v = v.max(m.get(x + dx, y + dy));
                    }
                }
            }
            out.data_mut()[(y * w + x) as usize] = v;
        }
    }
    out
}

fn render(kind: CursorKind, size: i32, raster: &mut Rasterizer) -> CursorImage {
    let (ops, (hx, hy)) = shape(kind);
    let k = size as f32 / 32.0;
    let body = body_mask(&ops, size, raster);
    let rim_px = (k * 1.5 + 0.5) as i32;
    let rim = dilate(&body, rim_px.max(1));
    let mut shadow = rim.clone();
    shadow.blur((2.5 * k) as i32 + 1);
    let mut s = Surface::new(size, size);
    {
        let mut c = s.canvas();
        c.fill_mask(&shadow, Point::new(0, (k + 0.5) as i32), Color::rgba(0, 0, 0, 80));
        c.fill_mask(&rim, Point::ZERO, RIM);
        c.fill_mask(&body, Point::ZERO, BODY);
        match kind {
            CursorKind::Busy => {
                // A teal arc on the ring: reads as "working" even as a still image.
                let mut p = Path::new();
                p.arc(16.0, 16.0, 9.5, -PI / 2.0, PI / 6.0);
                raster.stroke_path(&mut c, &p, &Transform::scale(k, k), 4.2 * k, ACCENT);
            }
            CursorKind::Hand => {
                // Hairline gaps between the fingers.
                let xf = Transform::scale(k, k);
                for &(x, y0, y1) in &[(15.1f32, 12.0f32, 17.5f32), (19.5, 13.2, 17.8), (23.3, 15.0, 18.0)] {
                    let mut p = Path::new();
                    p.move_to(x, y0).line_to(x, y1);
                    raster.stroke_path(&mut c, &p, &xf, 0.9 * k, Color::rgba(255, 255, 255, 150));
                }
            }
            _ => {}
        }
    }
    CursorImage {
        width: size,
        height: size,
        hotspot: Point::new((hx * k + 0.5) as i32, (hy * k + 0.5) as i32),
        pixels: s.pixels().to_vec(),
    }
}

impl CursorSet {
    /// Rasterizes every cursor at `size` pixels (clamped to 16..=64; 32 is the 1× size).
    pub fn new(size: i32) -> CursorSet {
        let size = size.clamp(16, 64);
        let mut raster = Rasterizer::new();
        CursorSet { images: CursorKind::ALL.iter().map(|&k| render(k, size, &mut raster)).collect() }
    }

    /// The image of `kind`.
    pub fn get(&self, kind: CursorKind) -> &CursorImage {
        let i = CursorKind::ALL.iter().position(|&k| k == kind).unwrap_or(0);
        &self.images[i]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_cursor_has_ink_and_a_visible_hotspot_area() {
        let set = CursorSet::new(32);
        for &k in &CursorKind::ALL {
            let img = set.get(k);
            assert_eq!(img.pixels.len(), 32 * 32);
            let ink = img.pixels.iter().filter(|&&p| p >> 24 > 128).count();
            assert!(ink > 40, "{k:?} has little ink ({ink})");
            let h = img.hotspot;
            assert!(h.x >= 0 && h.y >= 0 && h.x < 32 && h.y < 32);
            // Premultiplied invariant.
            for &p in &img.pixels {
                let a = p >> 24;
                assert!((p >> 16) & 255 <= a && (p >> 8) & 255 <= a && p & 255 <= a);
            }
        }
        let big = CursorSet::new(200);
        assert_eq!(big.get(CursorKind::Arrow).width, 64);
        assert_eq!(CursorKind::from_shape(CursorShape::Hidden), None);
        assert_eq!(CursorKind::from_shape(CursorShape::ResizeH), Some(CursorKind::ResizeEw));
    }
}
