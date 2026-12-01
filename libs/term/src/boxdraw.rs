//! Box-drawing (U+2500–257F), block elements (U+2580–259F), braille (U+2800–28FF) and the
//! powerline separators (U+E0B0–E0B3) drawn as geometry instead of font glyphs, so lines
//! from neighbouring cells meet exactly whatever the cell size.
//!
//! Everything is drawn inside the cell rectangle given (the caller clips to it).

use vibe_gfx::{Canvas, Color, Path, PointF, Rasterizer, Rect, Transform};

/// Line weight per direction: 0 none, 1 light, 2 heavy, 3 double.
const fn b(l: u8, r: u8, u: u8, d: u8) -> u8 {
    l | r << 2 | u << 4 | d << 6
}

/// Weights for U+2500..=U+257F (`0` = special, handled elsewhere).
#[rustfmt::skip]
const LINES: [u8; 128] = [
    b(1, 1, 0, 0), b(2, 2, 0, 0), b(0, 0, 1, 1), b(0, 0, 2, 2), // ─ ━ │ ┃
    0, 0, 0, 0, 0, 0, 0, 0,                                      // ┄ ┅ ┆ ┇ ┈ ┉ ┊ ┋ (dashes)
    b(0, 1, 0, 1), b(0, 2, 0, 1), b(0, 1, 0, 2), b(0, 2, 0, 2), // ┌ ┍ ┎ ┏
    b(1, 0, 0, 1), b(2, 0, 0, 1), b(1, 0, 0, 2), b(2, 0, 0, 2), // ┐ ┑ ┒ ┓
    b(0, 1, 1, 0), b(0, 2, 1, 0), b(0, 1, 2, 0), b(0, 2, 2, 0), // └ ┕ ┖ ┗
    b(1, 0, 1, 0), b(2, 0, 1, 0), b(1, 0, 2, 0), b(2, 0, 2, 0), // ┘ ┙ ┚ ┛
    b(0, 1, 1, 1), b(0, 2, 1, 1), b(0, 1, 2, 1), b(0, 1, 1, 2), // ├ ┝ ┞ ┟
    b(0, 1, 2, 2), b(0, 2, 2, 1), b(0, 2, 1, 2), b(0, 2, 2, 2), // ┠ ┡ ┢ ┣
    b(1, 0, 1, 1), b(2, 0, 1, 1), b(1, 0, 2, 1), b(1, 0, 1, 2), // ┤ ┥ ┦ ┧
    b(1, 0, 2, 2), b(2, 0, 2, 1), b(2, 0, 1, 2), b(2, 0, 2, 2), // ┨ ┩ ┪ ┫
    b(1, 1, 0, 1), b(2, 1, 0, 1), b(1, 2, 0, 1), b(2, 2, 0, 1), // ┬ ┭ ┮ ┯
    b(1, 1, 0, 2), b(2, 1, 0, 2), b(1, 2, 0, 2), b(2, 2, 0, 2), // ┰ ┱ ┲ ┳
    b(1, 1, 1, 0), b(2, 1, 1, 0), b(1, 2, 1, 0), b(2, 2, 1, 0), // ┴ ┵ ┶ ┷
    b(1, 1, 2, 0), b(2, 1, 2, 0), b(1, 2, 2, 0), b(2, 2, 2, 0), // ┸ ┹ ┺ ┻
    b(1, 1, 1, 1), b(2, 1, 1, 1), b(1, 2, 1, 1), b(2, 2, 1, 1), // ┼ ┽ ┾ ┿
    b(1, 1, 2, 1), b(1, 1, 1, 2), b(1, 1, 2, 2), b(2, 1, 2, 1), // ╀ ╁ ╂ ╃
    b(1, 2, 2, 1), b(2, 1, 1, 2), b(1, 2, 1, 2), b(2, 2, 2, 1), // ╄ ╅ ╆ ╇
    b(2, 2, 1, 2), b(2, 1, 2, 2), b(1, 2, 2, 2), b(2, 2, 2, 2), // ╈ ╉ ╊ ╋
    0, 0, 0, 0,                                                  // ╌ ╍ ╎ ╏ (dashes)
    b(3, 3, 0, 0), b(0, 0, 3, 3), b(0, 3, 0, 1), b(0, 1, 0, 3), // ═ ║ ╒ ╓
    b(0, 3, 0, 3), b(3, 0, 0, 1), b(1, 0, 0, 3), b(3, 0, 0, 3), // ╔ ╕ ╖ ╗
    b(0, 3, 1, 0), b(0, 1, 3, 0), b(0, 3, 3, 0), b(3, 0, 1, 0), // ╘ ╙ ╚ ╛
    b(1, 0, 3, 0), b(3, 0, 3, 0), b(0, 3, 1, 1), b(0, 1, 3, 3), // ╜ ╝ ╞ ╟
    b(0, 3, 3, 3), b(3, 0, 1, 1), b(1, 0, 3, 3), b(3, 0, 3, 3), // ╠ ╡ ╢ ╣
    b(3, 3, 0, 1), b(1, 1, 0, 3), b(3, 3, 0, 3), b(3, 3, 1, 0), // ╤ ╥ ╦ ╧
    b(1, 1, 3, 0), b(3, 3, 3, 0), b(3, 3, 1, 1), b(1, 1, 3, 3), // ╨ ╩ ╪ ╫
    b(3, 3, 3, 3), 0, 0, 0,                                      // ╬ ╭ ╮ ╯
    0, 0, 0, 0,                                                  // ╰ ╱ ╲ ╳
    b(1, 0, 0, 0), b(0, 0, 1, 0), b(0, 1, 0, 0), b(0, 0, 0, 1), // ╴ ╵ ╶ ╷
    b(2, 0, 0, 0), b(0, 0, 2, 0), b(0, 2, 0, 0), b(0, 0, 0, 2), // ╸ ╹ ╺ ╻
    b(1, 2, 0, 0), b(0, 0, 1, 2), b(2, 1, 0, 0), b(0, 0, 2, 1), // ╼ ╽ ╾ ╿
];

