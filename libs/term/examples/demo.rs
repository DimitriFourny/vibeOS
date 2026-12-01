//! Renders terminal scenes from handwritten byte streams to PNGs in `target/term-demo/`.
//!
//! `cargo run -p vibe-term --example demo --release`

#[path = "common/png.rs"]
mod png;

use std::fmt::Write as _;

use vibe_gfx::{BlitMode, Color, GlyphCache, Point, Rect, Surface};
use vibe_term::{Config, Key, Mods, Scheme, SelectionKind, Terminal};

const OUT: &str = "target/term-demo";

struct Shot {
    glyphs: GlyphCache,
}

impl Shot {
    /// Paints `t` into a fresh surface of exactly its pixel size.
    fn render(&mut self, t: &mut Terminal, now: u64) -> Surface<'static> {
        let (c, r) = t.size();
        let sz = t.pixel_size_for(c, r);
        let mut s = Surface::new(sz.w, sz.h);
        // A new surface has none of the pixels the terminal painted before.
        t.invalidate();
        t.paint(&mut s.canvas(), &mut self.glyphs, now);
        s
    }

    fn save(&mut self, name: &str, t: &mut Terminal) {
        let s = self.render(t, 1000);
        write(name, &s);
    }
}

fn write(name: &str, s: &Surface<'_>) {
    let path = format!("{OUT}/{name}.png");
    png::write_surface(&path, s).expect("write png");
    println!("wrote {path} ({}x{})", s.width(), s.height());
}

fn cfg(scheme: Scheme) -> Config {
    Config {
        scheme,
        ..Config::default()
    }
}

// ---- byte streams ------------------------------------------------------------------------------

fn prompt(dir: &str) -> String {
    format!("\x1b[1;38;2;46;187;170mdf0@vibeos\x1b[0m:\x1b[1;34m{dir}\x1b[0m$ ")
}

fn shell_session() -> String {
    let mut s = String::new();
    s += "\x1b]0;df0@vibeos: ~/projects/vibeOS\x07";
    s += &prompt("~/projects/vibeOS");
    s += "ls -l --color\r\n";
    s += "total 48\r\n";
    let rows = [
        ("drwxr-xr-x", "4096", "\x1b[1;34massets\x1b[0m"),
        ("-rw-r--r--", "1834", "Cargo.toml"),
        ("-rw-r--r--", "6203", "CLAUDE.md"),
        ("drwxr-xr-x", "4096", "\x1b[1;34mkernel\x1b[0m"),
        ("drwxr-xr-x", "4096", "\x1b[1;34mlibs\x1b[0m"),
        (
            "lrwxrwxrwx",
            "  14",
            "\x1b[1;36mlatest\x1b[0m -> target/release",
        ),
        ("-rwxr-xr-x", " 912", "\x1b[1;32mrun-qemu.sh\x1b[0m"),
        ("-rw-r--r--", "1.2M", "\x1b[1;31mvibeos-0.1.tar.gz\x1b[0m"),
    ];
    for (perm, size, name) in rows {
        let _ = write!(s, "{perm} 1 df0 staff {size:>5} Nov 30 18:19 {name}\r\n");
    }
    s += &prompt("~/projects/vibeOS");
    s += "git status --short\r\n";
    s += " \x1b[31mM\x1b[0m libs/term/src/render.rs\r\n";
    s += "\x1b[32mA\x1b[0m  libs/term/src/boxdraw.rs\r\n";
    s += "\x1b[31m??\x1b[0m libs/term/examples/\r\n";
    s += &prompt("~/projects/vibeOS");
    s += "cargo build\r\n";
    s +=
        "\x1b[1;32m   Compiling\x1b[0m vibe-term v0.1.0 (/Users/df0/projects/vibeOS/libs/term)\r\n";
    s += "\x1b[1;31merror[E0382]\x1b[0m\x1b[1m: borrow of moved value: `buf`\x1b[0m\r\n";
    s += "\x1b[1;34m  --> \x1b[0msrc/main.rs:14:20\r\n";
    s += "\x1b[1;34m   |\x1b[0m\r\n";
    s += "\x1b[1;34m12 |\x1b[0m     let buf = vec![0u8; 4096];\r\n";
    s += "\x1b[1;34m   |\x1b[0m         \x1b[1;34m---\x1b[0m \x1b[1;34mmove occurs because `buf` has type `Vec<u8>`\x1b[0m\r\n";
    s += "\x1b[1;34m13 |\x1b[0m     consume(buf);\r\n";
    s += "\x1b[1;34m   |\x1b[0m             \x1b[1;34m---\x1b[0m \x1b[1;34mvalue moved here\x1b[0m\r\n";
    s += "\x1b[1;34m14 |\x1b[0m     println!(\"{}\", buf.len());\r\n";
    s += "\x1b[1;34m   |\x1b[0m                    \x1b[1;31m^^^\x1b[0m \x1b[1;31mvalue borrowed here after move\x1b[0m\r\n";
    s += "\r\n\x1b[1;33mwarning\x1b[0m\x1b[1m: unused variable: `x`\x1b[0m (\x1b[2m1 warning emitted\x1b[0m)\r\n";
    s += &prompt("~/projects/vibeOS");
    s += "echo \"tests: \x1b[32m32 passed\x1b[0m\"";
    s
}

