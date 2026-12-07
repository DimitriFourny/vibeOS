//! The miniature desktops of the Appearance page: wallpaper, two windows and the panel,
//! drawn with the palette of the theme they preview.

use vibe_gfx::{Canvas, Color, GradientStop, LinearGradient, Rect};
use vibe_ui::{Palette, Scale};

/// How a tile is shown.
#[derive(Clone, Copy, Default)]
pub struct TileState {
    pub selected: bool,
    pub hover: bool,
    pub focused: bool,
}

/// Draws one of the two dark Femboy OS appearance variants filling `c`. `look` is the palette of the
/// previewed theme, `host` the palette of the current one (the card behind the tile, the
/// selection ring). `k` is the UI scale (the canvas is in pixels).
pub fn draw(
    c: &mut Canvas<'_>,
    dark: bool,
    look: &Palette,
    host: &Palette,
    st: TileState,
    k: Scale,
) {
    let (px, pxf) = (|v: i32| k.px(v), |v: f32| k.pxf(v));
    let s = c.size();
    c.clear(host.surface);
    let m = px(4);
    let r = Rect::new(m, m, s.w - 2 * m, s.h - 2 * m);
    if r.w < px(40) || r.h < px(30) {
        return;
    }
    let radius = pxf(10.0);
    // Wallpaper: both appearance variants stay dark; only the purple depth changes.
    let stops = if dark {
        [
            GradientStop::new(0.0, Color::hex(0x171026)),
            GradientStop::new(1.0, Color::hex(0x09070D)),
        ]
    } else {
        [
            GradientStop::new(0.0, Color::hex(0x100C18)),
            GradientStop::new(1.0, Color::hex(0x050408)),
        ]
    };
    c.fill_gradient(r, &LinearGradient::vertical(r, &stops));
    c.intersect_clip(r);
    let glow = if dark {
        Color::rgba(167, 139, 250, 48)
    } else {
        Color::rgba(139, 92, 246, 30)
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
    window(c, back, look, false, k);
    let front = Rect::new(
        r.x + w * 10 / 100,
        r.y + h * 22 / 100,
        w * 58 / 100,
        h * 52 / 100,
    );
    window(c, front, look, true, k);
    // The floating panel.
    let ph = (h / 9).max(px(8));
    let panel = Rect::new(r.x + px(6), r.bottom() - ph - px(5), w - px(12), ph);
    c.fill_rounded_rect(panel, ph as f32 / 2.0, look.chrome.fade(235));
    c.fill_circle(
        (panel.x + ph / 2 + px(2)) as f32,
        (panel.y + ph / 2) as f32,
        ph as f32 / 4.0,
        look.accent,
    );
    let tb = Rect::new(panel.x + ph + px(6), panel.y + ph / 3, w / 6, ph / 3);
    c.fill_rounded_rect(tb, pxf(2.0), look.text_dim.fade(110));
    let clock = Rect::new(
        panel.right() - w / 7 - px(4),
        panel.y + ph / 3,
        w / 7,
        ph / 3,
    );
    c.fill_rounded_rect(clock, pxf(2.0), look.text.fade(160));
    c.reset_clip();
    // Round the wallpaper's corners: a thick ring in the card colour hides what is outside.
    c.stroke_rounded_rect(r.outset(m), radius + pxf(4.0), pxf(8.0), host.surface);
    let l = k.line();
    c.stroke_rounded_rect(r, radius, l as f32, host.border);
    let ring = Rect::new(l, l, s.w - 2 * l, s.h - 2 * l);
    if st.selected {
        c.stroke_rounded_rect(ring, radius + pxf(3.0), pxf(2.5), host.accent);
    } else if st.hover {
        c.stroke_rounded_rect(ring, radius + pxf(3.0), pxf(1.5), host.border_strong);
    }
    if st.focused && !st.selected {
        c.stroke_rounded_rect(ring, radius + pxf(3.0), pxf(2.0), host.accent_soft);
    } else if st.focused {
        c.stroke_rounded_rect(
            Rect::new(0, 0, s.w, s.h),
            radius + pxf(4.0),
            l as f32,
            host.accent_soft,
        );
    }
}

fn window(c: &mut Canvas<'_>, r: Rect, p: &Palette, front: bool, k: Scale) {
    let (px, pxf) = (|v: i32| k.px(v), |v: f32| k.pxf(v));
    let rad = pxf(5.0);
    // Soft shadow.
    c.fill_rounded_rect(
        r.translate(0, px(2)),
        rad,
        Color::rgba(0, 0, 0, if front { 40 } else { 24 }),
    );
    c.fill_rounded_rect(r, rad, p.bg);
    let title_h = (r.h / 6).clamp(px(7), px(14));
    let tb = Rect::new(r.x, r.y, r.w, title_h);
    c.fill_rounded_rect(tb, rad, p.chrome);
    let three = px(3);
    c.fill_rect(Rect::new(r.x, r.y + title_h - three, r.w, three), p.chrome);
    c.fill_rect(Rect::new(r.x, r.y + title_h, r.w, k.line()), p.border);
    c.fill_rounded_rect(
        Rect::new(r.x + px(6), r.y + title_h / 2 - px(1), r.w / 3, three),
        three as f32 * 0.5,
        p.text_dim.fade(150),
    );
    let dot = title_h as f32 / 5.0;
    c.fill_circle(
        (r.right() - px(7)) as f32,
        (r.y + title_h / 2) as f32,
        dot,
        p.text_dim.fade(160),
    );
    if !front {
        return;
    }
    // A card with text lines and an accent button.
    let six = px(6);
    let body = Rect::new(
        r.x + six,
        r.y + title_h + six,
        r.w - 2 * six,
        r.h - title_h - 2 * six,
    );
    c.fill_rounded_rect(body, pxf(4.0), p.surface);
    let mut y = body.y + six;
    for (i, frac) in [70, 90, 55].iter().enumerate() {
        let col = if i == 0 {
            p.text.fade(200)
        } else {
            p.text_dim.fade(140)
        };
        c.fill_rounded_rect(
            Rect::new(body.x + six, y, (body.w - 2 * six) * frac / 100, three),
            three as f32 * 0.5,
            col,
        );
        y += px(7);
    }
    let bw = body.w / 3;
    let bh = px(7);
    let btn = Rect::new(body.right() - bw - six, body.bottom() - px(11), bw, bh);
    if btn.y > y {
        c.fill_rounded_rect(btn, bh as f32 * 0.5, p.accent);
    }
}
