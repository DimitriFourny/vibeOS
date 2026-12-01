//! The miniature desktops of the Appearance page: wallpaper, two windows and the panel,
//! drawn with the palette of the theme they preview.

use vibe_gfx::{Canvas, Color, GradientStop, LinearGradient, Rect};
use vibe_ui::Palette;

/// How a tile is shown.
#[derive(Clone, Copy, Default)]
pub struct TileState {
    pub selected: bool,
    pub hover: bool,
    pub focused: bool,
}

/// Draws a preview of the light or dark desktop filling `c`. `look` is the palette of the
/// previewed theme, `host` the palette of the current one (the card behind the tile, the
/// selection ring).
pub fn draw(c: &mut Canvas<'_>, dark: bool, look: &Palette, host: &Palette, st: TileState) {
    let s = c.size();
    c.clear(host.surface);
    let r = Rect::new(4, 4, s.w - 8, s.h - 8);
    if r.w < 40 || r.h < 30 {
        return;
    }
    let radius = 10.0;
    // Wallpaper ("Lagoon" colours of the shell).
    let stops = if dark {
        [
            GradientStop::new(0.0, Color::hex(0x0D2830)),
            GradientStop::new(1.0, Color::hex(0x07141A)),
        ]
    } else {
        [
            GradientStop::new(0.0, Color::hex(0xD8EDF0)),
            GradientStop::new(1.0, Color::hex(0xB9DCD6)),
        ]
    };
    c.fill_gradient(r, &LinearGradient::vertical(r, &stops));
    c.intersect_clip(r);
    let glow = if dark {
        Color::rgba(46, 187, 170, 40)
    } else {
        Color::rgba(255, 255, 255, 120)
    };
    c.fill_ellipse(
        (r.x + r.w * 3 / 4) as f32,
        (r.y + r.h / 5) as f32,
        r.w as f32 * 0.45,
        r.h as f32 * 0.4,
        glow,
    );
    let (w, h) = (r.w, r.h);
    // A window behind, then the front window.
    let back = Rect::new(
        r.x + w * 46 / 100,
        r.y + h * 10 / 100,
        w * 44 / 100,
        h * 46 / 100,
    );
    window(c, back, look, false);
    let front = Rect::new(
        r.x + w * 10 / 100,
        r.y + h * 22 / 100,
        w * 58 / 100,
        h * 52 / 100,
    );
    window(c, front, look, true);
    // The floating panel.
    let ph = (h / 9).max(8);
    let panel = Rect::new(r.x + 6, r.bottom() - ph - 5, w - 12, ph);
    c.fill_rounded_rect(panel, ph as f32 / 2.0, look.chrome.fade(235));
    c.fill_circle(
        (panel.x + ph / 2 + 2) as f32,
        (panel.y + ph / 2) as f32,
        ph as f32 / 4.0,
        look.accent,
    );
    let tb = Rect::new(panel.x + ph + 6, panel.y + ph / 3, w / 6, ph / 3);
    c.fill_rounded_rect(tb, 2.0, look.text_dim.fade(110));
    let clock = Rect::new(panel.right() - w / 7 - 4, panel.y + ph / 3, w / 7, ph / 3);
    c.fill_rounded_rect(clock, 2.0, look.text.fade(160));
    c.reset_clip();
    // Round the wallpaper's corners: a thick ring in the card colour hides what is outside.
    c.stroke_rounded_rect(r.outset(4), radius + 4.0, 8.0, host.surface);
    c.stroke_rounded_rect(r, radius, 1.0, host.border);
    let ring = Rect::new(1, 1, s.w - 2, s.h - 2);
    if st.selected {
        c.stroke_rounded_rect(ring, radius + 3.0, 2.5, host.accent);
    } else if st.hover {
        c.stroke_rounded_rect(ring, radius + 3.0, 1.5, host.border_strong);
    }
    if st.focused && !st.selected {
        c.stroke_rounded_rect(ring, radius + 3.0, 2.0, host.accent_soft);
    } else if st.focused {
        c.stroke_rounded_rect(
            Rect::new(0, 0, s.w, s.h),
            radius + 4.0,
            1.0,
            host.accent_soft,
        );
    }
}

fn window(c: &mut Canvas<'_>, r: Rect, p: &Palette, front: bool) {
    let rad = 5.0;
    // Soft shadow.
    c.fill_rounded_rect(
        r.translate(0, 2),
        rad,
        Color::rgba(0, 0, 0, if front { 40 } else { 24 }),
    );
    c.fill_rounded_rect(r, rad, p.bg);
    let title_h = (r.h / 6).clamp(7, 14);
    let tb = Rect::new(r.x, r.y, r.w, title_h);
    c.fill_rounded_rect(tb, rad, p.chrome);
    c.fill_rect(Rect::new(r.x, r.y + title_h - 3, r.w, 3), p.chrome);
    c.fill_rect(Rect::new(r.x, r.y + title_h, r.w, 1), p.border);
    c.fill_rounded_rect(
        Rect::new(r.x + 6, r.y + title_h / 2 - 1, r.w / 3, 3),
        1.5,
        p.text_dim.fade(150),
    );
    let dot = title_h as f32 / 5.0;
    c.fill_circle(
        (r.right() - 7) as f32,
        (r.y + title_h / 2) as f32,
        dot,
        p.text_dim.fade(160),
    );
    if !front {
        return;
    }
    // A card with text lines and an accent button.
    let body = Rect::new(r.x + 6, r.y + title_h + 6, r.w - 12, r.h - title_h - 12);
    c.fill_rounded_rect(body, 4.0, p.surface);
    let mut y = body.y + 6;
    for (k, frac) in [70, 90, 55].iter().enumerate() {
        let col = if k == 0 {
            p.text.fade(200)
        } else {
            p.text_dim.fade(140)
        };
        c.fill_rounded_rect(
            Rect::new(body.x + 6, y, (body.w - 12) * frac / 100, 3),
            1.5,
            col,
        );
        y += 7;
    }
    let bw = body.w / 3;
    let btn = Rect::new(body.right() - bw - 6, body.bottom() - 11, bw, 7);
    if btn.y > y {
        c.fill_rounded_rect(btn, 3.5, p.accent);
    }
}
