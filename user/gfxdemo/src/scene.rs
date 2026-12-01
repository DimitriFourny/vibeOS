//! The demo scene: layout, state and a renderer that redraws any rectangle of the screen from
//! scratch (every layer is clipped to the damaged rectangle, so partial redraws are exact).

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_gfx::{
    Canvas, Color, Font, GlyphCache, GradientStop, LinearGradient, Path, Point, Radii, Rasterizer,
    Rect, ShadowCache, Surface, TextStyle, Transform, draw_text, measure,
};

/// Colours the e2e check looks for (opaque, so screen pixels equal them exactly).
pub const ACCENT: u32 = 0xff3d_7eff;
pub const TILE: u32 = 0xffd9_e0ec;
pub const MARKER_LEFT: u32 = 0xffff_2d78;
pub const MARKER_RIGHT: u32 = 0xff22_c55e;
pub const MARKER_MIDDLE: u32 = 0xfff5_b300;
pub const BALL: u32 = 0xffff_9f1c;
pub const TRACK: u32 = 0xff26_2f45;

const PANEL: Color = Color::rgba(248, 249, 252, 238);
const INK: Color = Color::hex(0x1c2333);
const INK2: Color = Color::hex(0x5b6478);
const RADIUS: f32 = 14.0;
const SHADOW_BLUR: i32 = 18;
const MARGIN: i32 = 28;
const GAP: i32 = 20;
pub const COLS: i32 = 8;
pub const ROWS: i32 = 4;
pub const BALL_R: i32 = 13;
const MAX_MARKERS: usize = 48;
const MAX_TEXT: usize = 600;

pub struct Fonts {
    pub regular: &'static Font<'static>,
    pub light: &'static Font<'static>,
    pub mono: &'static Font<'static>,
    pub mono_bold: &'static Font<'static>,
}

#[derive(Clone, Copy)]
pub struct Marker {
    pub x: i32,
    pub y: i32,
    pub color: u32,
}

pub struct Scene {
    pub w: i32,
    pub h: i32,
    fonts: Fonts,
    glyphs: GlyphCache,
    shadows: ShadowCache,
    // Layout.
    pub header: Rect,
    pub clock: Rect,
    pub stats: Rect,
    pub text: Rect,
    pub play: Rect,
    pub grid: Rect,
    pub anim: Rect,
    pub track: Rect,
    // State.
    pub hover: Option<usize>,
    pub markers: Vec<Marker>,
    pub typed: String,
    pub time_str: String,
    pub date_str: String,
    pub stats_lines: [String; 6],
    pub ball_x: i32,
    pub anim_running: bool,
    pub subtitle: String,
}

fn text_style(font: &'static Font<'static>, size: f32, c: Color) -> TextStyle<'static> {
    TextStyle::new(font, size, c)
}

impl Scene {
    pub fn new(w: i32, h: i32, fonts: Fonts, subtitle: String) -> Scene {
        let left_w = 380.min(w / 3);
        let header = Rect::new(MARGIN, MARGIN, (w - 2 * MARGIN - GAP) * 2 / 3, 118);
        let clock = Rect::from_ltrb(header.right() + GAP, MARGIN, w - MARGIN, header.bottom());
        let top = header.bottom() + GAP;
        let stats = Rect::new(MARGIN, top, left_w, 214);
        let text = Rect::from_ltrb(MARGIN, stats.bottom() + GAP, MARGIN + left_w, h - MARGIN);
        let right = stats.right() + GAP;
        let anim = Rect::from_ltrb(right, h - MARGIN - 96, w - MARGIN, h - MARGIN);
        let play = Rect::from_ltrb(right, top, w - MARGIN, anim.y - GAP);
        let grid = Rect::from_ltrb(
            play.x + 20,
            play.y + 64,
            play.right() - 20,
            play.bottom() - 20,
        );
        let track = Rect::from_ltrb(
            anim.x + 20,
            anim.y + 46,
            anim.right() - 20,
            anim.y + 46 + 34,
        );
        Scene {
            w,
            h,
            fonts,
            glyphs: GlyphCache::new(512 * 1024),
            shadows: ShadowCache::new(4),
            header,
            clock,
            stats,
            text,
            play,
            grid,
            anim,
            track,
            hover: None,
            markers: Vec::new(),
            typed: String::new(),
            time_str: String::new(),
            date_str: String::new(),
            stats_lines: Default::default(),
            ball_x: track.x + BALL_R + 4,
            anim_running: true,
            subtitle,
        }
    }