fn color_card() -> String {
    let mut s = String::new();
    s += "\x1b[1m 16 ANSI colours\x1b[0m           normal / bold / background\r\n ";
    for i in 0..8 {
        let _ = write!(s, "\x1b[3{i}m {i:<3}\x1b[0m");
    }
    s += "  ";
    for i in 0..8 {
        let _ = write!(s, "\x1b[1;3{i}m {i:<3}\x1b[0m");
    }
    s += "\r\n ";
    for i in 0..8 {
        let _ = write!(s, "\x1b[4{i}m    \x1b[0m");
    }
    s += "  ";
    for i in 0..8 {
        let _ = write!(s, "\x1b[10{i}m    \x1b[0m");
    }
    s += "\r\n\r\n\x1b[1m 256-colour cube and grey ramp\x1b[0m\r\n";
    for row in 0..6 {
        s += " ";
        for g in 0..6 {
            for b in 0..6 {
                let i = 16 + row * 36 + g * 6 + b;
                let _ = write!(s, "\x1b[48;5;{i}m  ");
            }
            s += "\x1b[0m ";
        }
        s += "\r\n";
    }
    s += " ";
    for i in 232..256 {
        let _ = write!(s, "\x1b[48;5;{i}m   ");
    }
    s += "\x1b[0m\r\n\r\n\x1b[1m truecolor (24-bit), `;` and `:` forms\x1b[0m\r\n";
    let w = 96;
    for (k, form) in [(0, ';'), (1, ':'), (2, ';')].iter() {
        s += " ";
        for x in 0..w {
            let t = x as f32 / (w - 1) as f32;
            let (r, g, b) = match k {
                0 => (
                    255.0 * (1.0 - t),
                    255.0 * t,
                    128.0 + 127.0 * (t - 0.5).abs(),
                ),
                1 => hsv(t * 360.0),
                _ => (255.0 * t, 255.0 * t, 255.0 * t),
            };
            let (r, g, b) = (r as u8, g as u8, b as u8);
            if *form == ':' {
                let _ = write!(s, "\x1b[48:2::{r}:{g}:{b}m ");
            } else {
                let _ = write!(s, "\x1b[48;2;{r};{g};{b}m ");
            }
        }
        s += "\x1b[0m\r\n";
    }
    s += "\r\n \x1b[38;2;255;128;0morange\x1b[0m \x1b[38:2::90:160:255mazure\x1b[0m \x1b[38;5;201mmagenta-201\x1b[0m \x1b[38;5;46;48;5;17m green on navy \x1b[0m";
    s
}

fn hsv(h: f32) -> (f32, f32, f32) {
    let c = 255.0;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    match (h / 60.0) as i32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    }
}

fn sgr_sheet() -> String {
    let mut s = String::new();
    let attrs = [
        ("0", "normal"),
        ("1", "bold"),
        ("2", "dim"),
        ("3", "italic"),
        ("1;3", "bold italic"),
        ("4", "underline"),
        ("4:2", "double underline"),
        ("4:3", "curly underline"),
        ("7", "inverse"),
        ("8", "hidden"),
        ("9", "strikethrough"),
        ("1;4;31", "bold underline red"),
        ("2;3;36", "dim italic cyan"),
        ("7;32", "inverse green"),
        ("9;2", "dim strikethrough"),
    ];
    s += "\x1b[1m SGR attributes\x1b[0m\r\n";
    for (code, name) in attrs {
        let _ = write!(
            s,
            " \x1b[2m{code:>7}\x1b[0m  \x1b[{code}m{name}: The quick brown fox jumps 0123\x1b[0m\r\n"
        );
    }
    s += "\r\n \x1b[1mfg × attr\x1b[0m\r\n";
    for i in 0..8 {
        let _ = write!(
            s,
            " \x1b[3{i}mcolour {i}\x1b[0m  \x1b[1;3{i}mbold {i}\x1b[0m  \x1b[2;3{i}mdim {i}\x1b[0m  \x1b[9{i}mbright {i}\x1b[0m  \x1b[7;3{i}m inverse \x1b[0m  \x1b[3;3{i}mitalic\x1b[0m\r\n"
        );
    }
    s
}

