//! The Femboy OS desktop look: deep black surfaces, restrained purple accents, floating panels,
//! and a subtle black-and-purple procedural wallpaper.

use vibe_gfx::{Canvas, Color, GradientStop, LinearGradient, Path, Point, Rect, Size, Surface};
use vibe_ui::{Fonts, Scale, Theme};

/// Colours and metrics of everything the compositor draws itself.
#[derive(Clone, Copy)]
pub(crate) struct Look {
    /// The vibe-ui theme at the desktop's scale.
    pub ui: Theme,
    pub dark: bool,
    /// The UI scale every metric here is computed for.
    pub s: Scale,
    /// Title bar height.
    pub title_h: i32,
    /// Window corner radius (normal state).
    pub radius: i32,
    /// Hairline width (window border, separators).
    pub line: i32,
    /// How far a window shadow can reach beyond its frame (for damage).
    pub reach: i32,
    /// Hairline around windows.
    pub border: Color,
    pub title_bg: Color,
    pub title_bg_idle: Color,
    pub title_fg: Color,
    pub title_fg_idle: Color,
    /// Line between title bar and content.
    pub title_sep: Color,
    /// Background shown where a window has no client pixels (resize with a slow client).
    pub content_bg: Color,
    pub shadow_focus: Color,
    pub shadow_idle: Color,
    pub btn_hover: Color,
    pub btn_press: Color,
    pub panel_bg: Color,
    pub panel_border: Color,
    pub panel_shadow: Color,
    pub popup_bg: Color,
    pub popup_border: Color,
    pub popup_shadow: Color,
}

pub(crate) const TITLE_H: i32 = 38;
pub(crate) const RADIUS: i32 = 10;
/// Shadow blur of the focused window / other windows, and their vertical offsets.
pub(crate) const SHADOW_BLUR_FOCUS: i32 = 30;
pub(crate) const SHADOW_OFF_FOCUS: i32 = 12;
pub(crate) const SHADOW_BLUR_IDLE: i32 = 18;
pub(crate) const SHADOW_OFF_IDLE: i32 = 6;
/// How far any window shadow can reach beyond the frame (for damage), plus slack.
pub(crate) const SHADOW_REACH: i32 = SHADOW_BLUR_FOCUS + SHADOW_OFF_FOCUS + 2;
/// Panel: floating bar at the bottom.
pub(crate) const PANEL_H: i32 = 48;
pub(crate) const PANEL_MARGIN: i32 = 8;
pub(crate) const PANEL_RADIUS: i32 = 14;
/// Screen space reserved at the bottom for the panel.
pub(crate) const PANEL_RESERVE: i32 = PANEL_H + 2 * PANEL_MARGIN;

impl Look {
    pub fn new(fonts: Fonts, dark: bool, s: Scale) -> Look {
        // Keep the Femboy OS identity consistent while honoring the selected appearance.
        let ui = if dark {
            Theme::dark(fonts).scaled(s)
        } else {
            Theme::light(fonts).scaled(s)
        };
        let c = &ui.colors;
        let (title_h, radius, line, reach) = (s.px(TITLE_H), s.px(RADIUS), s.line(), s.px(SHADOW_REACH));
        Look {
            ui,
            dark,
            s,
            title_h,
            radius,
            line,
            reach,
            border: c.border_strong.fade(if dark { 42 } else { 110 }),
            title_bg: c.chrome,
            title_bg_idle: c.surface,
            title_fg: c.text,
            title_fg_idle: c.text_dim,
            title_sep: c.accent.fade(if dark { 55 } else { 85 }),
            content_bg: c.bg,
            shadow_focus: c.shadow,
            shadow_idle: c.shadow.fade(if dark { 82 } else { 58 }),
            btn_hover: c.hover,
            btn_press: c.pressed,
            panel_bg: c.chrome.fade(if dark { 238 } else { 248 }),
            panel_border: c.border_strong.fade(if dark { 52 } else { 105 }),
            panel_shadow: c.shadow.fade(if dark { 145 } else { 55 }),
            popup_bg: c.surface,
            popup_border: c.border_strong.fade(if dark { 58 } else { 110 }),
            popup_shadow: c.shadow.fade(if dark { 180 } else { 65 }),
        }
    }