    pub fn screen(&self) -> Rect {
        Rect::new(0, 0, self.w, self.h)
    }

    // ---- geometry of dynamic elements --------------------------------------------------

    pub fn tile_rect(&self, i: usize) -> Rect {
        let (c, r) = (i as i32 % COLS, i as i32 / COLS);
        let gap = 10;
        let tw = (self.grid.w - gap * (COLS - 1)) / COLS;
        let th = (self.grid.h - gap * (ROWS - 1)) / ROWS;
        Rect::new(
            self.grid.x + c * (tw + gap),
            self.grid.y + r * (th + gap),
            tw,
            th,
        )
    }

    pub fn tile_at(&self, x: i32, y: i32) -> Option<usize> {
        (0..(COLS * ROWS) as usize).find(|&i| self.tile_rect(i).contains(Point::new(x, y)))
    }

    pub fn marker_rect(m: &Marker) -> Rect {
        Rect::new(m.x - 10, m.y - 10, 21, 21)
    }

    pub fn ball_rect(&self) -> Rect {
        let cy = self.track.y + self.track.h / 2;
        // Glow included.
        Rect::new(
            self.ball_x - BALL_R - 6,
            cy - BALL_R - 6,
            2 * BALL_R + 13,
            2 * BALL_R + 13,
        )
    }

    /// Ball position for time `t_ns` (a triangle wave across the track, 2.4 s per lap).
    pub fn ball_pos(&self, t_ns: u64) -> i32 {
        let lo = self.track.x + BALL_R + 4;
        let hi = self.track.right() - BALL_R - 4;
        let span = (hi - lo).max(1) as u64;
        let period = 2_400_000_000u64;
        let ph = t_ns % period;
        let half = period / 2;
        let d = if ph < half { ph } else { period - ph };
        lo + (d * span / half) as i32
    }

    pub fn time_rect(&self) -> Rect {
        self.clock.inset(16, 12)
    }

    pub fn stats_text_rect(&self) -> Rect {
        Rect::from_ltrb(
            self.stats.x + 16,
            self.stats.y + 46,
            self.stats.right() - 12,
            self.stats.bottom() - 10,
        )
    }

    pub fn text_area(&self) -> Rect {
        Rect::from_ltrb(
            self.text.x + 16,
            self.text.y + 44,
            self.text.right() - 16,
            self.text.bottom() - 34,
        )
    }

    pub fn anim_label_rect(&self) -> Rect {
        Rect::from_ltrb(
            self.anim.x + 16,
            self.anim.y + 8,
            self.anim.right() - 16,
            self.track.y - 2,
        )
    }

    // ---- state changes (each returns the damaged rectangle) -----------------------------

    pub fn add_marker(&mut self, m: Marker) -> Rect {
        let mut dmg = Scene::marker_rect(&m);
        if self.markers.len() >= MAX_MARKERS {
            let old = self.markers.remove(0);
            dmg = dmg.union(&Scene::marker_rect(&old));
        }
        self.markers.push(m);
        dmg
    }

    pub fn type_char(&mut self, c: char) {
        if self.typed.len() >= MAX_TEXT {
            let cut = self.typed.char_indices().nth(1).map_or(0, |(i, _)| i);
            self.typed.drain(..cut);
        }
        self.typed.push(c);
    }

    // ---- rendering ---------------------------------------------------------------------

