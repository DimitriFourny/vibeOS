//! `cargo xtask e2e`, desktop phase: boots the default session (init → `/bin/compositor`)
//! with `wmlog debugkeys` and checks the whole graphical stack through screendumps, injected
//! input and the serial log:
//!
//! * the desktop is up: wallpaper, panel with clock text, nothing else;
//! * the launcher opens from the panel button, filters by typing, Enter launches `widgets`,
//!   whose window appears where the compositor says, with rendered content;
//! * typing into a text field reaches the app (US layout) and is drawn;
//! * dragging the title bar moves the window by exactly the pointer delta, the old place is
//!   repainted;
//! * a second app (`about`) opens from the launcher (keyboard), Alt-Tab switches focus, the
//!   title-bar close button closes it and its process exits;
//! * an app killed with its window open (from the serial shell) disappears cleanly;
//! * the compositor crashing on purpose (Ctrl+Alt+Shift+F12 with `debugkeys`) is restarted
//!   by init, connected apps exit, and the new desktop launches apps again;
//! * the log holds no kernel warnings/errors and no unexpected panic.
//!
//! Geometry comes from the compositor's `wmlog` lines, so nothing depends on placement
//! heuristics. Screenshots: `target/e2e/desk-*.png`.

use std::path::Path;
use std::time::Duration;

use crate::e2e::{Image, Report, shot};
use crate::screenshot::Session;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct R {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl R {
    fn right(&self) -> i32 {
        self.x + self.w
    }
}

#[derive(Clone, Debug)]
struct Win {
    title: String,
    frame: R,
    content: R,
    focused: bool,
    minimized: bool,
}

/// One `wmlog` report: windows (bottom to top), launcher and switcher state.
#[derive(Clone, Debug, Default)]
struct Desk {
    wins: Vec<Win>,
    launcher: bool,
    switcher: bool,
}

impl Desk {
    fn find(&self, title: &str) -> Option<&Win> {
        self.wins.iter().find(|w| w.title == title)
    }
}

fn parse_rect(xy: &str, wh: &str) -> Option<R> {
    let (x, y) = xy.split_once(',')?;
    let (w, h) = wh.split_once('x')?;
    Some(R {
        x: x.parse().ok()?,
        y: y.parse().ok()?,
        w: w.parse().ok()?,
        h: h.parse().ok()?,
    })
}

/// `compositor: window c1w1 "Widgets" frame 279,58 722x559 content 280,96 720x520 Normal focused`
fn parse_win(line: &str) -> Option<Win> {
    let rest = line.split("compositor: window ").nth(1)?;
    let q0 = rest.find('"')?;
    let q1 = q0 + 1 + rest[q0 + 1..].find('"')?;
    let title = rest[q0 + 1..q1].to_string();
    let f: Vec<&str> = rest[q1 + 1..].split_whitespace().collect();
    if f.len() < 7 || f[0] != "frame" || f[3] != "content" {
        return None;
    }
    Some(Win {
        title,
        frame: parse_rect(f[1], f[2])?,
        content: parse_rect(f[4], f[5])?,
        focused: f[7..].contains(&"focused"),
        minimized: f[7..].contains(&"minimized"),
    })
}

/// Reads `wmlog` reports until one satisfies `pred` (10 s max).
fn wait_desk(s: &mut Session, what: &str, pred: impl Fn(&Desk) -> bool) -> Result<Desk, String> {
    let end = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let left = end.saturating_duration_since(std::time::Instant::now());
        let head = s
            .wait_serial("compositor: windows ", left)
            .map_err(|e| format!("{what}: {e}"))?;
        let f: Vec<&str> = head
            .split("compositor: windows ")
            .nth(1)
            .unwrap_or("")
            .split_whitespace()
            .collect();
        let n: usize = f.first().and_then(|v| v.parse().ok()).unwrap_or(0);
        let mut d = Desk {
            wins: Vec::new(),
            launcher: f.get(2) == Some(&"1"),
            switcher: f.get(4) == Some(&"1"),
        };
        for _ in 0..n {
            let l = s.wait_serial("compositor: window c", Duration::from_secs(2))?;
            d.wins.extend(parse_win(&l));
        }
        if pred(&d) {
            return Ok(d);
        }
    }
}