fn boxes() -> String {
    let mut s = String::new();
    s += "\x1b[1m Box drawing U+2500–257F and blocks U+2580–259F\x1b[0m\r\n\r\n";
    for row in 0..10 {
        s += " ";
        for col in 0..16 {
            let cp = 0x2500 + row * 16 + col;
            if cp > 0x259F {
                break;
            }
            let _ = write!(s, "{} ", char::from_u32(cp).unwrap());
        }
        s += "  ";
        for col in 0..16 {
            let cp = 0x2500 + row * 16 + col;
            if cp > 0x259F {
                break;
            }
            s.push(char::from_u32(cp).unwrap());
        }
        s += "\r\n";
    }
    s += "\r\n";
    let tables = [
        "┌──────┬──────┐  ┏━━━━━━┳━━━━━━┓  ╔══════╦══════╗  ╭──────┬──────╮",
        "│ name │ size │  ┃ name ┃ size ┃  ║ name ║ size ║  │ name │ size │",
        "├──────┼──────┤  ┣━━━━━━╋━━━━━━┫  ╠══════╬══════╣  ├──────┼──────┤",
        "│ a.rs │  4K  │  ┃ a.rs ┃  4K  ┃  ║ a.rs ║  4K  ║  │ a.rs │  4K  │",
        "└──────┴──────┘  ┗━━━━━━┻━━━━━━┛  ╚══════╩══════╝  ╰──────┴──────╯",
        "",
        "┍━━━━━━┯━━━━━━┑  ╓──────╥──────╖  ╒══════╤══════╕  ┄┄┄ ┅┅┅ ┈┈┈ ┉┉┉ ╌╌ ╍╍",
        "│ mix  │ ed   │  ║ mix  ║ ed   ║  │ mix  │ ed   │  ┆ ┇ ┊ ┋ ╎ ╏  ╱╲╳",
        "┝━━━━━━┿━━━━━━┥  ╟──────╫──────╢  ╞══════╪══════╡  ⠁⠃⠇⡇⣇⣧⣷⣿ ⣀⣤⣶⣿",
        "┕━━━━━━┷━━━━━━┙  ╙──────╨──────╜  ╘══════╧══════╛  ▁▂▃▄▅▆▇█▇▆▅▄▃▂▁",
    ];
    for t in tables {
        let _ = write!(s, " {t}\r\n");
    }
    s += "\r\n \x1b[48;5;24;38;5;231m powerline \x1b[38;5;24;48;5;30m\u{E0B0}\x1b[38;5;231m main \x1b[38;5;30;49m\u{E0B0}\x1b[0m  ░░▒▒▓▓██  ▖▗▘▙▚▛▜▝▞▟";
    s
}

