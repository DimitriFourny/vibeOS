//! Time-series graphs: a soft gradient under an anti-aliased line, a quiet grid whose
//! vertical lines move with time (so the graph visibly scrolls), and gaps where sampling
//! paused (window minimized) instead of a misleading straight line.

use vibe_gfx::{
    Canvas, Color, GlyphCache, GradientStop, LinearGradient, Path, Point, Rasterizer, Rect,
    TextStyle, Transform, draw_text, measure,
};
use vibe_ui::Theme;

use crate::cpu::History;

/// Accent of memory graphs: a lagoon blue beside the teal CPU accent.
pub fn memory_color(dark: bool) -> Color {
    if dark {
        Color::hex(0x6FA6E6)
    } else {
        Color::hex(0x2F6DB5)
    }
}

/// Received and sent lines of the network graph (violet and amber, apart from the CPU
/// teal and the memory blue).
pub fn network_colors(dark: bool) -> (Color, Color) {
    if dark {
        (Color::hex(0xA996F2), Color::hex(0xE9A25E))
    } else {
        (Color::hex(0x7357C4), Color::hex(0xC0702A))
    }
}

/// What a graph shows and how.
#[derive(Clone, Copy, Debug)]
pub struct Style<'a> {
    pub color: Color,
    /// Line width in pixels.
    pub line: f32,
    /// Horizontal grid lines at quarters, vertical every `grid_ms`.
    pub grid: bool,
    pub grid_ms: u64,
    /// Label of the top grid line (`100 %`), drawn small in the top-left corner.
    pub top_label: Option<&'a str>,
    /// Time span of the graph's width.
    pub span_ms: u64,
    /// Consecutive samples further apart than this are not joined.
    pub max_gap_ms: u64,
    /// The value at the top edge (1 for fractions; a rate scale for throughput).
    pub max: f32,
}

/// Reusable scratch (rasterizer cells, path) so repainting does not allocate.
pub struct Painter {
    raster: Rasterizer,
    path: Path,
}

impl Default for Painter {
    fn default() -> Self {
        Painter::new()
    }
}

impl Painter {
    /// A painter with empty scratch buffers.
    pub fn new() -> Painter {
        Painter {
            raster: Rasterizer::new(),
            path: Path::new(),
        }
    }

