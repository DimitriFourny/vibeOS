//! Throughput and latency benchmarks of the terminal core.
//!
//! `cargo run -p vibe-term --example bench --release`

use std::fmt::Write as _;
use std::hint::black_box;
use std::time::{Duration, Instant};

use vibe_gfx::{GlyphCache, Surface};
use vibe_term::{Config, Key, Mods, Terminal};

/// Runs `f` repeatedly for ~0.4 s; returns the time per call.
fn time(mut f: impl FnMut()) -> Duration {
    for _ in 0..2 {
        f();
    }
    let start = Instant::now();
    let mut n = 0u32;
    while start.elapsed() < Duration::from_millis(400) {
        f();
        n += 1;
    }
    start.elapsed() / n
}

fn feed_bench(name: &str, data: &[u8], cols: u16, rows: u16) {
    let per = time(|| {
        let mut t = Terminal::new(cols, rows, Config::default());
        for c in data.chunks(64 * 1024) {
            t.feed(c);
        }
        black_box(t.cursor());
    });
    let mbs = data.len() as f64 / per.as_secs_f64() / 1e6;
    println!(
        "feed {name:<44} {:>8.1} MB/s  ({:.1} MB in {:.1} ms)",
        mbs,
        data.len() as f64 / 1e6,
        per.as_secs_f64() * 1e3
    );
}

const WORDS: [&str; 16] = [
    "lorem",
    "ipsum",
    "dolor",
    "sit",
    "amet",
    "consectetur",
    "adipiscing",
    "elit",
    "sed",
    "do",
    "eiusmod",
    "tempor",
    "incididunt",
    "ut",
    "labore",
    "magna",
];

fn plain_text(bytes: usize) -> Vec<u8> {
    let mut s = String::new();
    let mut i = 0usize;
    while s.len() < bytes {
        let n = 4 + i % 13;
        for k in 0..n {
            s += WORDS[(i * 7 + k * 3) % 16];
            s.push(' ');
        }
        s += "\n";
        i += 1;
    }
    s.into_bytes()
}

fn sgr_text(bytes: usize) -> Vec<u8> {
    let mut s = String::new();
    let mut i = 0usize;
    while s.len() < bytes {
        for k in 0..10 {
            let w = WORDS[(i + k) % 16];
            match (i + k) % 4 {
                0 => {
                    let _ = write!(s, "\x1b[1;3{}m{w}\x1b[0m ", k % 8);
                }
                1 => {
                    let _ = write!(s, "\x1b[38;5;{}m{w}\x1b[39m ", (i * 13 + k) % 256);
                }
                2 => {
                    let _ = write!(
                        s,
                        "\x1b[38;2;{};{};{}m{w}\x1b[0m ",
                        i % 256,
                        (k * 25) % 256,
                        200
                    );
                }
                _ => {
                    let _ = write!(s, "\x1b[4;48;5;{}m{w}\x1b[0m ", 16 + (i + k) % 200);
                }
            }
        }
        s += "\r\n";
        i += 1;
    }
    s.into_bytes()
}

/// Full-screen application frames: every row repositioned and redrawn with colours.
fn redraw_frames(bytes: usize, cols: usize, rows: usize) -> Vec<u8> {
    let mut s = String::new();
    let mut f = 0usize;
    while s.len() < bytes {
        s += "\x1b[?2026h\x1b[H";
        for r in 1..=rows {
            let _ = write!(s, "\x1b[{r};1H\x1b[3{}m", (r + f) % 8);
            let mut line = String::new();
            while line.len() < cols - 10 {
                line += WORDS[(r * 3 + f + line.len()) % 16];
                line.push(' ');
            }
            line.truncate(cols - 10);
            s += &line;
            let _ = write!(s, "\x1b[0m {:>6}\x1b[K", f * r % 100000);
        }
        s += "\x1b[?2026l";
        f += 1;
    }
    s.into_bytes()
}