/// True if `c` is drawn by [`draw`].
#[inline]
pub(crate) fn handles(c: u32) -> bool {
    matches!(c, 0x2500..=0x259F | 0x2800..=0x28FF | 0xE0B0..=0xE0B3)
}

/// Scratch state for anti-aliased shapes.
pub(crate) struct Shapes {
    raster: Rasterizer,
    path: Path,
}

impl Shapes {
    pub fn new() -> Shapes {
        Shapes {
            raster: Rasterizer::new(),
            path: Path::new(),
        }
    }
}

/// Draws `c` into the cell rectangle `r` with colour `fg` over background `bg`; `lt` is the
/// light line thickness in pixels.
pub(crate) fn draw(
    cv: &mut Canvas<'_>,
    sh: &mut Shapes,
    r: Rect,
    c: u32,
    fg: Color,
    bg: Color,
    lt: i32,
) {
    match c {
        0x2504..=0x250B | 0x254C..=0x254F => dashes(cv, r, c, fg, lt),
        0x256D..=0x2570 => arc(cv, sh, r, c, fg, lt),
        0x2571..=0x2573 => {
            let (x0, y0, x1, y1) = (r.x as f32, r.y as f32, r.right() as f32, r.bottom() as f32);
            let w = lt as f32;
            if c != 0x2572 {
                cv.draw_line(PointF::new(x0, y1), PointF::new(x1, y0), w, fg);
            }
            if c != 0x2571 {
                cv.draw_line(PointF::new(x0, y0), PointF::new(x1, y1), w, fg);
            }
        }
        0x2500..=0x257F => lines(cv, r, LINES[(c - 0x2500) as usize], fg, lt),
        0x2580..=0x259F => block(cv, r, c, fg, bg),
        0x2800..=0x28FF => braille(cv, sh, r, c, fg),
        _ => powerline(cv, sh, r, c, fg, lt),
    }
}

/// Fills `x0..x1 × y0..y1` relative to the cell.
#[inline]
fn fill(cv: &mut Canvas<'_>, r: Rect, x0: i32, y0: i32, x1: i32, y1: i32, c: Color) {
    if x1 > x0 && y1 > y0 {
        cv.fill_rect(Rect::new(r.x + x0, r.y + y0, x1 - x0, y1 - y0), c);
    }
}

fn thickness(w: u8, lt: i32) -> i32 {
    match w {
        1 => lt,
        2 => lt * 2 + (lt == 1) as i32,
        _ => 0,
    }
}