    /// Redraws everything inside `clip`.
    pub fn render(&mut self, c: &mut Canvas<'_>, clip: Rect) {
        c.set_clip(clip);
        let screen = self.screen();
        let stops = [
            GradientStop::new(0.0, Color::hex(0x2a3a6e)),
            GradientStop::new(0.55, Color::hex(0x1d5a7a)),
            GradientStop::new(1.0, Color::hex(0x0e1a2c)),
        ];
        c.fill_gradient(screen, &LinearGradient::vertical(screen, &stops));
        for p in [
            self.header,
            self.clock,
            self.stats,
            self.text,
            self.play,
            self.anim,
        ] {
            let ext = p.translate(0, 6).outset(SHADOW_BLUR + 2);
            if !ext.intersects(&clip) {
                continue;
            }
            let mask = self.shadows.get(RADIUS, SHADOW_BLUR);
            c.draw_shadow(mask, p.translate(0, 6), Color::rgba(0, 0, 0, 90));
            c.fill_rounded_rect(p, RADIUS, PANEL);
        }
        if self.header.intersects(&clip) {
            self.draw_header(c);
        }
        if self.clock.intersects(&clip) {
            self.draw_clock(c);
        }
        if self.stats.intersects(&clip) {
            self.draw_stats(c);
        }
        if self.text.intersects(&clip) {
            self.draw_text_panel(c);
        }
        if self.play.intersects(&clip) {
            self.draw_play(c, clip);
        }
        if self.anim.intersects(&clip) {
            self.draw_anim(c);
        }
        for m in &self.markers {
            if Scene::marker_rect(m).intersects(&clip) {
                let (x, y) = (m.x as f32 + 0.5, m.y as f32 + 0.5);
                c.fill_circle(x, y, 9.5, Color::rgba(255, 255, 255, 255));
                c.fill_circle(x, y, 7.0, Color(m.color));
            }
        }
    }

    fn label(
        &mut self,
        c: &mut Canvas<'_>,
        st: (&'static Font<'static>, f32, Color),
        at: (i32, i32),
        s: &str,
    ) -> f32 {
        let st = text_style(st.0, st.1, st.2);
        draw_text(c, &mut self.glyphs, &st, Point::new(at.0, at.1), s)
    }

    fn draw_header(&mut self, c: &mut Canvas<'_>) {
        let r = self.header;
        let w = self.label(
            c,
            (self.fonts.light, 38.0, INK),
            (r.x + 22, r.y + 52),
            "vibeOS",
        );
        self.label(
            c,
            (self.fonts.regular, 20.0, Color(ACCENT)),
            (r.x + 30 + w as i32, r.y + 50),
            "userspace graphics",
        );
        let sub = core::mem::take(&mut self.subtitle);
        self.label(
            c,
            (self.fonts.regular, 15.0, INK2),
            (r.x + 24, r.y + 86),
            &sub,
        );
        self.subtitle = sub;
        self.label(c, (self.fonts.regular, 13.0, INK2), (r.x + 24, r.y + 106), "framebuffer mapped from a Display VMO \u{b7} damage-only presents \u{b7} kernel-tracked hardware cursor");
    }

    fn draw_clock(&mut self, c: &mut Canvas<'_>) {
        let r = self.clock;
        let t = core::mem::take(&mut self.time_str);
        let d = core::mem::take(&mut self.date_str);
        let st = text_style(self.fonts.mono_bold, 40.0, INK);
        let tw = measure(&st, &t) as i32;
        draw_text(
            c,
            &mut self.glyphs,
            &st,
            Point::new(r.x + (r.w - tw) / 2, r.y + 62),
            &t,
        );
        let st = text_style(self.fonts.regular, 15.0, INK2);
        let dw = measure(&st, &d) as i32;
        draw_text(
            c,
            &mut self.glyphs,
            &st,
            Point::new(r.x + (r.w - dw) / 2, r.y + 94),
            &d,
        );
        self.time_str = t;
        self.date_str = d;
    }

    fn draw_stats(&mut self, c: &mut Canvas<'_>) {
        let r = self.stats;
        self.label(
            c,
            (self.fonts.regular, 17.0, INK),
            (r.x + 18, r.y + 32),
            "Performance",
        );
        let lines = core::mem::take(&mut self.stats_lines);
        for (i, l) in lines.iter().enumerate() {
            self.label(
                c,
                (self.fonts.mono, 13.0, INK2),
                (r.x + 18, r.y + 64 + i as i32 * 24),
                l,
            );
        }
        self.stats_lines = lines;
    }