fn main() {
    println!("== feed() throughput (parse + grid update, no painting) ==");
    let plain = plain_text(32 << 20);
    feed_bench("plain ASCII + newlines (scrolling) 80x24", &plain, 80, 24);
    feed_bench("plain ASCII + newlines (scrolling) 200x60", &plain, 200, 60);
    let sgr = sgr_text(16 << 20);
    feed_bench("heavy SGR colour output 80x24", &sgr, 80, 24);
    let redraw = redraw_frames(16 << 20, 200, 60);
    feed_bench("full-screen redraw frames 200x60", &redraw, 200, 60);
    let unicode: Vec<u8> = "héllo wörld — ünïcödé ✓ 中文字符 "
        .repeat(1 << 16)
        .replace("✓ ", "✓\r\n")
        .into_bytes();
    feed_bench("UTF-8 mixed (accents, CJK)", &unicode, 80, 24);

    println!("\n== painting ==");
    let mut glyphs = GlyphCache::new(1 << 20);
    for (cols, rows) in [(80u16, 24u16), (200, 60)] {
        let mut t = Terminal::new(
            cols,
            rows,
            Config {
                cursor_blink: false,
                ..Config::default()
            },
        );
        t.feed(&sgr[..(cols as usize * rows as usize * 4).min(sgr.len())]);
        let sz = t.pixel_size_for(cols, rows);
        let mut s = Surface::new(sz.w, sz.h);
        let full = time(|| {
            t.invalidate();
            black_box(t.paint(&mut s.canvas(), &mut glyphs, 0));
        });
        println!(
            "full repaint {cols}x{rows} (coloured text)        {:>10.1} us",
            full.as_secs_f64() * 1e6
        );
        t.feed(b"\x1b[H\x1b[2J");
        t.feed(&plain[..(cols as usize * rows as usize).min(plain.len())]);
        let full = time(|| {
            t.invalidate();
            black_box(t.paint(&mut s.canvas(), &mut glyphs, 0));
        });
        println!(
            "full repaint {cols}x{rows} (plain text)           {:>10.1} us",
            full.as_secs_f64() * 1e6
        );
        let mut out = Vec::new();
        let echo = time(|| {
            out.clear();
            t.key(Key::Char('x'), Mods::NONE, &mut out);
            t.feed(b"x");
            black_box(t.paint(&mut s.canvas(), &mut glyphs, 0));
        });
        println!(
            "keystroke echo: feed 1 char + paint {cols}x{rows}  {:>10.1} us",
            echo.as_secs_f64() * 1e6
        );
        let idle = time(|| {
            black_box(t.paint(&mut s.canvas(), &mut glyphs, 0));
        });
        println!(
            "paint with nothing changed {cols}x{rows}          {:>10.1} us",
            idle.as_secs_f64() * 1e6
        );
        let mut i = 0u32;
        let scroll = time(|| {
            i += 1;
            t.feed(format!("\r\nline {i} of output that scrolls the screen").as_bytes());
            black_box(t.paint(&mut s.canvas(), &mut glyphs, 0));
        });
        println!(
            "one line of output + scroll + paint {cols}x{rows} {:>10.1} us",
            scroll.as_secs_f64() * 1e6
        );
        let view = time(|| {
            t.scroll_lines(1);
            black_box(t.paint(&mut s.canvas(), &mut glyphs, 0));
            t.scroll_lines(-1);
            black_box(t.paint(&mut s.canvas(), &mut glyphs, 0));
        });
        println!(
            "viewport scroll by 1 line + paint {cols}x{rows}   {:>10.1} us",
            view.as_secs_f64() * 1e6 / 2.0
        );
        // A burst: 1 MB of output, then one frame.
        let burst = time(|| {
            t.feed(&plain[..1 << 20]);
            black_box(t.paint(&mut s.canvas(), &mut glyphs, 0));
        });
        println!(
            "1 MB burst then one paint {cols}x{rows}           {:>10.1} us",
            burst.as_secs_f64() * 1e6
        );
    }

    println!("\n== memory ==");
    for (cols, label) in [
        (80u16, "80-col shell output"),
        (200, "200-col coloured log"),
    ] {
        let mut t = Terminal::new(cols, 24, Config::default());
        let base = t.memory_usage();
        let data = if cols == 80 {
            plain_text(4 << 20)
        } else {
            sgr_text(8 << 20)
        };
        t.feed(&data);
        let used = t.memory_usage();
        println!(
            "10k-line scrollback, {label:<22}: {:>7.1} KiB total ({:.1} KiB screens, {:.1} bytes/line, {} lines)",
            used as f64 / 1024.0,
            base as f64 / 1024.0,
            (used - base) as f64 / t.scrollback_len() as f64,
            t.scrollback_len()
        );
    }
    let mut t = Terminal::new(200, 24, Config::default());
    let full_line: String = "X".repeat(200) + "\r\n";
    for _ in 0..10_000 {
        t.feed(full_line.as_bytes());
    }
    println!(
        "10k-line scrollback, 200 non-blank cols each : {:>7.1} KiB total",
        t.memory_usage() as f64 / 1024.0
    );
}
