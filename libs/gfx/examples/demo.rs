//! Renders a mock vibeOS desktop frame (1280×800) to a PNG.
//!
//! `cargo run -p vibe-gfx --example demo --release -- out.png [crops-dir]`
//!
//! With `crops-dir`, 3× nearest-neighbour zooms of text areas are written there too, for
//! close inspection of glyph quality.

#[path = "common/icons.rs"]
mod icons;
#[path = "common/png.rs"]
mod png;

use vibe_gfx::*;

const W: i32 = 1280;
const H: i32 = 800;

static LATO: &[u8] = include_bytes!("../../../assets/fonts/Lato-Regular.ttf");
static LATO_LIGHT: &[u8] = include_bytes!("../../../assets/fonts/Lato-Light.ttf");
static MONO: &[u8] = include_bytes!("../../../assets/fonts/SourceCodePro-Regular.ttf");
static MONO_BOLD: &[u8] = include_bytes!("../../../assets/fonts/SourceCodePro-Bold.ttf");

struct Ctx<'f> {
    lato: &'f Font<'f>,
    light: &'f Font<'f>,
    mono: &'f Font<'f>,
    bold: &'f Font<'f>,
    glyphs: GlyphCache,
    raster: Rasterizer,
    shadows: ShadowCache,
}

impl Ctx<'_> {
    #[allow(clippy::too_many_arguments)]
    fn text(&mut self, c: &mut Canvas<'_>, font: &Font<'_>, size: f32, x: i32, y: i32, s: &str, color: Color) -> f32 {
        let st = TextStyle::new(font, size, color);
        draw_text(c, &mut self.glyphs, &st, Point::new(x, y), s)
    }

    fn icon(&mut self, c: &mut Canvas<'_>, icon: &[icons::Paint], x: f32, y: f32, size: f32, color: Color) {
        icons::draw(c, &mut self.raster, icon, x, y, size, color);
    }
}

const ACCENT: Color = Color::hex(0x5B6CF9);

fn wallpaper(c: &mut Canvas<'_>, ctx: &mut Ctx<'_>) {
    let full = Rect::new(0, 0, W, H);
    c.fill_gradient_angle(
        full,
        35.0,
        &[
            GradientStop::new(0.0, Color::hex(0x1B1F4B)),
            GradientStop::new(0.45, Color::hex(0x3B2C6E)),
            GradientStop::new(0.75, Color::hex(0x7A3E7E)),
            GradientStop::new(1.0, Color::hex(0xD9736B)),
        ],
    );
    // Soft glows: a fully rounded blurred shadow is a soft disc.
    for &(x, y, r, col) in &[
        (980, 160, 150, Color::rgba(255, 170, 120, 70)),
        (180, 640, 190, Color::rgba(80, 200, 255, 50)),
        (620, 420, 120, Color::rgba(255, 255, 255, 25)),
    ] {
        let m = ShadowMask::new(r as f32, 90);
        c.draw_shadow(&m, Rect::new(x - r, y - r, 2 * r, 2 * r), col);
    }
    // Faint wave lines.
    let mut p = Path::new();
    for k in 0..6 {
        let y0 = 520.0 + k as f32 * 22.0;
        p.move_to(0.0, y0);
        p.cubic_to(320.0, y0 - 120.0, 760.0, y0 + 140.0, 1280.0, y0 - 40.0);
    }
    ctx.raster.stroke_path(c, &p, &Transform::IDENTITY, 1.2, Color::rgba(255, 255, 255, 22));
}