fn htop() -> String {
    let mut s = String::new();
    s += "\x1b[?1049h\x1b[?25l\x1b[H\x1b[2J";
    // CPU and memory meters.
    let cpus = [48.2, 12.5, 91.0, 33.3, 7.1, 65.4, 22.0, 80.5];
    for (i, p) in cpus.iter().enumerate() {
        let col = if i % 2 == 0 { 2 } else { 62 };
        let row = 2 + i / 2;
        let bar = 40;
        let n = (p / 100.0 * bar as f64) as usize;
        let (g, r) = (n.min(bar * 6 / 10), n.saturating_sub(bar * 6 / 10));
        let _ = write!(
            s,
            "\x1b[{row};{col}H\x1b[36m{i:>2}\x1b[0m\x1b[1m[\x1b[0m\x1b[32m{}\x1b[31m{}\x1b[0m{}\x1b[2m{:>5.1}%\x1b[0m\x1b[1m]\x1b[0m",
            "|".repeat(g),
            "|".repeat(r),
            " ".repeat(bar - n),
            p
        );
    }
    s += "\x1b[6;3H\x1b[36mMem\x1b[0m\x1b[1m[\x1b[0m\x1b[32m▉▉▉▉▉▉▉▉▉▉▉▉▉▉\x1b[34m▉▉▉▉▉\x1b[33m▉▉▉▉\x1b[0m                  \x1b[2m3.1G/7.8G\x1b[0m\x1b[1m]\x1b[0m";
    s += "\x1b[7;3H\x1b[36mSwp\x1b[0m\x1b[1m[\x1b[0m\x1b[31m▉\x1b[0m                                      \x1b[2m 12M/2.0G\x1b[0m\x1b[1m]\x1b[0m";
    s += "\x1b[6;63H\x1b[36mTasks: \x1b[1m142\x1b[0m\x1b[36m, \x1b[1;32m318\x1b[0m\x1b[36m thr; \x1b[1;32m3\x1b[0m\x1b[36m running\x1b[0m";
    s += "\x1b[7;63H\x1b[36mLoad average: \x1b[1m1.42 \x1b[0m\x1b[36m0.97 0.71\x1b[0m";
    s += "\x1b[8;63H\x1b[36mUptime: \x1b[1m00:42:17\x1b[0m";
    // A boxed panel with a header row.
    s += "\x1b[10;1H\x1b[38;5;30m╭─\x1b[1;38;5;43m Processes \x1b[0;38;5;30m";
    s += &"─".repeat(106);
    s += "╮\x1b[0m";
    let _ = write!(
        s,
        "\x1b[11;1H\x1b[38;5;30m│\x1b[0m\x1b[30;42m{:<118}\x1b[0m\x1b[38;5;30m│\x1b[0m",
        "    PID USER      PRI  NI  VIRT   RES   SHR S  CPU% MEM%   TIME+  Command"
    );
    let procs = [
        (1, "root", "S", 0.0, 0.1, "/sbin/init"),
        (
            231,
            "root",
            "S",
            2.1,
            0.4,
            "/usr/lib/vibeos/compositor --vsync",
        ),
        (232, "df0", "R", 48.6, 2.3, "vibe-term --scheme lagoon-dark"),
        (240, "df0", "S", 1.4, 0.8, "/bin/sh -l"),
        (
            377,
            "df0",
            "R",
            91.0,
            12.2,
            "cargo build --release -p vibe-kernel",
        ),
        (
            378,
            "df0",
            "S",
            0.3,
            0.2,
            "rustc --crate-name vibe_gfx --edition=2024",
        ),
        (401, "df0", "S", 0.0, 0.1, "less CLAUDE.md"),
        (402, "df0", "S", 0.7, 0.3, "vim libs/term/src/render.rs"),
        (433, "root", "S", 0.0, 0.0, "[virtio-blk]"),
        (434, "root", "S", 0.0, 0.0, "[virtio-input]"),
    ];
    for (i, (pid, user, st, cpu, mem, cmd)) in procs.iter().enumerate() {
        let row = 12 + i;
        let sel = i == 2;
        let pre = if sel { "\x1b[30;46m" } else { "" };
        let stc = if *st == "R" && !sel { "\x1b[1;32m" } else { "" };
        let rst = if sel { "" } else { "\x1b[0m" };
        let _ = write!(
            s,
            "\x1b[{row};1H\x1b[38;5;30m│\x1b[0m{pre}{pid:>7} {user:<9} 20   0  412M  {:>4}M  9100 {stc}{st}{rst}{pre} {cpu:>5.1} {mem:>4.1}  0:{:02}.{:02}  {cmd:<51}\x1b[0m\x1b[38;5;30m│\x1b[0m",
            (mem * 64.0) as i32 + 3,
            pid % 60,
            pid % 100
        );
    }
    s += "\x1b[22;1H\x1b[38;5;30m╰";
    s += &"─".repeat(118);
    s += "╯\x1b[0m";
    // A log pane using a scroll region (rows 24..=33), scrolled by line feeds.
    s += "\x1b[23;1H\x1b[1;38;5;43m Kernel log\x1b[0m \x1b[2m(scroll region 24–33)\x1b[0m";
    s += "\x1b[24;33r";
    for i in 0..16 {
        let lvl = [
            "\x1b[32m INFO",
            "\x1b[33m WARN",
            "\x1b[32m INFO",
            "\x1b[36mDEBUG",
        ][i % 4];
        let _ = write!(
            s,
            "\x1b[33;1H\n\x1b[2m[{:>4}.{:03}]\x1b[0m{lvl}\x1b[0m virtio: queue {} notified, {} descriptors in flight",
            i * 3,
            i * 117 % 1000,
            i % 4,
            i * 7 % 32
        );
    }
    s += "\x1b[r";
    // Function key bar.
    s += "\x1b[36;1H";
    for (k, label) in [
        ("F1", "Help"),
        ("F2", "Setup"),
        ("F3", "Search"),
        ("F4", "Filter"),
        ("F5", "Tree"),
        ("F6", "SortBy"),
        ("F7", "Nice -"),
        ("F8", "Nice +"),
        ("F9", "Kill"),
        ("F10", "Quit"),
    ] {
        let _ = write!(s, "\x1b[0m{k}\x1b[30;46m{label:<6}\x1b[0m");
    }
    s += "\x1b[30;46m";
    s += &" ".repeat(120 - 10 * 2 - 60 - 1);
    s += "\x1b[0m";
    s
}