fn lines(cv: &mut Canvas<'_>, r: Rect, spec: u8, fg: Color, lt: i32) {
    let (wl, wr, wu, wd) = (spec & 3, (spec >> 2) & 3, (spec >> 4) & 3, (spec >> 6) & 3);
    let (cw, ch) = (r.w, r.h);
    let dh = wl == 3 || wr == 3;
    let dv = wu == 3 || wd == 3;
    // Double lines: two strokes `lt` thick with an `lt` gap, centred.
    let vx = (cw - 3 * lt) / 2;
    let (xl, xr) = ((vx, vx + lt), (vx + 2 * lt, vx + 3 * lt));
    let hy = (ch - 3 * lt) / 2;
    let (yt, yb) = ((hy, hy + lt), (hy + 2 * lt, hy + 3 * lt));
    // Single/heavy knot.
    let mut tv = thickness(wu, lt).max(thickness(wd, lt));
    let mut th = thickness(wl, lt).max(thickness(wr, lt));
    if tv == 0 {
        tv = th.max(lt);
    }
    if th == 0 {
        th = tv;
    }
    let vs = ((cw - tv) / 2, (cw - tv) / 2 + tv);
    let hs = ((ch - th) / 2, (ch - th) / 2 + th);

    // Horizontal arms.
    for (w, left) in [(wl, true), (wr, false)] {
        match w {
            0 => {}
            3 => {
                let (top, bot) = if dv {
                    if left {
                        let t = if wu == 3 {
                            xl.1
                        } else if wd == 3 {
                            xr.1
                        } else {
                            cw
                        };
                        let b = if wd == 3 {
                            xl.1
                        } else if wu == 3 {
                            xr.1
                        } else {
                            cw
                        };
                        (t, b)
                    } else {
                        let t = if wu == 3 {
                            xr.0
                        } else if wd == 3 {
                            xl.0
                        } else {
                            0
                        };
                        let b = if wd == 3 {
                            xr.0
                        } else if wu == 3 {
                            xl.0
                        } else {
                            0
                        };
                        (t, b)
                    }
                } else if wu != 0 || wd != 0 {
                    if left { (vs.1, vs.1) } else { (vs.0, vs.0) }
                } else if left {
                    (cw, cw)
                } else {
                    (0, 0)
                };
                if left {
                    fill(cv, r, 0, yt.0, top, yt.1, fg);
                    fill(cv, r, 0, yb.0, bot, yb.1, fg);
                } else {
                    fill(cv, r, top, yt.0, cw, yt.1, fg);
                    fill(cv, r, bot, yb.0, cw, yb.1, fg);
                }
            }
            _ => {
                let t = thickness(w, lt);
                let y0 = (ch - t) / 2;
                if left {
                    let end = if dv {
                        if wr != 0 {
                            cw
                        } else if wu == 3 && wd == 3 {
                            xl.1
                        } else {
                            xr.1
                        }
                    } else {
                        vs.1
                    };
                    fill(cv, r, 0, y0, end, y0 + t, fg);
                } else {
                    let start = if dv {
                        if wl != 0 {
                            0
                        } else if wu == 3 && wd == 3 {
                            xr.0
                        } else {
                            xl.0
                        }
                    } else {
                        vs.0
                    };
                    fill(cv, r, start, y0, cw, y0 + t, fg);
                }
            }
        }
    }
    // Vertical arms.
    for (w, up) in [(wu, true), (wd, false)] {
        match w {
            0 => {}
            3 => {
                let (lft, rgt) = if dh {
                    if up {
                        let l = if wl == 3 {
                            yt.1
                        } else if wr == 3 {
                            yb.1
                        } else {
                            ch
                        };
                        let g = if wr == 3 {
                            yt.1
                        } else if wl == 3 {
                            yb.1
                        } else {
                            ch
                        };
                        (l, g)
                    } else {
                        let l = if wl == 3 {
                            yb.0
                        } else if wr == 3 {
                            yt.0
                        } else {
                            0
                        };
                        let g = if wr == 3 {
                            yb.0
                        } else if wl == 3 {
                            yt.0
                        } else {
                            0
                        };
                        (l, g)
                    }
                } else if wl != 0 || wr != 0 {
                    if up { (hs.1, hs.1) } else { (hs.0, hs.0) }
                } else if up {
                    (ch, ch)
                } else {
                    (0, 0)
                };
                if up {
                    fill(cv, r, xl.0, 0, xl.1, lft, fg);
                    fill(cv, r, xr.0, 0, xr.1, rgt, fg);
                } else {
                    fill(cv, r, xl.0, lft, xl.1, ch, fg);
                    fill(cv, r, xr.0, rgt, xr.1, ch, fg);
                }
            }
            _ => {
                let t = thickness(w, lt);
                let x0 = (cw - t) / 2;
                if up {
                    let end = if dh {
                        if wd != 0 {
                            ch
                        } else if wl == 3 && wr == 3 {
                            yt.1
                        } else {
                            yb.1
                        }
                    } else {
                        hs.1
                    };
                    fill(cv, r, x0, 0, x0 + t, end, fg);
                } else {
                    let start = if dh {
                        if wu != 0 {
                            0
                        } else if wl == 3 && wr == 3 {
                            yb.0
                        } else {
                            yt.0
                        }
                    } else {
                        hs.0
                    };
                    fill(cv, r, x0, start, x0 + t, ch, fg);
                }
            }
        }
    }
}