    /// Paints `h` (values 0..=1) into `r`, the newest sample (taken at `now_ms`) at the right
    /// edge. The area is first filled with the theme's surface colour.
    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        c: &mut Canvas<'_>,
        glyphs: &mut GlyphCache,
        t: &Theme,
        r: Rect,
        h: &History,
        now_ms: u64,
        s: &Style<'_>,
    ) {
        let col = t.colors;
        let bg = col.surface;
        c.fill_rect(r, bg);
        if r.w < 4 || r.h < 4 {
            return;
        }
        let (left, right, top, bottom) = (
            r.x as f32,
            r.right() as f32,
            r.y as f32,
            r.bottom() as f32 - 1.0,
        );
        let hgt = bottom - top;
        let px = |tm: u64| {
            right - (now_ms.saturating_sub(tm)) as f32 / s.span_ms.max(1) as f32 * (right - left)
        };
        let max = s.max.max(f32::MIN_POSITIVE);
        let py = |v: f32| bottom - (v / max).clamp(0.0, 1.0) * (hgt - 1.0);
        let stops = [
            GradientStop::new(0.0, s.color.fade(if t.dark { 110 } else { 80 })),
            GradientStop::new(1.0, s.color.fade(if t.dark { 14 } else { 10 })),
        ];
        let grad = LinearGradient::vertical(r, &stops);
        let saved = c.clip();
        // Segments of samples close enough in time to be joined.
        let mut i = 0;
        let n = h.len();
        while i < n {
            let mut j = i + 1;
            while j < n {
                let (a, b) = (
                    h.get(j - 1).unwrap_or_default(),
                    h.get(j).unwrap_or_default(),
                );
                if b.0.saturating_sub(a.0) > s.max_gap_ms {
                    break;
                }
                j += 1;
            }
            self.segment(c, &grad, r, bg, h, i, j, &px, &py, top);
            i = j;
        }
        c.set_clip(saved);
        if s.grid {
            let line = if t.dark {
                col.border.fade(200)
            } else {
                col.border.fade(150)
            };
            let l = t.line();
            for q in 1..4 {
                let y = r.y + (r.h * q) / 4;
                c.fill_rect(Rect::new(r.x, y, r.w, l), line);
            }
            if s.grid_ms > 0 {
                let mut tm = now_ms - now_ms % s.grid_ms;
                loop {
                    let x = px(tm);
                    if x < left {
                        break;
                    }
                    c.fill_rect(Rect::new(x as i32, r.y, l, r.h), line.fade(140));
                    if tm < s.grid_ms {
                        break;
                    }
                    tm -= s.grid_ms;
                }
            }
        }
        self.stroke_series(c, r, h, now_ms, s);
        if let Some(label) = s.top_label {
            let px = |v: i32| t.px(v);
            let st = TextStyle::new(t.fonts.ui, t.pxf(11.0), col.text_dim);
            let w = measure(&st, label) as i32;
            c.fill_rect(
                Rect::new(r.x + px(4), r.y + px(3), w + px(6), px(14)),
                bg.fade(220),
            );
            draw_text(c, glyphs, &st, Point::new(r.x + px(7), r.y + px(14)), label);
        }
    }

    /// Draws `h` as a line only, over what [`Painter::paint`] drew in `r` (a second series).
    pub fn line(&mut self, c: &mut Canvas<'_>, r: Rect, h: &History, now_ms: u64, s: &Style<'_>) {
        if r.w < 4 || r.h < 4 {
            return;
        }
        let saved = c.clip();
        c.intersect_clip(r);
        self.stroke_series(c, r, h, now_ms, s);
        c.set_clip(saved);
    }

    /// A key in the top-left corner of `r`, where [`Style::top_label`] goes: `lead` (the
    /// scale), then a short coloured swatch before each name of `items`.
    pub fn legend(
        &mut self,
        c: &mut Canvas<'_>,
        glyphs: &mut GlyphCache,
        t: &Theme,
        r: Rect,
        lead: &str,
        items: &[(Color, &str)],
    ) {
        let px = |v: i32| t.px(v);
        let st = TextStyle::new(t.fonts.ui, t.pxf(11.0), t.colors.text_dim);
        let w = measure(&st, lead) as i32
            + items
                .iter()
                .map(|(_, n)| px(24) + measure(&st, n) as i32)
                .sum::<i32>();
        c.fill_rect(
            Rect::new(r.x + px(4), r.y + px(3), w + px(6), px(14)),
            t.colors.surface.fade(220),
        );
        let base = r.y + px(14);
        let mut x = r.x + px(7);
        x += draw_text(c, glyphs, &st, Point::new(x, base), lead) as i32;
        for (color, name) in items {
            x += px(10);
            c.fill_rect(Rect::new(x, r.y + px(9), px(10), px(2)), *color);
            x += px(14);
            x += draw_text(c, glyphs, &st, Point::new(x, base), name) as i32;
        }
    }

    /// The line of `h` (one stroke per segment of joined samples; a dot for a lone one).
    fn stroke_series(
        &mut self,
        c: &mut Canvas<'_>,
        r: Rect,
        h: &History,
        now_ms: u64,
        s: &Style<'_>,
    ) {
        let (left, right, bottom) = (r.x as f32, r.right() as f32, r.bottom() as f32 - 1.0);
        let hgt = bottom - r.y as f32;
        let px = |tm: u64| {
            right - (now_ms.saturating_sub(tm)) as f32 / s.span_ms.max(1) as f32 * (right - left)
        };
        let max = s.max.max(f32::MIN_POSITIVE);
        let py = |v: f32| bottom - (v / max).clamp(0.0, 1.0) * (hgt - 1.0);
        let n = h.len();
        let mut i = 0;
        while i < n {
            self.path.clear();
            let (t0, v0) = h.get(i).unwrap_or_default();
            self.path.move_to(px(t0), py(v0));
            let mut j = i + 1;
            while j < n {
                let (ta, _) = h.get(j - 1).unwrap_or_default();
                let (tb, vb) = h.get(j).unwrap_or_default();
                if tb.saturating_sub(ta) > s.max_gap_ms {
                    break;
                }
                self.path.line_to(px(tb), py(vb));
                j += 1;
            }
            if j - i == 1 {
                c.fill_circle(px(t0), py(v0), s.line, s.color);
            } else {
                self.raster
                    .stroke_path(c, &self.path, &Transform::IDENTITY, s.line, s.color);
            }
            i = j;
        }
    }

    /// Gradient under samples `i..j`, then the area above the curve covered with `bg`.
    #[allow(clippy::too_many_arguments)]
    fn segment(
        &mut self,
        c: &mut Canvas<'_>,
        grad: &LinearGradient<'_>,
        r: Rect,
        bg: Color,
        h: &History,
        i: usize,
        j: usize,
        px: &impl Fn(u64) -> f32,
        py: &impl Fn(f32) -> f32,
        top: f32,
    ) {
        if j - i < 2 {
            return;
        }
        let x0 = px(h.get(i).unwrap_or_default().0);
        let x1 = px(h.get(j - 1).unwrap_or_default().0);
        let span = Rect::new(
            x0.max(r.x as f32) as i32,
            r.y,
            (x1 - x0.max(r.x as f32)) as i32 + 1,
            r.h,
        );
        let saved = c.clip();
        c.intersect_clip(span);
        c.fill_gradient(r, grad);
        // The cover reaches past both ends so no anti-aliased sliver of gradient shows at
        // the segment's edges.
        self.path.clear();
        let (_, v0) = h.get(i).unwrap_or_default();
        let (_, v1) = h.get(j - 1).unwrap_or_default();
        self.path
            .move_to(x0 - 2.0, top - 1.0)
            .line_to(x0 - 2.0, py(v0));
        for k in i..j {
            let (tm, v) = h.get(k).unwrap_or_default();
            self.path.line_to(px(tm), py(v));
        }
        self.path
            .line_to(x1 + 2.0, py(v1))
            .line_to(x1 + 2.0, top - 1.0)
            .close();
        self.raster
            .fill_path(c, &self.path, &Transform::IDENTITY, bg);
        c.set_clip(saved);
    }
}