fn vim() -> String {
    let mut s = String::new();
    s += "\x1b[?1049h\x1b[H\x1b[2J";
    let code = [
        (
            "\x1b[38;5;244m",
            "//! The painter: turns the visible grid into pixels.",
        ),
        ("", ""),
        ("\x1b[35m", "use \x1b[0malloc::vec::Vec;"),
        (
            "\x1b[35m",
            "use \x1b[0mvibe_gfx::{Canvas, Color, Rect, Region};",
        ),
        ("", ""),
        ("\x1b[38;5;244m", "/// What one cell shows."),
        ("\x1b[33m", "#[derive(Clone, Copy, PartialEq, Eq)]"),
        ("\x1b[35m", "struct \x1b[0m\x1b[1;36mPCell\x1b[0m {"),
        ("", "    c: \x1b[36mu32\x1b[0m,"),
        ("", "    fg: \x1b[36mu32\x1b[0m,"),
        ("", "    bg: \x1b[36mu32\x1b[0m,"),
        ("", "}"),
        ("", ""),
        (
            "\x1b[35m",
            "fn \x1b[0m\x1b[34mpaint\x1b[0m(cv: &\x1b[35mmut \x1b[0m\x1b[36mCanvas\x1b[0m, damage: &\x1b[35mmut \x1b[0m\x1b[36mRegion\x1b[0m) {",
        ),
        (
            "",
            "    \x1b[35mfor \x1b[0mv \x1b[35min \x1b[0m\x1b[31m0\x1b[0m..rows {",
        ),
        (
            "",
            "        \x1b[35mlet \x1b[0mr = \x1b[36mRect\x1b[0m::new(x, y, w, h); \x1b[38;5;244m// cell span\x1b[0m",
        ),
        (
            "",
            "        cv.fill_rect(r, \x1b[36mColor\x1b[0m(\x1b[31m0xFF17_2120\x1b[0m));",
        ),
        ("", "        damage.add(r);"),
        ("", "    }"),
        ("", "}"),
    ];
    for (i, (pre, line)) in code.iter().enumerate() {
        let n = i + 1;
        let num = if n == 16 {
            format!("\x1b[1;33m{n:>3} \x1b[0m")
        } else {
            format!("\x1b[38;5;242m{n:>3} \x1b[0m")
        };
        let _ = write!(s, "\x1b[{n};1H{num}{pre}{line}\x1b[0m");
    }
    for r in code.len() + 1..23 {
        let _ = write!(s, "\x1b[{r};1H\x1b[34m~\x1b[0m");
    }
    s += "\x1b[23;1H\x1b[30;48;5;37m NORMAL \x1b[0;48;5;238;38;5;252m render.rs [+] \x1b[48;5;236m";
    s += &" ".repeat(43);
    s += "\x1b[48;5;238m rust \x1b[30;48;5;37m 16:9  \x1b[0m";
    s += "\x1b[24;1H:w\x1b[16;9H\x1b[2 q";
    s
}