fn dashes(cv: &mut Canvas<'_>, r: Rect, c: u32, fg: Color, lt: i32) {
    // (count, heavy, vertical)
    let (n, heavy, vert) = match c {
        0x2504 => (3, false, false),
        0x2505 => (3, true, false),
        0x2506 => (3, false, true),
        0x2507 => (3, true, true),
        0x2508 => (4, false, false),
        0x2509 => (4, true, false),
        0x250A => (4, false, true),
        0x250B => (4, true, true),
        0x254C => (2, false, false),
        0x254D => (2, true, false),
        0x254E => (2, false, true),
        _ => (2, true, true),
    };
    let t = thickness(if heavy { 2 } else { 1 }, lt);
    let len = if vert { r.h } else { r.w };
    for i in 0..n {
        let a = len * i / n;
        let e = len * (i + 1) / n;
        let gap = ((e - a) / 3).max(1);
        let (s0, s1) = (a + gap / 2, e - (gap - gap / 2));
        if vert {
            let x0 = (r.w - t) / 2;
            fill(cv, r, x0, s0, x0 + t, s1, fg);
        } else {
            let y0 = (r.h - t) / 2;
            fill(cv, r, s0, y0, s1, y0 + t, fg);
        }
    }
}

fn arc(cv: &mut Canvas<'_>, sh: &mut Shapes, r: Rect, c: u32, fg: Color, lt: i32) {
    use core::f32::consts::PI;
    let t = lt as f32;
    // Same centre lines as the straight light lines.
    let cx = r.x as f32 + ((r.w - lt) / 2) as f32 + t / 2.0;
    let cy = r.y as f32 + ((r.h - lt) / 2) as f32 + t / 2.0;
    let rad = (r.w.min(r.h) as f32 / 2.0).max(1.0);
    let (x0, y0, x1, y1) = (
        r.x as f32 - 1.0,
        r.y as f32 - 1.0,
        r.right() as f32 + 1.0,
        r.bottom() as f32 + 1.0,
    );
    let p = &mut sh.path;
    p.clear();
    match c {
        0x256D => {
            // ╭ right + down
            p.move_to(cx, y1)
                .line_to(cx, cy + rad)
                .arc(cx + rad, cy + rad, rad, PI, 1.5 * PI)
                .line_to(x1, cy);
        }
        0x256E => {
            // ╮ left + down
            p.move_to(x0, cy)
                .line_to(cx - rad, cy)
                .arc(cx - rad, cy + rad, rad, 1.5 * PI, 2.0 * PI)
                .line_to(cx, y1);
        }
        0x256F => {
            // ╯ left + up
            p.move_to(cx, y0)
                .line_to(cx, cy - rad)
                .arc(cx - rad, cy - rad, rad, 0.0, 0.5 * PI)
                .line_to(x0, cy);
        }
        _ => {
            // ╰ right + up
            p.move_to(x1, cy)
                .line_to(cx + rad, cy)
                .arc(cx + rad, cy - rad, rad, 0.5 * PI, PI)
                .line_to(cx, y0);
        }
    }
    sh.raster
        .stroke_path(cv, &sh.path, &Transform::IDENTITY, t, fg);
}