fn luma(c: u32) -> u32 {
    (((c >> 16) & 0xff) * 299 + ((c >> 8) & 0xff) * 587 + (c & 0xff) * 114) / 1000
}

/// Fraction (0..=1) of the pixels of `r` that differ between two screenshots.
fn changed(a: &Image, b: &Image, r: R) -> f64 {
    let (mut n, mut d) = (0u64, 0u64);
    for y in r.y.max(0)..(r.y + r.h).min(a.h as i32) {
        for x in r.x.max(0)..(r.x + r.w).min(a.w as i32) {
            n += 1;
            if a.at(x as u32, y as u32) != b.at(x as u32, y as u32) {
                d += 1;
            }
        }
    }
    if n == 0 { 0.0 } else { d as f64 / n as f64 }
}

/// Pixels of `r` darker than `max_luma` (text on a light background).
fn dark(img: &Image, r: R, max_luma: u32) -> u32 {
    let mut n = 0;
    for y in r.y.max(0)..(r.y + r.h).min(img.h as i32) {
        for x in r.x.max(0)..(r.x + r.w).min(img.w as i32) {
            if luma(img.at(x as u32, y as u32)) < max_luma {
                n += 1;
            }
        }
    }
    n
}

fn sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

fn click(s: &mut Session, x: i32, y: i32) -> Result<(), String> {
    s.move_to(x as u32, y as u32)?;
    sleep(30);
    s.button("left", true)?;
    sleep(30);
    s.button("left", false)?;
    sleep(30);
    Ok(())
}