fn top_bar(c: &mut Canvas<'_>, ctx: &mut Ctx<'_>) {
    c.fill_rect(Rect::new(0, 0, W, 30), Color::rgba(16, 16, 28, 150));
    c.hline(0, 30, W, Color::rgba(255, 255, 255, 30));
    let lato = ctx.lato;
    let white = Color::rgba(255, 255, 255, 240);
    ctx.icon(c, &icons::star(), 14.0, 7.0, 16.0, Color::hex(0xFFD36E));
    let mut x = 38;
    x += ctx.text(c, lato, 14.0, x, 20, "vibeOS", white) as i32 + 22;
    for item in ["File", "Edit", "View", "Window", "Help"] {
        x += ctx.text(c, lato, 13.0, x, 20, item, Color::rgba(255, 255, 255, 210)) as i32 + 18;
    }
    let clock = "Mon 30 Nov  18:42";
    let st = TextStyle::new(lato, 13.0, white);
    let w = measure(&st, clock);
    ctx.text(c, lato, 13.0, W - 16 - w as i32, 20, clock, white);
    let ix = (W - 16 - w as i32 - 96) as f32;
    ctx.icon(c, &icons::magnifier(), ix, 7.0, 16.0, white);
    ctx.icon(c, &icons::wifi(), ix + 30.0, 6.0, 17.0, white);
    ctx.icon(c, &icons::battery(), ix + 60.0, 6.0, 18.0, white);
}