fn block(cv: &mut Canvas<'_>, r: Rect, c: u32, fg: Color, bg: Color) {
    let (w, h) = (r.w, r.h);
    let eighth_h = |k: i32| (h * k + 4) / 8;
    let eighth_w = |k: i32| (w * k + 4) / 8;
    let (hw, hh) = (w / 2, h / 2);
    match c {
        0x2580 => fill(cv, r, 0, 0, w, hh, fg),
        0x2581..=0x2588 => {
            let k = (c - 0x2580) as i32;
            fill(cv, r, 0, h - eighth_h(k), w, h, fg);
        }
        0x2589..=0x258F => {
            let k = (0x2590 - c) as i32;
            fill(cv, r, 0, 0, eighth_w(k), h, fg);
        }
        0x2590 => fill(cv, r, hw, 0, w, h, fg),
        0x2591..=0x2593 => {
            let a = [64u8, 128, 192][(c - 0x2591) as usize];
            fill(cv, r, 0, 0, w, h, bg.lerp(fg, a));
        }
        0x2594 => fill(cv, r, 0, 0, w, eighth_h(1), fg),
        0x2595 => fill(cv, r, w - eighth_w(1), 0, w, h, fg),
        _ => {
            // Quadrants: bits UL, UR, LL, LR.
            let q: u8 = match c {
                0x2596 => 0b0010,
                0x2597 => 0b0001,
                0x2598 => 0b1000,
                0x2599 => 0b1011,
                0x259A => 0b1001,
                0x259B => 0b1110,
                0x259C => 0b1101,
                0x259D => 0b0100,
                0x259E => 0b0110,
                _ => 0b0111,
            };
            if q & 8 != 0 {
                fill(cv, r, 0, 0, hw, hh, fg);
            }
            if q & 4 != 0 {
                fill(cv, r, hw, 0, w, hh, fg);
            }
            if q & 2 != 0 {
                fill(cv, r, 0, hh, hw, h, fg);
            }
            if q & 1 != 0 {
                fill(cv, r, hw, hh, w, h, fg);
            }
        }
    }
}

fn braille(cv: &mut Canvas<'_>, sh: &mut Shapes, r: Rect, c: u32, fg: Color) {
    let bits = (c - 0x2800) as u8;
    // Dot (column, row) for bits 0..8.
    const DOTS: [(i32, i32); 8] = [
        (0, 0),
        (0, 1),
        (0, 2),
        (1, 0),
        (1, 1),
        (1, 2),
        (0, 3),
        (1, 3),
    ];
    let rad = (r.w as f32 / 7.0).max(1.0);
    sh.path.clear();
    for (i, &(dx, dy)) in DOTS.iter().enumerate() {
        if bits & (1 << i) != 0 {
            let x = r.x as f32 + r.w as f32 * (0.3 + 0.4 * dx as f32);
            let y = r.y as f32 + r.h as f32 * (0.14 + 0.24 * dy as f32);
            sh.path.circle(x, y, rad);
        }
    }
    if !sh.path.is_empty() {
        sh.raster.fill_path(cv, &sh.path, &Transform::IDENTITY, fg);
    }
}

fn powerline(cv: &mut Canvas<'_>, sh: &mut Shapes, r: Rect, c: u32, fg: Color, lt: i32) {
    let (x0, y0, x1, y1) = (r.x as f32, r.y as f32, r.right() as f32, r.bottom() as f32);
    let ym = (y0 + y1) / 2.0;
    sh.path.clear();
    match c {
        0xE0B0 => {
            sh.path
                .move_to(x0, y0)
                .line_to(x1, ym)
                .line_to(x0, y1)
                .close();
            sh.raster.fill_path(cv, &sh.path, &Transform::IDENTITY, fg);
        }
        0xE0B2 => {
            sh.path
                .move_to(x1, y0)
                .line_to(x0, ym)
                .line_to(x1, y1)
                .close();
            sh.raster.fill_path(cv, &sh.path, &Transform::IDENTITY, fg);
        }
        0xE0B1 => {
            sh.path
                .move_to(x0, y0)
                .line_to(x1 - 1.0, ym)
                .line_to(x0, y1);
            sh.raster
                .stroke_path(cv, &sh.path, &Transform::IDENTITY, lt as f32, fg);
        }
        _ => {
            sh.path
                .move_to(x1, y0)
                .line_to(x0 + 1.0, ym)
                .line_to(x1, y1);
            sh.raster
                .stroke_path(cv, &sh.path, &Transform::IDENTITY, lt as f32, fg);
        }
    }
}
