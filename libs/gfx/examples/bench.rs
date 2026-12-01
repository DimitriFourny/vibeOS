//! Throughput benchmarks for the hot paths.
//!
//! `cargo run -p vibe-gfx --example bench --release`

use std::hint::black_box;
use std::time::{Duration, Instant};

use vibe_gfx::*;

static LATO: &[u8] = include_bytes!("../../../assets/fonts/Lato-Regular.ttf");

/// Runs `f` repeatedly for ~0.3 s and prints ns/op plus MPix/s (if `pixels > 0`).
fn bench(name: &str, pixels: u64, mut f: impl FnMut()) -> Duration {
    for _ in 0..3 {
        f();
    }
    let start = Instant::now();
    let mut iters = 0u64;
    while start.elapsed() < Duration::from_millis(300) {
        f();
        iters += 1;
    }
    let per = start.elapsed() / iters as u32;
    let ns = per.as_nanos() as f64;
    if pixels > 0 {
        let mpix = pixels as f64 / ns * 1e3;
        println!("{name:<46} {:>12.1} us/op {:>10.0} MPix/s", ns / 1e3, mpix);
    } else {
        println!("{name:<46} {:>12.1} us/op", ns / 1e3);
    }
    per
}

fn window_surface(w: i32, h: i32) -> Surface<'static> {
    // Opaque body with rounded (transparent) corners and a translucent title bar band.
    let mut s = Surface::new(w, h);
    let mut c = s.canvas();
    c.fill_rounded_rect(Rect::new(0, 0, w, h), 10.0, Color::hex(0xF8F8FA));
    c.fill_rect(Rect::new(0, 0, w, 36), Color::rgba(230, 230, 240, 230));
    s
}