/// Window chrome into its own surface: rounded body, title bar, traffic lights, title.
fn window_frame(ctx: &mut Ctx<'_>, w: i32, h: i32, title: &str, dark: bool) -> Surface<'static> {
    let mut s = Surface::new(w, h);
    let mut c = s.canvas();
    let r = 11.0;
    let (body, bar, border, title_col) = if dark {
        (Color::hex(0x1C1D24), Color::hex(0x2A2B35), Color::rgba(255, 255, 255, 28), Color::hex(0xD8D9E0))
    } else {
        (Color::hex(0xFBFBFD), Color::hex(0xECECF2), Color::rgba(0, 0, 0, 40), Color::hex(0x3A3B44))
    };
    c.fill_rounded_rect(Rect::new(0, 0, w, h), r, body);
    c.fill_rounded_rect(Rect::new(0, 0, w, 38), Radii::top(r), bar);
    c.hline(0, 38, w, if dark { Color::hex(0x121318) } else { Color::hex(0xD9D9E0) });
    c.stroke_rounded_rect(Rect::new(0, 0, w, h), r, 1.0, border);
    for (i, col) in [0xFF5F57u32, 0xFEBC2E, 0x28C840].iter().enumerate() {
        let cx = 22.0 + i as f32 * 20.0;
        c.fill_circle(cx, 19.0, 6.5, Color::hex(*col));
        c.stroke_circle(cx, 19.0, 6.0, 1.0, Color::rgba(0, 0, 0, 35));
    }
    let st = TextStyle::new(ctx.lato, 13.0, title_col);
    let tw = measure(&st, title);
    draw_text(&mut c, &mut ctx.glyphs, &st, Point::new((w - tw as i32) / 2, 24), title);
    s
}

fn notes_window(ctx: &mut Ctx<'_>) -> Surface<'static> {
    let (w, h) = (640, 520);
    let mut s = window_frame(ctx, w, h, "Welcome to vibeOS — Notes", false);
    let mut c = s.canvas();
    let (lato, light) = (ctx.lato, ctx.light);
    let ink = Color::hex(0x23242B);
    let soft = Color::hex(0x6B6D7A);
    // Toolbar icons.
    for (i, ic) in [icons::home(), icons::magnifier(), icons::heart(), icons::star(), icons::gear()].iter().enumerate() {
        let col = if i == 2 { Color::hex(0xE5484D) } else { Color::hex(0x5A5C68) };
        ctx.icon(&mut c, ic, w as f32 - 150.0 + i as f32 * 27.0, 8.0, 20.0, col);
    }
    let mut body = c.sub(Rect::new(24, 50, w - 48, h - 60));
    let mut y = 34;
    ctx.text(&mut body, lato, 28.0, 0, y, "Typography & Shapes", ink);
    y += 22;
    ctx.text(&mut body, light, 15.0, 0, y, "Lato Light 15 — a calm, light weight for secondary text.", soft);
    y += 26;
    let para = "The quick brown fox jumps over the lazy dog. Pack my box with 5 dozen jugs!";
    for size in [16.0f32, 14.0, 13.0, 12.0] {
        let label = format!("{size:.0}px");
        ctx.text(&mut body, lato, 11.0, 0, y, &label, Color::hex(0x9A9CA8));
        ctx.text(&mut body, lato, size, 40, y, para, ink);
        y += (size * 1.6) as i32;
    }
    y += 6;
    ctx.text(&mut body, lato, 22.0, 0, y, "a e g @ & 8 % é ü ñ Ç ß Å ø ¿ 1/2 “quotes” —", ink);
    y += 30;
    ctx.text(&mut body, light, 22.0, 0, y, "AVATAR Wave Typo kerning: To Ta Yo LT", ink);
    y += 28;
    let st = TextStyle::new(lato, 14.0, soft);
    let long = "This sentence is far too long for its box and gets elided with an ellipsis at the end";
    body.stroke_rounded_rect(Rect::new(0, y - 17, 360, 26), 6.0, 1.0, Color::hex(0xC9CAD3));
    draw_text_elided(&mut body, &mut ctx.glyphs, &st, Point::new(10, y), long, 340.0);
    ctx.text(&mut body, lato, 14.0, 372, y, "no glyph: \u{4E2D}\u{6587}", soft);
    y += 28;

    // Controls row.
    let bx = 0;
    body.fill_rounded_rect(Rect::new(bx, y, 96, 32), 8.0, Color::WHITE);
    body.stroke_rounded_rect(Rect::new(bx, y, 96, 32), 8.0, 1.0, Color::hex(0xC9CAD3));
    let st = TextStyle::new(lato, 14.0, ink);
    let tw = measure(&st, "Cancel");
    draw_text(&mut body, &mut ctx.glyphs, &st, Point::new(bx + (96 - tw as i32) / 2, y + 21), "Cancel");
    let bx = 108;
    let mut btn = Surface::new(96, 32);
    {
        let mut bc = btn.canvas();
        bc.fill_rounded_rect(Rect::new(0, 0, 96, 32), 8.0, Color::WHITE);
        let g = [GradientStop::new(0.0, Color::hex(0x7080FF)), GradientStop::new(1.0, Color::hex(0x4F5DEB))];
        let mut gs = Surface::new(96, 32);
        gs.canvas().fill_gradient(Rect::new(0, 0, 96, 32), &LinearGradient::vertical(Rect::new(0, 0, 96, 32), &g));
        // Multiply: keep gradient where the rounded mask is.
        for (d, m) in btn.pixels_mut().iter_mut().zip(gs.pixels()) {
            *d = mul_alpha(*m, *d >> 24);
        }
    }
    body.blit(&btn.view(), btn.bounds(), Point::new(bx, y), BlitMode::Over);
    let st = TextStyle::new(lato, 14.0, Color::WHITE);
    let tw = measure(&st, "Save");
    draw_text(&mut body, &mut ctx.glyphs, &st, Point::new(bx + (96 - tw as i32) / 2, y + 21), "Save");
    // Checkbox.
    let cx = 224;
    body.fill_rounded_rect(Rect::new(cx, y + 7, 18, 18), 4.0, ACCENT);
    ctx.icon(&mut body, &icons::check(), cx as f32 + 1.0, (y + 8) as f32, 16.0, Color::WHITE);
    ctx.text(&mut body, lato, 14.0, cx + 26, y + 21, "Enabled", ink);
    // Toggle.
    let tx = 330;
    body.fill_rounded_rect(Rect::new(tx, y + 5, 40, 22), 11.0, Color::hex(0x34C759));
    body.fill_circle(tx as f32 + 29.0, y as f32 + 16.0, 9.0, Color::WHITE);
    // Slider.
    let sx = 392;
    body.fill_rounded_rect(Rect::new(sx, y + 14, 200, 4), 2.0, Color::hex(0xD5D6DE));
    body.fill_rounded_rect(Rect::new(sx, y + 14, 130, 4), 2.0, ACCENT);
    body.fill_circle(sx as f32 + 130.0, y as f32 + 16.0, 9.0, Color::WHITE);
    body.stroke_circle(sx as f32 + 130.0, y as f32 + 16.0, 9.0, 1.0, Color::rgba(0, 0, 0, 50));
    y += 50;

    // Shapes row: circles, ellipses, AA lines, a scaled thumbnail.
    for i in 0..16 {
        let a = i as f32 * std::f32::consts::TAU / 16.0;
        let (cx, cy) = (30.0, (y + 25) as f32);
        let (sn, cs) = a.sin_cos();
        body.draw_line(
            PointF::new(cx + 7.0 * cs, cy + 7.0 * sn),
            PointF::new(cx + 25.0 * cs, cy + 25.0 * sn),
            0.75 + (i % 4) as f32 * 0.5,
            Color::hex(0x5A5C68),
        );
    }
    body.fill_ellipse(150.0, (y + 22) as f32, 34.0, 18.0, Color::rgba(91, 108, 249, 200));
    body.fill_circle(178.0, (y + 32) as f32, 18.0, Color::rgba(229, 72, 77, 170));
    body.stroke_circle(226.0, (y + 24) as f32, 17.0, 3.0, Color::hex(0x34C759));
    body.stroke_ellipse(286.0, (y + 24) as f32, 28.0, 14.0, 1.5, Color::hex(0xFEBC2E));
    let r = Rect::new(330, y, 90, 50);
    body.fill_rounded_rect(r, Radii { tl: 0.0, tr: 18.0, br: 4.0, bl: 18.0 }, Color::hex(0xF1E9FF));
    body.stroke_rounded_rect(r, Radii { tl: 0.0, tr: 18.0, br: 4.0, bl: 18.0 }, 2.0, Color::hex(0x9B7BFF));
    y += 70;
    // A small chart: filled area + stroked polyline + dots (paths, non-zero fill, round joins).
    let (cx0, cy0, cw, ch) = (0.0f32, y as f32, 510.0f32, 60.0f32);
    for k in 0..4 {
        body.hline(0, y + k * 20, cw as i32, Color::hex(0xEDEEF3));
    }
    let vals = [0.2f32, 0.35, 0.3, 0.55, 0.5, 0.72, 0.6, 0.8, 0.68, 0.9, 0.78, 0.95];
    let pt = |i: usize| (cx0 + i as f32 * cw / (vals.len() - 1) as f32, cy0 + ch * (1.0 - vals[i]));
    let mut line = Path::new();
    let mut area = Path::new();
    area.move_to(cx0, cy0 + ch);
    for i in 0..vals.len() {
        let (px, py) = pt(i);
        if i == 0 { line.move_to(px, py); } else { line.line_to(px, py); }
        area.line_to(px, py);
    }
    area.line_to(cx0 + cw, cy0 + ch).close();
    body.fill_path(&area, Color::rgba(91, 108, 249, 40));
    ctx.raster.stroke_path(&mut body, &line, &Transform::IDENTITY, 2.0, ACCENT);
    for i in 0..vals.len() {
        let (px, py) = pt(i);
        body.fill_circle(px, py, 3.5, Color::WHITE);
        body.stroke_circle(px, py, 3.0, 1.5, ACCENT);
    }
    s
}

fn terminal_window(ctx: &mut Ctx<'_>) -> Surface<'static> {
    let (w, h) = (560, 340);
    let mut s = window_frame(ctx, w, h, "Terminal — zsh — 80×24", true);
    let mut c = s.canvas();
    let mut t = c.sub(Rect::new(14, 46, w - 28, h - 54));
    let (mono, bold) = (ctx.mono, ctx.bold);
    let lm = mono.line_metrics(13.0);
    let lh = (lm.line_height() + 0.5) as i32;
    let green = Color::hex(0x7EE787);
    let blue = Color::hex(0x79C0FF);
    let fg = Color::hex(0xD6D8E0);
    let dim = Color::hex(0x8B8FA3);
    let yellow = Color::hex(0xF2CC60);
    let mut y = lm.baseline();
    let prompt = |ctx: &mut Ctx<'_>, t: &mut Canvas<'_>, y: i32, cmd: &str| {
        let mut x = 0.0;
        x += ctx.text(t, bold, 13.0, 0, y, "df0@vibe", green);
        x += ctx.text(t, mono, 13.0, x as i32, y, ":", fg);
        x += ctx.text(t, bold, 13.0, x as i32, y, "~/vibeOS", blue);
        x += ctx.text(t, mono, 13.0, x as i32, y, "$ ", fg);
        ctx.text(t, mono, 13.0, x as i32, y, cmd, fg);
    };
    prompt(ctx, &mut t, y, "cargo test -p vibe-gfx");
    y += lh;
    let lines: &[(&str, Color)] = &[
        ("   Compiling vibe-gfx v0.1.0 (libs/gfx)", fg),
        ("    Finished `test` profile [optimized] in 2.31s", fg),
        ("running 42 tests", fg),
        ("test font::parse_all_fonts ... ok", green),
        ("test path::known_areas ... ok", green),
        ("test result: ok. 42 passed; 0 failed", green),
    ];
    for (l, col) in lines {
        ctx.text(&mut t, mono, 13.0, 0, y, l, *col);
        y += lh;
    }
    prompt(ctx, &mut t, y, "ls -la assets/fonts");
    y += lh;
    for (perm, size, name) in [
        ("-rw-r--r--", " 94668", "Lato-Light.ttf"),
        ("-rw-r--r--", " 96184", "Lato-Regular.ttf"),
        ("-rw-r--r--", "138268", "SourceCodePro-Bold.ttf"),
        ("-rw-r--r--", "138680", "SourceCodePro-Regular.ttf"),
    ] {
        let mut x = ctx.text(&mut t, mono, 13.0, 0, y, perm, dim);
        x += ctx.text(&mut t, mono, 13.0, x as i32, y, &format!("  df0 staff {size} Nov 30 18:17 "), fg);
        ctx.text(&mut t, mono, 13.0, x as i32, y, name, yellow);
        y += lh;
    }
    ctx.text(&mut t, mono, 13.0, 0, y, "{}[]()<>=!&|~^%$#@ 0O1lI 'a' \"g\" -> => ==", fg);
    y += lh;
    prompt(ctx, &mut t, y, "");
    // Block cursor.
    let cw = mono.advance(mono.glyph_index('m').unwrap_or(0)) as f32 * mono.scale(13.0);
    let x = measure(&TextStyle::new(mono, 13.0, fg), "df0@vibe:~/vibeOS$ ");
    t.fill_rect(Rect::new(x as i32, y - lm.baseline() + 1, cw as i32 + 1, lh - 2), Color::rgba(214, 216, 224, 200));
    s
}

fn notification(ctx: &mut Ctx<'_>) -> Surface<'static> {
    let (w, h) = (300, 72);
    let mut s = Surface::new(w, h);
    let mut c = s.canvas();
    c.fill_rounded_rect(Rect::new(0, 0, w, h), 14.0, Color::rgba(250, 250, 253, 235));
    c.stroke_rounded_rect(Rect::new(0, 0, w, h), 14.0, 1.0, Color::rgba(0, 0, 0, 30));
    c.fill_rounded_rect(Rect::new(14, 16, 40, 40), 10.0, ACCENT);
    ctx.icon(&mut c, &icons::music(), 22.0, 24.0, 24.0, Color::WHITE);
    let lato = ctx.lato;
    ctx.text(&mut c, lato, 14.0, 66, 32, "Now playing", Color::hex(0x23242B));
    let st = TextStyle::new(lato, 13.0, Color::hex(0x6B6D7A));
    draw_text_elided(&mut c, &mut ctx.glyphs, &st, Point::new(66, 52), "Daft Punk — Something About Us (Live at the Pyramid)", 220.0);
    s
}

fn dock(c: &mut Canvas<'_>, ctx: &mut Ctx<'_>) {
    let apps: Vec<(Vec<icons::Paint>, u32, u32)> = vec![
        (icons::folder(), 0x4FA3FF, 0x2D6FE0),
        (icons::terminal(), 0x3A3D4A, 0x1C1D24),
        (icons::globe(), 0x4CD7C1, 0x1E9C8A),
        (icons::music(), 0xFF6B8B, 0xE0335A),
        (icons::calendar(), 0xFFFFFF, 0xE8E8EE),
        (icons::gear(), 0xA0A4B8, 0x6B6F84),
        (icons::trash(), 0xD9DBE6, 0xB3B6C6),
    ];
    let n = apps.len() as i32;
    let (isz, gap) = (52, 14);
    let dw = n * isz + (n + 1) * gap;
    let dr = Rect::new((W - dw) / 2, H - isz - 2 * gap - 6, dw, isz + 2 * gap);
    let m = ctx.shadows.get(18.0, 20);
    c.draw_shadow(m, dr.translate(0, 6), Color::rgba(0, 0, 0, 70));
    c.fill_rounded_rect(dr, 18.0, Color::rgba(255, 255, 255, 60));
    c.stroke_rounded_rect(dr, 18.0, 1.0, Color::rgba(255, 255, 255, 90));
    for (i, (icon, top, bottom)) in apps.iter().enumerate() {
        let x = dr.x + gap + i as i32 * (isz + gap);
        let y = dr.y + gap;
        let r = Rect::new(x, y, isz, isz);
        let sm = ctx.shadows.get(12.0, 6);
        c.draw_shadow(sm, r.translate(0, 3), Color::rgba(0, 0, 0, 60));
        let mut tile = Surface::new(isz, isz);
        {
            let mut tc = tile.canvas();
            let g = [GradientStop::new(0.0, Color::hex(*top)), GradientStop::new(1.0, Color::hex(*bottom))];
            tc.fill_gradient(Rect::new(0, 0, isz, isz), &LinearGradient::vertical(Rect::new(0, 0, isz, isz), &g));
            let mut mask = Surface::new(isz, isz);
            mask.canvas().fill_rounded_rect(Rect::new(0, 0, isz, isz), 12.0, Color::WHITE);
            for (d, m) in tile.pixels_mut().iter_mut().zip(mask.pixels()) {
                *d = mul_alpha(*d, *m >> 24);
            }
        }
        c.blit(&tile.view(), tile.bounds(), Point::new(x, y), BlitMode::Over);
        let fg = if *top == 0xFFFFFF || *top == 0xD9DBE6 { Color::hex(0x3A3D4A) } else { Color::WHITE };
        let fg = if i == 4 { Color::hex(0xE5484D) } else { fg };
        ctx.icon(c, icon, (x + 12) as f32, (y + 12) as f32, 28.0, fg);
        if i < 3 {
            c.fill_circle((x + isz / 2) as f32, (dr.bottom() - 6) as f32, 2.2, Color::rgba(255, 255, 255, 220));
        }
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let out = args.next().unwrap_or_else(|| "target/gfx-demo.png".into());
    let crops = args.next();

    let lato = Font::from_bytes(LATO).expect("Lato");
    let light = Font::from_bytes(LATO_LIGHT).expect("Lato Light");
    let mono = Font::from_bytes(MONO).expect("SCP");
    let bold = Font::from_bytes(MONO_BOLD).expect("SCP Bold");
    let mut ctx = Ctx {
        lato: &lato,
        light: &light,
        mono: &mono,
        bold: &bold,
        glyphs: GlyphCache::new(512 * 1024),
        raster: Rasterizer::new(),
        shadows: ShadowCache::new(8),
    };

    let t0 = std::time::Instant::now();
    let mut screen = Surface::new(W, H);
    let notes = notes_window(&mut ctx);
    let term = terminal_window(&mut ctx);
    let toast = notification(&mut ctx);
    {
        let mut c = screen.canvas();
        wallpaper(&mut c, &mut ctx);
        top_bar(&mut c, &mut ctx);
        // Windows: shadow + content, back to front.
        for (surf, at) in [(&notes, Point::new(90, 64)), (&term, Point::new(650, 330))] {
            let r = Rect::new(at.x, at.y, surf.width(), surf.height());
            let m = ctx.shadows.get(11.0, 34);
            // The window covers its own interior, so the shadow can skip it.
            c.draw_shadow_occluded(m, r.translate(0, 14), Color::rgba(0, 0, 0, 110), r.inset(11, 11));
            let m = ctx.shadows.get(11.0, 3);
            c.draw_shadow(m, r.translate(0, 1), Color::rgba(0, 0, 0, 40));
            c.blit(&surf.view(), surf.bounds(), at, BlitMode::Over);
        }
        let at = Point::new(W - 316, 44);
        let r = Rect::new(at.x, at.y, toast.width(), toast.height());
        c.draw_shadow(ctx.shadows.get(14.0, 16), r.translate(0, 6), Color::rgba(0, 0, 0, 80));
        c.blit(&toast.view(), toast.bounds(), at, BlitMode::Opacity(245));
        // Thumbnail of the wallpaper (scaled blit, bilinear) in a little widget.
        let mut wp = Surface::new(W, H);
        wallpaper(&mut wp.canvas(), &mut ctx);
        let tr = Rect::new(W - 316, 132, 300, 188);
        c.draw_shadow(ctx.shadows.get(14.0, 16), tr.translate(0, 6), Color::rgba(0, 0, 0, 80));
        c.fill_rounded_rect(tr, 14.0, Color::rgba(250, 250, 253, 235));
        let inner = tr.inset(10, 10);
        c.blit_scaled(&wp.view(), wp.bounds(), Rect::new(inner.x, inner.y, inner.w, inner.h - 24), Filter::Bilinear);
        let st = TextStyle::new(&lato, 12.0, Color::hex(0x6B6D7A));
        draw_text(&mut c, &mut ctx.glyphs, &st, Point::new(inner.x + 2, inner.bottom() - 6), "Wallpaper · scaled thumbnail 1280×800 to 280×144");
        dock(&mut c, &mut ctx);
    }
    eprintln!("rendered in {:?}; glyph cache: {} glyphs, {} KiB, {:?}", t0.elapsed(), ctx.glyphs.len(), ctx.glyphs.used_bytes() / 1024, ctx.glyphs.stats());
    png::write_surface(&out, &screen).expect("write png");
    eprintln!("wrote {out}");

    if let Some(dir) = crops {
        std::fs::create_dir_all(&dir).ok();
        for (i, r) in [
            Rect::new(110, 225, 240, 50),
            Rect::new(110, 178, 240, 50),
            Rect::new(110, 262, 300, 40),
            Rect::new(660, 376, 260, 64),
            Rect::new(110, 150, 240, 30),
            Rect::new(0, 0, 330, 32),
            Rect::new(410, 720, 300, 70),
            Rect::new(560, 70, 170, 30),
            Rect::new(150, 251, 100, 14),
            Rect::new(150, 229, 100, 16),
            Rect::new(664, 388, 100, 18),
        ]
        .iter()
        .enumerate()
        {
            let z = (1000 / r.w).clamp(1, 10);
            let mut zs = Surface::new(r.w * z, r.h * z);
            let zb = zs.bounds();
            zs.canvas().blit_scaled(&screen.view(), *r, zb, Filter::Nearest);
            png::write_surface(format!("{dir}/crop{i}.png"), &zs).expect("crop");
        }
    }
}