    /// Logical units to pixels at the desktop's scale.
    #[inline]
    pub fn px(&self, v: i32) -> i32 {
        self.s.px(v)
    }

    /// Fractional logical lengths to pixels.
    #[inline]
    pub fn pxf(&self, v: f32) -> f32 {
        self.s.pxf(v)
    }

    /// Screen space reserved at the bottom for the panel.
    pub fn panel_reserve(&self) -> i32 {
        self.px(PANEL_RESERVE)
    }
}

// ---------------------------------------------------------------------------------------------
// Geometry helpers

/// Cubic ease-out of `t` in `[0, 1]`.
pub(crate) fn ease_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    let u = 1.0 - t;
    1.0 - u * u * u
}

/// Progress (0..=1) of an animation started at `start` lasting `dur` ms, at `now`.
pub(crate) fn progress(start: u64, dur: u32, now: u64) -> f32 {
    if dur == 0 || now >= start + dur as u64 {
        return 1.0;
    }
    now.saturating_sub(start) as f32 / dur as f32
}

pub(crate) fn lerp_i(a: i32, b: i32, t: f32) -> i32 {
    let v = a as f32 + (b as f32 - a as f32) * t;
    if v >= 0.0 { (v + 0.5) as i32 } else { (v - 0.5) as i32 }
}

pub(crate) fn lerp_rect(a: Rect, b: Rect, t: f32) -> Rect {
    Rect::new(lerp_i(a.x, b.x, t), lerp_i(a.y, b.y, t), lerp_i(a.w, b.w, t), lerp_i(a.h, b.h, t))
}

/// `r` scaled by `s` about its centre.
pub(crate) fn scale_rect(r: Rect, s: f32) -> Rect {
    let w = (r.w as f32 * s + 0.5) as i32;
    let h = (r.h as f32 * s + 0.5) as i32;
    Rect::new(r.x + (r.w - w) / 2, r.y + (r.h - h) / 2, w, h)
}

/// `a − b` as at most four rectangles (top, bottom, left, right bands).
pub(crate) fn subtract(a: Rect, b: Rect, out: &mut [Rect; 4]) -> usize {
    let i = a.intersect(&b);
    if i.is_empty() {
        out[0] = a;
        return 1;
    }
    let mut n = 0;
    let mut push = |r: Rect| {
        if !r.is_empty() {
            out[n] = r;
            n += 1;
        }
    };
    push(Rect::from_ltrb(a.x, a.y, a.right(), i.y));
    push(Rect::from_ltrb(a.x, i.bottom(), a.right(), a.bottom()));
    push(Rect::from_ltrb(a.x, i.y, i.x, i.bottom()));
    push(Rect::from_ltrb(i.right(), i.y, a.right(), i.bottom()));
    n
}

pub(crate) fn center_in(size: Size, area: Rect) -> Rect {
    Rect::new(area.x + (area.w - size.w) / 2, area.y + (area.h - size.h) / 2, size.w, size.h)
}

pub(crate) fn dist2(a: Point, b: Point) -> i64 {
    let dx = a.x as i64 - b.x as i64;
    let dy = a.y as i64 - b.y as i64;
    dx * dx + dy * dy
}

// ---------------------------------------------------------------------------------------------
// Wallpaper

/// Adds an elliptical soft glow (`color` at the centre fading to nothing at the rim).
/// Works on whole rows of the wallpaper: the per-pixel float expressions are exactly those of
/// a pixel-by-pixel loop, with `dx²` hoisted per column.
fn glow(s: &mut Surface<'_>, cx: f32, cy: f32, rx: f32, ry: f32, color: Color) {
    let (size, stride) = (s.size(), s.stride());
    let x0 = ((cx - rx).max(0.0)) as i32;
    let x1 = ((cx + rx) as i32 + 1).min(size.w);
    let y0 = ((cy - ry).max(0.0)) as i32;
    let y1 = ((cy + ry) as i32 + 1).min(size.h);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let dx2: alloc::vec::Vec<f32> = (x0..x1)
        .map(|x| {
            let dx = (x as f32 + 0.5 - cx) / rx;
            dx * dx
        })
        .collect();
    for y in y0..y1 {
        let dy = (y as f32 + 0.5 - cy) / ry;
        let dy2 = dy * dy;
        let o = y as usize * stride;
        let row = &mut s.pixels_mut()[o + x0 as usize..o + x1 as usize];
        for (d, &dx2) in row.iter_mut().zip(&dx2) {
            // Outside the ellipse (v <= 0) the bell is 0 and blending 0 leaves the pixel as
            // it is, so clamping instead of branching changes nothing (and vectorizes).
            let v = (1.0 - (dx2 + dy2)).max(0.0);
            // Smooth bell: v² · (3 − 2v) keeps the rim invisible.
            let a = v * v * (3.0 - 2.0 * v);
            *d = vibe_gfx::blend_over(*d, color.fade((a * 255.0) as u8).0);
        }
    }
}