    fn draw_text_panel(&mut self, c: &mut Canvas<'_>) {
        let r = self.text;
        self.label(
            c,
            (self.fonts.regular, 17.0, INK),
            (r.x + 18, r.y + 32),
            "Keyboard",
        );
        let area = self.text_area();
        let st = text_style(self.fonts.regular, 20.0, INK);
        let lh = 26;
        let maxw = area.w as f32;
        // Greedy wrap by characters; keep the last lines that fit.
        let mut lines: Vec<(usize, usize)> = Vec::new();
        let mut start = 0;
        let mut width = 0.0f32;
        let mut buf = [0u8; 4];
        for (i, ch) in self.typed.char_indices() {
            if ch == '\n' {
                lines.push((start, i));
                start = i + 1;
                width = 0.0;
                continue;
            }
            let cw = measure(&st, ch.encode_utf8(&mut buf));
            if width + cw > maxw && i > start {
                lines.push((start, i));
                start = i;
                width = 0.0;
            }
            width += cw;
        }
        lines.push((start, self.typed.len()));
        let fit = ((area.h / lh) as usize).max(1);
        let first = lines.len().saturating_sub(fit);
        let typed = core::mem::take(&mut self.typed);
        let mut caret = Point::new(area.x, area.y + 20);
        for (k, &(a, b)) in lines[first..].iter().enumerate() {
            let y = area.y + 20 + k as i32 * lh;
            let w = draw_text(
                c,
                &mut self.glyphs,
                &st,
                Point::new(area.x, y),
                &typed[a..b],
            );
            caret = Point::new(area.x + w as i32 + 2, y);
        }
        self.typed = typed;
        c.fill_rect(Rect::new(caret.x, caret.y - 18, 2, 23), Color(ACCENT));
        self.label(
            c,
            (self.fonts.regular, 12.5, INK2),
            (r.x + 18, r.bottom() - 14),
            "type to echo \u{b7} Backspace \u{b7} Esc clears \u{b7} Tab pauses animation",
        );
    }

    fn draw_play(&mut self, c: &mut Canvas<'_>, clip: Rect) {
        let r = self.play;
        self.label(
            c,
            (self.fonts.regular, 17.0, INK),
            (r.x + 20, r.y + 32),
            "Pointer",
        );
        self.label(c, (self.fonts.regular, 13.0, INK2), (r.x + 20, r.y + 52), "hover a tile to highlight it \u{b7} click anywhere to drop a marker (left / right / middle)");
        for i in 0..(COLS * ROWS) as usize {
            let t = self.tile_rect(i);
            if !t.intersects(&clip) {
                continue;
            }
            let col = if self.hover == Some(i) { ACCENT } else { TILE };
            c.fill_rounded_rect(t, 8.0, Color(col));
        }
    }

    fn draw_anim(&mut self, c: &mut Canvas<'_>) {
        let label = if self.anim_running {
            "Animation \u{b7} running at display pace (Tab pauses)"
        } else {
            "Animation \u{b7} paused (Tab resumes)"
        };
        let r = self.anim;
        self.label(
            c,
            (self.fonts.regular, 15.0, INK),
            (r.x + 20, r.y + 30),
            label,
        );
        c.fill_rounded_rect(self.track, Radii::all(17.0), Color(TRACK));
        let cy = (self.track.y + self.track.h / 2) as f32 + 0.5;
        let cx = self.ball_x as f32 + 0.5;
        c.fill_circle(cx, cy, BALL_R as f32 + 5.0, Color::rgba(255, 159, 28, 60));
        c.fill_circle(cx, cy, BALL_R as f32, Color(BALL));
    }
}

/// The hardware cursor: a classic arrow (white, black outline, soft shadow), hotspot (1, 1).
pub fn cursor_image() -> Box<[u32]> {
    let n = vibe_rt::display::CURSOR_SIZE as i32;
    let mut s = Surface::new(n, n);
    {
        let mut c = s.canvas();
        let mut p = Path::new();
        p.move_to(1.0, 1.0)
            .line_to(1.0, 22.0)
            .line_to(6.0, 17.0)
            .line_to(9.5, 25.0)
            .line_to(13.0, 23.5)
            .line_to(9.5, 16.0)
            .line_to(16.5, 16.0)
            .close();
        let mut ras = Rasterizer::new();
        ras.fill_path(
            &mut c,
            &p,
            &Transform::translate(1.0, 1.5),
            Color::rgba(0, 0, 0, 70),
        );
        ras.fill_path(&mut c, &p, &Transform::IDENTITY, Color::WHITE);
        ras.stroke_path(&mut c, &p, &Transform::IDENTITY, 1.3, Color::BLACK);
    }
    s.pixels().to_vec().into_boxed_slice()
}
