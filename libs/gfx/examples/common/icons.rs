//! Vector icons drawn as paths in a 24×24 design grid (shared by the demo and bench).

#![allow(dead_code)]

use vibe_gfx::{Canvas, Color, Path, Rasterizer, Transform};

/// How an icon is painted.
pub enum Paint {
    Fill(Path),
    Stroke(Path, f32),
}

fn stroke(p: Path, w: f32) -> Paint {
    Paint::Stroke(p, w)
}

pub fn magnifier() -> Vec<Paint> {
    let mut c = Path::new();
    c.circle(10.0, 10.0, 6.5);
    let mut h = Path::new();
    h.move_to(15.0, 15.0).line_to(20.5, 20.5);
    vec![stroke(c, 2.0), stroke(h, 2.4)]
}

pub fn home() -> Vec<Paint> {
    let mut p = Path::new();
    p.move_to(3.0, 11.5).line_to(12.0, 3.5).line_to(21.0, 11.5);
    let mut b = Path::new();
    b.move_to(5.5, 10.0).line_to(5.5, 20.5).line_to(10.0, 20.5).line_to(10.0, 14.5).line_to(14.0, 14.5)
        .line_to(14.0, 20.5).line_to(18.5, 20.5).line_to(18.5, 10.0);
    vec![stroke(p, 2.0), stroke(b, 2.0)]
}

pub fn heart() -> Vec<Paint> {
    let mut p = Path::new();
    p.move_to(12.0, 20.5)
        .cubic_to(5.0, 15.5, 2.0, 12.0, 2.5, 8.0)
        .cubic_to(3.0, 4.5, 6.0, 3.0, 8.0, 3.0)
        .cubic_to(10.0, 3.0, 11.3, 4.2, 12.0, 5.6)
        .cubic_to(12.7, 4.2, 14.0, 3.0, 16.0, 3.0)
        .cubic_to(18.0, 3.0, 21.0, 4.5, 21.5, 8.0)
        .cubic_to(22.0, 12.0, 19.0, 15.5, 12.0, 20.5)
        .close();
    vec![Paint::Fill(p)]
}

pub fn star() -> Vec<Paint> {
    let mut p = Path::new();
    for i in 0..10 {
        let a = -std::f32::consts::FRAC_PI_2 + i as f32 * std::f32::consts::PI / 5.0;
        let r = if i % 2 == 0 { 10.0 } else { 4.2 };
        let (x, y) = (12.0 + r * a.cos(), 12.5 + r * a.sin());
        if i == 0 {
            p.move_to(x, y);
        } else {
            p.line_to(x, y);
        }
    }
    p.close();
    vec![Paint::Fill(p)]
}

pub fn gear() -> Vec<Paint> {
    let mut p = Path::new();
    let teeth = 8;
    for i in 0..teeth * 4 {
        let a = i as f32 * std::f32::consts::TAU / (teeth * 4) as f32;
        let r = if (i / 2) % 2 == 0 { 10.5 } else { 7.8 };
        let (x, y) = (12.0 + r * a.cos(), 12.0 + r * a.sin());
        if i == 0 {
            p.move_to(x, y);
        } else {
            p.line_to(x, y);
        }
    }
    p.close();
    // Hole: reverse winding.
    p.move_to(12.0 + 3.5, 12.0);
    p.arc(12.0, 12.0, 3.5, 0.0, -std::f32::consts::TAU);
    p.close();
    vec![Paint::Fill(p)]
}

pub fn folder() -> Vec<Paint> {
    let mut back = Path::new();
    back.move_to(2.5, 6.0).line_to(2.5, 4.5).line_to(9.0, 4.5).line_to(11.0, 7.0).line_to(21.5, 7.0)
        .line_to(21.5, 19.5).line_to(2.5, 19.5).close();
    vec![Paint::Fill(back)]
}

pub fn terminal() -> Vec<Paint> {
    let mut chev = Path::new();
    chev.move_to(5.0, 7.0).line_to(10.5, 12.0).line_to(5.0, 17.0);
    let mut bar = Path::new();
    bar.move_to(12.5, 17.5).line_to(19.0, 17.5);
    vec![stroke(chev, 2.4), stroke(bar, 2.4)]
}

pub fn globe() -> Vec<Paint> {
    let mut c = Path::new();
    c.circle(12.0, 12.0, 9.0);
    let mut e = Path::new();
    e.ellipse(12.0, 12.0, 4.0, 9.0);
    let mut l = Path::new();
    l.move_to(3.0, 12.0).line_to(21.0, 12.0);
    l.move_to(4.5, 7.5).line_to(19.5, 7.5);
    l.move_to(4.5, 16.5).line_to(19.5, 16.5);
    vec![stroke(c, 1.6), stroke(e, 1.4), stroke(l, 1.2)]
}