fn main() {
    const W: i32 = 1920;
    const H: i32 = 1080;
    let full = (W * H) as u64;
    let mut screen = Surface::new(W, H);
    println!("vibe-gfx bench — {W}x{H} target, single thread\n");

    println!("-- fills --");
    bench("clear (opaque fill) 1920x1080", full, || screen.canvas().clear(black_box(Color::hex(0x334455))));
    bench("fill_rect opaque 1920x1080", full, || {
        screen.canvas().fill_rect(Rect::new(0, 0, W, H), black_box(Color::hex(0x112233)))
    });
    bench("fill_rect alpha (src-over) 1920x1080", full, || {
        screen.canvas().fill_rect(Rect::new(0, 0, W, H), black_box(Color::rgba(255, 0, 0, 100)))
    });

    println!("-- blits --");
    let mut src = Surface::new(W, H);
    let sb = src.bounds();
    src.canvas().fill_gradient_angle(sb, 30.0, &[
        GradientStop::new(0.0, Color::hex(0x203040)),
        GradientStop::new(1.0, Color::hex(0xA06080)),
    ]);
    bench("blit copy 1920x1080", full, || {
        screen.canvas().blit(&src.view(), src.bounds(), Point::ZERO, BlitMode::Copy)
    });
    bench("blit src-over, opaque source 1920x1080", full, || {
        screen.canvas().blit(&src.view(), src.bounds(), Point::ZERO, BlitMode::Over)
    });
    let mut translucent = Surface::new(W, H);
    translucent.canvas().fill_rect(Rect::new(0, 0, W, H), Color::rgba(40, 80, 160, 128));
    bench("blit src-over, 50% alpha source 1920x1080", full, || {
        screen.canvas().blit(&translucent.view(), translucent.bounds(), Point::ZERO, BlitMode::Over)
    });
    let win = window_surface(1200, 800);
    let wpx = (1200 * 800) as u64;
    bench("blit src-over, window 1200x800 (rounded)", wpx, || {
        screen.canvas().blit(&win.view(), win.bounds(), Point::new(100, 100), BlitMode::Over)
    });
    bench("blit opacity 200, window 1200x800", wpx, || {
        screen.canvas().blit(&win.view(), win.bounds(), Point::new(100, 100), BlitMode::Opacity(200))
    });
    bench("blit_scaled bilinear 1920x1080 -> 1280x720", 1280 * 720, || {
        screen.canvas().blit_scaled(&src.view(), src.bounds(), Rect::new(0, 0, 1280, 720), Filter::Bilinear)
    });
    bench("blit_scaled bilinear 960x540 -> 1920x1080", full, || {
        screen.canvas().blit_scaled(&src.view(), Rect::new(0, 0, 960, 540), Rect::new(0, 0, W, H), Filter::Bilinear)
    });
    bench("blit_scaled nearest 960x540 -> 1920x1080", full, || {
        screen.canvas().blit_scaled(&src.view(), Rect::new(0, 0, 960, 540), Rect::new(0, 0, W, H), Filter::Nearest)
    });

    println!("-- shapes --");
    bench("fill_rounded_rect 400x300 r=12 opaque", 400 * 300, || {
        screen.canvas().fill_rounded_rect(Rect::new(50, 50, 400, 300), 12.0, black_box(Color::hex(0xFAFAFA)))
    });
    bench("fill_rounded_rect 400x300 r=12 alpha", 400 * 300, || {
        screen.canvas().fill_rounded_rect(Rect::new(50, 50, 400, 300), 12.0, black_box(Color::rgba(0, 0, 0, 90)))
    });
    bench("stroke_rounded_rect 400x300 r=12 w=1.5", 0, || {
        screen.canvas().stroke_rounded_rect(Rect::new(50, 50, 400, 300), 12.0, 1.5, black_box(Color::BLACK))
    });
    bench("fill_circle r=40", 0, || screen.canvas().fill_circle(200.5, 200.5, 40.0, black_box(Color::WHITE)));
    bench("draw_line 300px w=2", 0, || {
        screen.canvas().draw_line(PointF::new(10.0, 10.0), PointF::new(290.0, 120.0), 2.0, black_box(Color::BLACK))
    });
    bench("fill_gradient vertical 1920x1080", full, || {
        let g = [GradientStop::new(0.0, Color::hex(0x112244)), GradientStop::new(1.0, Color::hex(0x442211))];
        screen.canvas().fill_gradient(Rect::new(0, 0, W, H), &LinearGradient::vertical(Rect::new(0, 0, W, H), &g))
    });
    bench("fill_gradient 30deg 1920x1080", full, || {
        let g = [GradientStop::new(0.0, Color::hex(0x112244)), GradientStop::new(1.0, Color::hex(0x442211))];
        screen.canvas().fill_gradient_angle(Rect::new(0, 0, W, H), 30.0, &g)
    });
    let mut raster = Rasterizer::new();
    let mut icon = Path::new();
    icon.circle(12.0, 12.0, 9.0).rounded_rect(5.0, 5.0, 14.0, 14.0, 3.0);
    let xf = Transform::scale(2.0, 2.0).then(&Transform::translate(100.0, 100.0));
    bench("fill_path icon 48x48 (circle + rrect)", 0, || {
        raster.fill_path(&mut screen.canvas(), black_box(&icon), &xf, Color::BLACK)
    });
    bench("stroke_path icon 48x48 w=2", 0, || {
        raster.stroke_path(&mut screen.canvas(), black_box(&icon), &xf, 2.0, Color::BLACK)
    });

    println!("-- shadows --");
    bench("ShadowMask::new r=12 blur=32 (cold)", 0, || {
        black_box(ShadowMask::new(black_box(12.0), 32));
    });
    let sm = ShadowMask::new(12.0, 32);
    let sw = ((1200 + 64) * (800 + 64)) as u64;
    bench("draw_shadow cached, 1200x800 window", sw, || {
        screen.canvas().draw_shadow(&sm, Rect::new(100, 110, 1200, 800), Color::rgba(0, 0, 0, 100))
    });
    bench("draw_shadow_occluded, 1200x800 window", sw, || {
        let r = Rect::new(100, 110, 1200, 800);
        screen.canvas().draw_shadow_occluded(&sm, r, Color::rgba(0, 0, 0, 100), r.translate(0, -10).inset(12, 12))
    });
    let mut sc = ShadowCache::new(4);
    bench("ShadowCache::get hit", 0, || {
        black_box(sc.get(12.0, 32));
    });

    println!("-- text --");
    let font = Font::from_bytes(LATO).unwrap();
    let glyphs: Vec<GlyphId> = ('!'..='~').filter_map(|c| font.glyph_index(c)).collect();
    let n = glyphs.len() as u32;
    let mut i = 0usize;
    let d = bench("glyph rasterize cold, 14px (per glyph)", 0, || {
        let g = glyphs[i % glyphs.len()];
        i += 1;
        black_box(font.rasterize(g, 14.0, 0.25));
    });
    println!("{:<46} {:>12.0} glyphs/s", "  => cold glyph rate", 1e9 / d.as_nanos() as f64);
    let _ = n;
    let mut cache = GlyphCache::new(256 * 1024);
    let style = TextStyle::new(&font, 14.0, Color::hex(0x202020));
    let line = "The quick brown fox jumps over the lazy dog. 0123456789 (Hamburgefonstiv)";
    let chars = line.chars().count() as f64;
    let d = bench("draw_text cached, 14px, 74-char line", 0, || {
        draw_text(&mut screen.canvas(), &mut cache, &style, Point::new(20, 300), black_box(line));
    });
    println!("{:<46} {:>12.0} glyphs/s", "  => cached text rate", chars * 1e9 / d.as_nanos() as f64);
    let d = bench("measure, 74-char line", 0, || {
        black_box(measure(&style, black_box(line)));
    });
    println!("{:<46} {:>12.0} chars/s", "  => measure rate", chars * 1e9 / d.as_nanos() as f64);
    println!("  cache: {:?}", cache.stats());

    println!("-- full frame composite 1920x1080 --");
    // Wallpaper (opaque copy), three windows with cached shadows (src-over), a translucent
    // dock and a panel: what the compositor does for a full-screen redraw.
    let wallpaper = src;
    let wins = [window_surface(1100, 760), window_surface(900, 600), window_surface(700, 480)];
    let pos = [Point::new(80, 90), Point::new(700, 300), Point::new(300, 420)];
    let mut shadows = ShadowCache::new(4);
    shadows.get(10.0, 32);
    let d = bench("full frame: wallpaper + 3 windows + shadows", full, || {
        let mut c = screen.canvas();
        c.blit(&wallpaper.view(), wallpaper.bounds(), Point::ZERO, BlitMode::Copy);
        for (w, p) in wins.iter().zip(pos) {
            let r = Rect::new(p.x, p.y, w.width(), w.height());
            c.draw_shadow_occluded(shadows.get(10.0, 32), r.translate(0, 12), Color::rgba(0, 0, 0, 100), r.inset(10, 10));
            c.blit(&w.view(), w.bounds(), p, BlitMode::Over);
        }
        c.fill_rounded_rect(Rect::new(560, 990, 800, 80), 18.0, Color::rgba(255, 255, 255, 60));
        c.fill_rect(Rect::new(0, 0, W, 30), Color::rgba(16, 16, 28, 150));
    });
    println!("{:<46} {:>12.2} % of a 16.7 ms frame", "  => budget", d.as_secs_f64() * 1e3 / 16.67 * 100.0);
    let mut damage = Region::new();
    damage.add(Rect::new(700, 300, 900, 600));
    damage.add(Rect::new(10, 10, 200, 30));
    let d = bench("damage-limited: 2 rects (moved window)", 0, || {
        let mut c = screen.canvas();
        for r in damage.iter() {
            c.set_clip(*r);
            c.blit(&wallpaper.view(), wallpaper.bounds(), Point::ZERO, BlitMode::Copy);
            for (w, p) in wins.iter().zip(pos) {
                let rr = Rect::new(p.x, p.y, w.width(), w.height());
                c.draw_shadow_occluded(shadows.get(10.0, 32), rr.translate(0, 12), Color::rgba(0, 0, 0, 100), rr.inset(10, 10));
                c.blit(&w.view(), w.bounds(), p, BlitMode::Over);
            }
        }
    });
    println!("{:<46} {:>12.2} % of a 16.7 ms frame", "  => budget", d.as_secs_f64() * 1e3 / 16.67 * 100.0);
}