/// A band between two gentle waves across the screen.
fn wave(c: &mut Canvas<'_>, size: Size, y: f32, amp: f32, phase: f32, thickness: f32, color: Color) {
    let w = size.w as f32;
    let mut p = Path::new();
    let k = w / 4.0;
    let at = |i: f32, off: f32| y + off + amp * wobble(i + phase);
    p.move_to(-10.0, at(0.0, 0.0));
    for i in 0..4 {
        let (a, b) = (i as f32, i as f32 + 1.0);
        p.cubic_to(a * k + k * 0.5, at(a + 0.33, 0.0), a * k + k * 0.5, at(b - 0.33, 0.0), b * k + 10.0 * (i == 3) as i32 as f32, at(b, 0.0));
    }
    for i in (0..4).rev() {
        let (a, b) = (i as f32, i as f32 + 1.0);
        p.line_to(b * k, at(b, thickness));
        p.cubic_to(a * k + k * 0.5, at(b - 0.4, thickness), a * k + k * 0.5, at(a + 0.4, thickness), a * k - 10.0 * (i == 0) as i32 as f32, at(a, thickness));
    }
    p.close();
    c.fill_path(&p, color);
}

/// A smooth pseudo-random wobble in `[-1, 1]` (no trig available in `core`).
fn wobble(t: f32) -> f32 {
    // Piecewise cubic through fixed control values: looks like a slow swell.
    const V: [f32; 8] = [0.0, 0.8, -0.3, 0.6, -0.9, 0.2, 0.9, -0.5];
    let i = (t.max(0.0)) as usize;
    let f = t.max(0.0) - i as f32;
    let a = V[i % 8];
    let b = V[(i + 1) % 8];
    let s = f * f * (3.0 - 2.0 * f);
    a + (b - a) * s
}

/// Opaque `p` with `inc` (0 or 1 per colour channel) added, saturating at 255. Branch-free:
/// a channel at 255 (exact zero-byte test on `p ^ 0xFFFFFF`) drops its increment, the others
/// cannot carry.
#[inline(always)]
fn dither_px(p: u32, inc: u32) -> u32 {
    let t = p & 0x00FF_FFFF;
    let x = t ^ 0x00FF_FFFF;
    let full = !(((x & 0x007F_7F7F) + 0x007F_7F7F) | x | 0x007F_7F7F) & 0x0080_8080;
    0xFF00_0000 | (t + (inc & !(full >> 7)))
}