pub fn music() -> Vec<Paint> {
    let mut p = Path::new();
    p.ellipse(7.5, 17.5, 3.5, 2.7);
    p.ellipse(17.0, 15.5, 3.5, 2.7);
    let mut s = Path::new();
    s.move_to(10.6, 17.0).line_to(10.6, 5.5).line_to(20.1, 3.5).line_to(20.1, 15.0);
    let mut b = Path::new();
    b.move_to(10.6, 8.5).line_to(20.1, 6.5);
    vec![Paint::Fill(p), stroke(s, 1.8), stroke(b, 2.6)]
}

pub fn calendar() -> Vec<Paint> {
    let mut f = Path::new();
    f.rounded_rect(3.5, 5.0, 17.0, 15.5, 2.5);
    let mut h = Path::new();
    h.move_to(3.5, 9.5).line_to(20.5, 9.5);
    h.move_to(8.0, 3.0).line_to(8.0, 6.5);
    h.move_to(16.0, 3.0).line_to(16.0, 6.5);
    let mut d = Path::new();
    for (x, y) in [(8.0, 13.0), (12.0, 13.0), (16.0, 13.0), (8.0, 17.0), (12.0, 17.0)] {
        d.circle(x, y, 1.1);
    }
    vec![stroke(f, 1.8), stroke(h, 1.8), Paint::Fill(d)]
}

pub fn trash() -> Vec<Paint> {
    let mut lid = Path::new();
    lid.move_to(3.5, 6.5).line_to(20.5, 6.5);
    lid.move_to(9.0, 6.5).line_to(9.5, 3.5).line_to(14.5, 3.5).line_to(15.0, 6.5);
    let mut body = Path::new();
    body.move_to(5.5, 6.5).line_to(6.8, 20.5).line_to(17.2, 20.5).line_to(18.5, 6.5);
    let mut ribs = Path::new();
    ribs.move_to(10.0, 10.0).line_to(10.2, 17.0);
    ribs.move_to(14.0, 10.0).line_to(13.8, 17.0);
    vec![stroke(lid, 1.8), stroke(body, 1.8), stroke(ribs, 1.5)]
}

pub fn check() -> Vec<Paint> {
    let mut p = Path::new();
    p.move_to(5.0, 12.5).line_to(10.0, 17.5).line_to(19.5, 6.5);
    vec![stroke(p, 2.6)]
}

pub fn close_x() -> Vec<Paint> {
    let mut p = Path::new();
    p.move_to(6.0, 6.0).line_to(18.0, 18.0);
    p.move_to(18.0, 6.0).line_to(6.0, 18.0);
    vec![stroke(p, 2.4)]
}

pub fn wifi() -> Vec<Paint> {
    use std::f32::consts::PI;
    let mut p = Path::new();
    for r in [4.5f32, 9.0, 13.5] {
        p.move_to(12.0 + r * (-PI * 0.75).cos(), 19.0 + r * (-PI * 0.75).sin());
        p.arc(12.0, 19.0, r, -PI * 0.75, -PI * 0.25);
    }
    let mut d = Path::new();
    d.circle(12.0, 19.0, 1.6);
    vec![stroke(p, 2.0), Paint::Fill(d)]
}

pub fn battery() -> Vec<Paint> {
    let mut o = Path::new();
    o.rounded_rect(2.0, 7.0, 18.0, 10.0, 2.5);
    let mut f = Path::new();
    f.rounded_rect(4.0, 9.0, 11.0, 6.0, 1.2);
    f.rounded_rect(20.8, 10.0, 1.8, 4.0, 0.8);
    vec![stroke(o, 1.4), Paint::Fill(f)]
}

/// Draws an icon at `(x, y)` scaled to `size` pixels. Stroke widths scale with the icon.
pub fn draw(c: &mut Canvas<'_>, r: &mut Rasterizer, icon: &[Paint], x: f32, y: f32, size: f32, color: Color) {
    let s = size / 24.0;
    let xf = Transform::scale(s, s).then(&Transform::translate(x, y));
    for p in icon {
        match p {
            Paint::Fill(path) => r.fill_path(c, path, &xf, color),
            Paint::Stroke(path, w) => r.stroke_path(c, path, &xf, w * s, color),
        }
    }
}