fn main() {
    std::fs::create_dir_all(OUT).expect("create output dir");
    let mut shot = Shot {
        glyphs: GlyphCache::new(2 << 20),
    };

    // 1. Shell session, both schemes, 80×24.
    for (name, scheme) in [
        ("shell-dark", Scheme::dark()),
        ("shell-light", Scheme::light()),
    ] {
        let mut t = Terminal::new(80, 24, cfg(scheme));
        t.feed(shell_session().as_bytes());
        shot.save(name, &mut t);
    }

    // 2. Colour test card.
    for (name, scheme) in [
        ("colors-dark", Scheme::dark()),
        ("colors-light", Scheme::light()),
    ] {
        let mut t = Terminal::new(100, 20, cfg(scheme));
        t.feed(color_card().as_bytes());
        t.feed(b"\x1b[?25l");
        shot.save(name, &mut t);
    }

    // 3. SGR attribute sheet.
    for (name, scheme) in [("sgr-dark", Scheme::dark()), ("sgr-light", Scheme::light())] {
        let mut t = Terminal::new(90, 28, cfg(scheme));
        t.feed(sgr_sheet().as_bytes());
        t.feed(b"\x1b[?25l");
        shot.save(name, &mut t);
    }

    // 4. Box drawing at normal and large size (joins).
    let mut t = Terminal::new(90, 28, cfg(Scheme::dark()));
    t.feed(boxes().as_bytes());
    t.feed(b"\x1b[?25l");
    shot.save("boxdraw", &mut t);
    let mut t = Terminal::new(
        40,
        10,
        Config {
            font_size: 32.0,
            ..cfg(Scheme::light())
        },
    );
    t.feed("┌─┬─┐╔═╦═╗╭─╮┏━┓\r\n│ │ │║ ║ ║│ │┃ ┃\r\n├─┼─┤╠═╬═╣╰─╯┗━┛\r\n└─┴─┘╚═╩═╝░▒▓█▌▐\r\n╒═╤═╕╓─╥─╖▀▄▖▗▘▝\r\n╞═╪═╡╟─╫─╢┄┅┆┇⣿⡇\r\n╘═╧═╛╙─╨─╜╱╲╳\u{E0B0}\u{E0B1}\r\n\x1b[?25l".as_bytes());
    shot.save("boxdraw-zoom", &mut t);

    // 5. htop-like full-screen app (alternate screen, scroll region), 120×36.
    for (name, scheme) in [
        ("htop-dark", Scheme::dark()),
        ("htop-light", Scheme::light()),
    ] {
        let mut t = Terminal::new(120, 36, cfg(scheme));
        t.feed(shell_session().as_bytes());
        t.feed(htop().as_bytes());
        shot.save(name, &mut t);
        // Leaving the alternate screen restores the shell.
        t.feed(b"\x1b[?1049l\x1b[?25h");
        if name == "htop-dark" {
            shot.save("htop-exit", &mut t);
        }
    }

    // 6. vim-like editor with a bar cursor.
    let mut t = Terminal::new(80, 24, cfg(Scheme::dark()));
    t.feed(vim().as_bytes());
    shot.save("vim", &mut t);

    // 7. Wide characters and combining marks.
    let mut t = Terminal::new(60, 12, cfg(Scheme::dark()));
    t.feed(
        "\x1b[1mWide characters\x1b[0m (no CJK font yet: drawn as boxes, but 2 cells wide)\r\n"
            .as_bytes(),
    );
    t.feed("|中文|日本語|한국어|ＡＢＣ|\r\n|1234|567890|123456|789012|\r\n".as_bytes());
    t.feed("emoji: 😀 🚀 ✅ ⭐ end\r\n".as_bytes());
    t.feed(
        "wrap at margin: abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOPQRSTUVW中文\r\n"
            .as_bytes(),
    );
    t.feed("\x1b[1mCombining marks\x1b[0m: e\u{301} a\u{300} o\u{302} n\u{303} u\u{308} c\u{327} x\u{336}y\u{336}z\u{336}\r\n".as_bytes());
    t.feed("precomposed:     é à ô ñ ü ç\r\n".as_bytes());
    t.feed("symbols: → ← ↑ ↓ ✓ ✗ • … λ π ∑ ≤ ≥ ≠ ∞ °C €\r\n".as_bytes());
    shot.save("wide", &mut t);

    // 8. Selection spanning wrapped lines (+ scrollback with indicator).
    let mut t = Terminal::new(50, 12, cfg(Scheme::dark()));
    t.feed(prompt("~").as_bytes());
    t.feed(b"cat notes.txt\r\n");
    t.feed(b"The terminal re-wraps long lines when the window is resized; this one is long enough to wrap twice at fifty columns.\r\n");
    t.feed(b"short line\r\nanother line   \r\n");
    t.feed(prompt("~").as_bytes());
    t.select_start(4, 2, SelectionKind::Char);
    t.select_update(9, 5);
    let text = t.selection_text().unwrap_or_default();
    println!("selection text: {text:?}");
    shot.save("selection", &mut t);
    // The same selection after a reflow to 70 columns is cleared (resize); re-select a line.
    t.resize(70, 12);
    t.select_start(10, 1, SelectionKind::Line);
    println!(
        "line selection after reflow: {:?}",
        t.selection_text().unwrap_or_default()
    );
    shot.save("selection-reflowed", &mut t);

    // 9. Scrollback: 300 lines of output, view scrolled back, unfocused (hollow cursor).
    let mut t = Terminal::new(80, 24, cfg(Scheme::light()));
    for i in 0..300 {
        let lvl = [
            "\x1b[32mok\x1b[0m",
            "\x1b[33mslow\x1b[0m",
            "\x1b[32mok\x1b[0m",
            "\x1b[31mFAILED\x1b[0m",
        ][i % 4];
        t.feed(format!("test suite::case_{i:03} ... {lvl}\r\n").as_bytes());
    }
    t.feed(prompt("~/projects/vibeOS").as_bytes());
    t.scroll_lines(120);
    t.set_focus(false, &mut Vec::new());
    shot.save("scrollback", &mut t);

    // 10. Cursor shapes: block (focused), block unfocused, bar, underline.
    let mut parts = Vec::new();
    for (i, seq) in ["\x1b[2 q", "\x1b[2 q", "\x1b[6 q", "\x1b[4 q"]
        .iter()
        .enumerate()
    {
        let mut t = Terminal::new(
            24,
            3,
            cfg(if i % 2 == 0 {
                Scheme::dark()
            } else {
                Scheme::light()
            }),
        );
        t.feed(prompt("~").as_bytes());
        t.feed(b"vim\x1b[D\x1b[D");
        t.feed(seq.as_bytes());
        if i == 1 {
            t.set_focus(false, &mut Vec::new());
        }
        parts.push(shot.render(&mut t, 1000));
    }
    let (w, h) = (parts[0].width(), parts[0].height());
    let mut sheet = Surface::new(w * 2 + 8, h * 2 + 8);
    sheet.canvas().clear(Color::hex(0x808080));
    for (i, p) in parts.iter().enumerate() {
        let at = Point::new((i as i32 % 2) * (w + 8), (i as i32 / 2) * (h + 8));
        sheet
            .canvas()
            .blit(&p.view(), p.bounds(), at, BlitMode::Copy);
    }
    write("cursors", &sheet);

    // 11. Large: 200×60 with a long build log, plus a typed key echo.
    let mut t = Terminal::new(200, 60, cfg(Scheme::dark()));
    for i in 0..120 {
        t.feed(
            format!(
                "\x1b[1;32m   Compiling\x1b[0m crate-{i:03} v0.{}.{} (/Users/df0/projects/vibeOS/libs/crate-{i:03}) \x1b[2m[{:>3}/{}]\x1b[0m {}\r\n",
                i % 7,
                i % 13,
                i,
                120,
                "·".repeat(i % 50)
            )
            .as_bytes(),
        );
    }
    t.feed(b"\x1b[1;32m    Finished\x1b[0m `release` profile [optimized] target(s) in 41.27s\r\n");
    t.feed(prompt("~/projects/vibeOS").as_bytes());
    let mut out = Vec::new();
    t.key(Key::Char('l'), Mods::NONE, &mut out);
    t.feed(&out);
    shot.save("large-200x60", &mut t);

    // 12. A detail crop at 3× for close inspection of glyph placement and joins.
    let mut t = Terminal::new(30, 6, cfg(Scheme::dark()));
    t.feed("gjpqy_|WM@ ┼─┼ ╭╮\r\n\x1b[4mul\x1b[0m \x1b[9mst\x1b[0m \x1b[3mit\x1b[0m \x1b[1mbd\x1b[0m █▌▐\r\n│││ ═╬═ ▀▄\r\n".as_bytes());
    let s = shot.render(&mut t, 1000);
    let crop = Rect::new(0, 0, s.width().min(220), s.height().min(90));
    let mut big = Surface::new(crop.w * 3, crop.h * 3);
    let dst = big.bounds();
    big.canvas()
        .blit_scaled(&s.view(), crop, dst, vibe_gfx::Filter::Nearest);
    write("detail-3x", &big);
}