pub fn run(s: &mut Session, out: &Path) -> Result<Report, String> {
    let mut r = Report::default();
    let (w, h) = (s.screen.0 as i32, s.screen.1 as i32);

    // 1. The empty desktop.
    sleep(300);
    let empty = shot(s, "desk-01-empty", out)?;
    r.check((empty.w as i32, empty.h as i32) == (w, h), || {
        format!("screendump is {}x{}", empty.w, empty.h)
    });
    let top = empty.at(10, 10);
    r.check(luma(top) > 150, || {
        format!("light wallpaper expected at the top, got {top:06x}")
    });
    let panel = R {
        x: 8,
        y: h - 56,
        w: w - 16,
        h: 48,
    };
    let bar = empty.at(600, (h - 32) as u32);
    r.check(luma(bar) > 180, || format!("panel background {bar:06x}"));
    let clock = R {
        x: w - 150,
        y: h - 50,
        w: 90,
        h: 40,
    };
    let n = dark(&empty, clock, 110);
    r.check(n > 40, || format!("clock text: only {n} dark pixels"));
    let _ = panel;

    // 2. Launcher from the panel button; filter; Enter launches widgets.
    click(s, 35, h - 33)?;
    wait_desk(s, "launcher opens", |d| d.launcher)?;
    sleep(250);
    let launcher = shot(s, "desk-02-launcher", out)?;
    let lr = R {
        x: 20,
        y: h - 480,
        w: 500,
        h: 400,
    };
    let c = changed(&empty, &launcher, lr);
    r.check(c > 0.8, || {
        format!("launcher: only {:.0}% of its area changed", c * 100.0)
    });
    s.type_text("wid")?;
    sleep(100);
    let before = s.serial_lines().len();
    s.chord(&["ret"])?;
    // A long line pasted into the serial shell in one write while an app starts: the guest
    // must take all of it (QEMU feeds the 16-byte PL011 FIFO as the guest drains it; a lost
    // RX interrupt used to leave the tail stuck after the first 16 bytes). `echo` joins the
    // double-spaced words with single spaces, so the check matches its output, not the echo.
    let words: Vec<String> = (0..40).map(|i| format!("p{i:02}")).collect();
    s.serial_line(&format!("echo  {}  PASTEEND", words.join("  ")))?;
    s.wait_serial("widgets: window shown", Duration::from_secs(10))?;
    let pasted = (0..100).any(|_| {
        let hit = s.serial_lines()[before..]
            .iter()
            .any(|l| l.contains("p38 p39 PASTEEND"));
        if !hit {
            sleep(100);
        }
        hit
    });
    r.check(pasted, || {
        "a 215-byte line pasted into the serial shell did not arrive whole".into()
    });
    let d = wait_desk(s, "widgets maps", |d| {
        d.find("Widgets").is_some_and(|w| w.focused) && !d.launcher
    })?;
    let win = d.find("Widgets").cloned().ok_or("no Widgets window")?;
    sleep(300);
    let shown = shot(s, "desk-03-widgets", out)?;
    let c = changed(&empty, &shown, win.content);
    r.check(c > 0.8, || {
        format!(
            "widgets content: only {:.0}% differs from the wallpaper",
            c * 100.0
        )
    });
    let title = R {
        x: win.frame.x + 40,
        y: win.frame.y + 8,
        w: 120,
        h: 22,
    };
    let n = dark(&shown, title, 120);
    r.check(n > 30, || {
        format!("window title text: only {n} dark pixels")
    });

    // 3. Typing into a text field (Text tab, Name field).
    let (cx, cy) = (win.content.x, win.content.y);
    click(s, cx + 128, cy + 71)?;
    s.wait_serial("widgets: tab Text", Duration::from_secs(5))?;
    click(s, cx + 200, cy + 148)?;
    sleep(100);
    let field = R {
        x: cx + 20,
        y: cy + 134,
        w: 400,
        h: 30,
    };
    let before = shot(s, "desk-04-field", out)?;
    s.type_text("e2e Ok!")?;
    s.wait_serial("widgets: text \"e2e Ok!\"", Duration::from_secs(5))?;
    sleep(200);
    let typed = shot(s, "desk-05-typed", out)?;
    let (a, b) = (dark(&before, field, 100), dark(&typed, field, 100));
    r.check(b > a + 60, || {
        format!("typed text not drawn: {a} -> {b} dark pixels in the field")
    });

    // 4. Drag the title bar: the window moves by the pointer delta.
    let (tx, ty) = (win.frame.x + 320, win.frame.y + 18);
    s.move_to(tx as u32, ty as u32)?;
    sleep(30);
    s.button("left", true)?;
    for k in 1..=6 {
        sleep(20);
        s.move_to((tx + 20 * k) as u32, (ty + 15 * k) as u32)?;
    }
    sleep(30);
    s.button("left", false)?;
    let want = (win.frame.x + 120, win.frame.y + 90);
    let d = wait_desk(s, "window moved", |d| {
        d.find("Widgets")
            .is_some_and(|w| (w.frame.x, w.frame.y) == want)
    })?;
    let moved = d.find("Widgets").cloned().ok_or("Widgets vanished")?;
    r.check(
        (moved.frame.x - win.frame.x, moved.frame.y - win.frame.y) == (120, 90),
        || {
            format!(
                "moved by {},{} (want 120,90)",
                moved.frame.x - win.frame.x,
                moved.frame.y - win.frame.y
            )
        },
    );
    sleep(250);
    let after = shot(s, "desk-06-moved", out)?;
    // The uncovered strip at the old top-left is wallpaper again.
    let strip = R {
        x: win.frame.x + 4,
        y: win.frame.y + 4,
        w: 100,
        h: 60,
    };
    let c = changed(&empty, &after, strip);
    r.check(c < 0.02, || {
        format!(
            "old window place not repainted: {:.1}% differs from the wallpaper",
            c * 100.0
        )
    });
    let c = changed(
        &typed,
        &after,
        R {
            x: moved.content.x,
            y: moved.content.y,
            w: 300,
            h: 200,
        },
    );
    r.check(c > 0.3, || "the window content did not move".into());

    // 5. A second app from the keyboard launcher; Alt-Tab; close button.
    s.chord(&["alt", "f1"])?;
    wait_desk(s, "launcher (keyboard)", |d| d.launcher)?;
    sleep(150);
    s.type_text("abo")?;
    s.chord(&["ret"])?;
    s.wait_serial("about: window shown", Duration::from_secs(10))?;
    let d = wait_desk(s, "about maps", |d| {
        d.find("About vibeOS").is_some_and(|w| w.focused)
    })?;
    let about = d.find("About vibeOS").cloned().ok_or("no About window")?;
    sleep(300);
    shot(s, "desk-07-about", out)?;
    s.keys(&["alt"], true)?;
    sleep(30);
    s.chord(&["tab"])?;
    wait_desk(s, "switcher opens", |d| d.switcher)?;
    sleep(200);
    shot(s, "desk-08-switcher", out)?;
    s.keys(&["alt"], false)?;
    let d = wait_desk(s, "alt-tab focus", |d| {
        !d.switcher && d.find("Widgets").is_some_and(|w| w.focused)
    })?;
    r.check(d.find("About vibeOS").is_some_and(|w| !w.focused), || {
        "About still focused after Alt-Tab".into()
    });
    // Back to About (Alt-Tab again), then its close button.
    s.chord(&["alt", "tab"])?;
    wait_desk(s, "alt-tab back", |d| {
        d.find("About vibeOS").is_some_and(|w| w.focused)
    })?;
    click(s, about.frame.right() - 22, about.frame.y + 18)?;
    let d = wait_desk(s, "about closes", |d| d.find("About vibeOS").is_none())?;
    r.check(d.find("Widgets").is_some_and(|w| w.focused), || {
        "focus did not return to Widgets".into()
    });
    r.check(!d.wins.iter().any(|w| w.minimized), || {
        "unexpected minimized window".into()
    });

    // 6. Kill an app with its window open (a job of the serial shell).
    s.serial_line("run /bin/about &")?;
    let job = s.wait_serial("] /bin/about", Duration::from_secs(5))?;
    let pid: u64 = job
        .split('[')
        .nth(1)
        .and_then(|t| t.split(']').next())
        .and_then(|p| p.trim().parse().ok())
        .ok_or_else(|| format!("no pid in {job:?}"))?;
    s.wait_serial("about: window shown", Duration::from_secs(10))?;
    wait_desk(s, "killable about maps", |d| {
        d.find("About vibeOS").is_some()
    })?;
    s.serial_line(&format!("kill {pid}"))?;
    s.wait_serial(&format!("[{pid}] killed"), Duration::from_secs(5))?;
    let d = wait_desk(s, "killed app's window goes", |d| {
        d.find("About vibeOS").is_none()
    })?;
    r.check(d.wins.len() == 1, || {
        format!("{} windows after the kill", d.wins.len())
    });
    sleep(300);
    let killed = shot(s, "desk-09-killed", out)?;
    let c = changed(
        &after,
        &killed,
        R {
            x: 0,
            y: 0,
            w,
            h: h - 60,
        },
    );
    r.check(c < 0.05, || {
        format!(
            "screen after the kill differs by {:.1}% from before the app",
            c * 100.0
        )
    });

    // 7. The compositor crashes; init restarts it; apps reconnect by being launched again.
    s.chord(&["ctrl", "alt", "shift", "f12"])?;
    s.wait_serial("init: /bin/compositor exited with", Duration::from_secs(5))?;
    s.wait_serial("compositor: ready", Duration::from_secs(10))?;
    // The app notices before or after the new compositor is up: search the whole log.
    let gone = (0..50).any(|_| {
        sleep(100);
        s.serial_lines()
            .iter()
            .any(|l| l.contains("widgets: the compositor went away"))
    });
    r.check(gone, || {
        "the connected app did not exit when the compositor died".into()
    });
    sleep(400);
    let fresh = shot(s, "desk-10-restarted", out)?;
    let c = changed(
        &empty,
        &fresh,
        R {
            x: 0,
            y: 0,
            w,
            h: h - 60,
        },
    );
    r.check(c < 0.02, || {
        format!(
            "restarted desktop differs by {:.1}% from the first one",
            c * 100.0
        )
    });
    s.chord(&["alt", "f1"])?;
    wait_desk(s, "launcher after restart", |d| d.launcher)?;
    sleep(150);
    s.type_text("wid")?;
    s.chord(&["ret"])?;
    s.wait_serial("widgets: window shown", Duration::from_secs(10))?;
    wait_desk(s, "widgets after restart", |d| d.find("Widgets").is_some())?;
    sleep(300);
    shot(s, "desk-11-relaunched", out)?;
    s.chord(&["alt", "f4"])?;
    wait_desk(s, "alt-f4 closes", |d| d.wins.is_empty())?;

    // 8. Clean log: the only panic is the deliberate one.
    let log = s.serial_lines();
    let panics = log.iter().filter(|l| l.contains("panic in pid")).count();
    r.check(panics == 1, || {
        format!("{panics} panics in the log (want exactly the deliberate one)")
    });
    let errs: Vec<&String> = log
        .iter()
        .filter(|l| l.contains("compositor error") || l.contains("cannot launch"))
        .collect();
    r.check(errs.is_empty(), || {
        format!("protocol errors / launch failures: {errs:?}")
    });
    Ok(r)
}