/// Renders the Femboy OS wallpaper in the selected appearance: white/purple for light mode,
/// black/purple for dark mode.
pub(crate) fn wallpaper(size: Size, dark: bool) -> Surface<'static> {
    let mut s = Surface::new(size.w, size.h);
    let (w, h) = (size.w as f32, size.h as f32);
    let full = Rect::new(0, 0, size.w, size.h);
    let stops = if dark {
        [
            GradientStop::new(0.0, Color::hex(0x0D0914)),
            GradientStop::new(0.52, Color::hex(0x09070D)),
            GradientStop::new(1.0, Color::hex(0x050408)),
        ]
    } else {
        [
            GradientStop::new(0.0, Color::hex(0xFFFFFF)),
            GradientStop::new(0.52, Color::hex(0xFAF8FF)),
            GradientStop::new(1.0, Color::hex(0xF1ECF8)),
        ]
    };
    s.canvas().fill_gradient(full, &LinearGradient::vertical(full, &stops));
    if dark {
        glow(&mut s, w * 0.18, h * 0.84, w * 0.50, h * 0.48, Color::rgba(91, 33, 182, 42));
        glow(&mut s, w * 0.84, h * 0.14, w * 0.42, h * 0.50, Color::rgba(139, 92, 246, 34));
        glow(&mut s, w * 0.62, h * 0.62, w * 0.30, h * 0.28, Color::rgba(167, 139, 250, 16));
    } else {
        glow(&mut s, w * 0.18, h * 0.84, w * 0.50, h * 0.48, Color::rgba(139, 92, 246, 20));
        glow(&mut s, w * 0.84, h * 0.14, w * 0.42, h * 0.50, Color::rgba(124, 58, 237, 18));
        glow(&mut s, w * 0.62, h * 0.62, w * 0.30, h * 0.28, Color::rgba(167, 139, 250, 12));
    }
    let mut c = s.canvas();
    if dark {
        wave(&mut c, size, h * 0.66, h * 0.035, 0.0, h * 0.48, Color::rgba(139, 92, 246, 10));
        wave(&mut c, size, h * 0.76, h * 0.028, 2.3, h * 0.38, Color::rgba(91, 33, 182, 14));
        wave(&mut c, size, h * 0.86, h * 0.022, 4.1, h * 0.28, Color::rgba(3, 2, 6, 90));
    } else {
        wave(&mut c, size, h * 0.66, h * 0.035, 0.0, h * 0.48, Color::rgba(139, 92, 246, 7));
        wave(&mut c, size, h * 0.76, h * 0.028, 2.3, h * 0.38, Color::rgba(124, 58, 237, 8));
        wave(&mut c, size, h * 0.86, h * 0.022, 4.1, h * 0.28, Color::rgba(255, 255, 255, 100));
    }

    // Ordered dither (±1 level) hides 8-bit gradient banding on large calm areas.
    const BAYER: [i32; 16] = [0, 8, 2, 10, 12, 4, 14, 6, 3, 11, 1, 9, 15, 7, 13, 5];
    let stride = s.stride();
    for (y, row) in s.pixels_mut().chunks_mut(stride.max(1)).enumerate() {
        // Per column of the 4×4 pattern: what each channel gains, (d + 4) / 8 for d = -8..7
        // (0 or 1), saturating at 255.
        let inc: [u32; 4] = core::array::from_fn(|i| ((BAYER[(y & 3) * 4 + i] - 8 + 4) / 8) as u32 * 0x01_0101);
        let (chunks, rest) = row.as_chunks_mut::<4>();
        for c in chunks {
            for (p, &i) in c.iter_mut().zip(&inc) {
                *p = dither_px(*p, i);
            }
        }
        for (p, &i) in rest.iter_mut().zip(&inc) {
            *p = dither_px(*p, i);
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subtract_covers_difference() {
        let a = Rect::new(0, 0, 100, 80);
        let b = Rect::new(20, 10, 30, 200);
        let mut out = [Rect::EMPTY; 4];
        let n = subtract(a, b, &mut out);
        let area: u64 = out[..n].iter().map(|r| r.area()).sum();
        assert_eq!(area, a.area() - a.intersect(&b).area());
        for r in &out[..n] {
            assert!(a.contains_rect(r) && !r.intersects(&b));
        }
        assert_eq!(subtract(a, Rect::new(500, 0, 1, 1), &mut out), 1);
        assert_eq!(subtract(a, a, &mut out), 0);
    }

    #[test]
    fn dither_px_is_a_saturating_add() {
        for v in [0u32, 1, 2, 127, 128, 254, 255] {
            for a in [0u8, 1] {
                for (r, g, b, al) in [(v, 255 - v, v / 2, 0), (255, v, 255, 255), (v, v, v, 7)] {
                    let p = al << 24 | r << 16 | g << 8 | b;
                    let want = u32::from_le_bytes([(b as u8).saturating_add(a), (g as u8).saturating_add(a), (r as u8).saturating_add(a), 0xFF]);
                    assert_eq!(dither_px(p, a as u32 * 0x01_0101), want, "{p:08x} +{a}");
                }
            }
        }
    }

    #[test]
    fn wallpaper_is_opaque_and_deterministic() {
        let a = wallpaper(Size::new(64, 40), false);
        let b = wallpaper(Size::new(64, 40), false);
        assert_eq!(a.pixels(), b.pixels());
        assert!(a.pixels().iter().all(|p| p >> 24 == 255));
        let d = wallpaper(Size::new(64, 40), true);
        assert!(d.pixels().iter().all(|p| p >> 24 == 255));
    }
}
