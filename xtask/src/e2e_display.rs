//! `cargo xtask e2e`, display phase: resolution and UI scale, live and persistent. Boots on a
//! scratch disk (`target/e2e/display.img`, recreated every run):
//!
//! 1. At the default 1280x800 @ 100 %: open Settings → Display, pick 150 %. The desktop
//!    re-lays out live: the Settings window keeps its logical size (1200 px wide now), its title
//!    bar is 57 px, the panel's launcher icon and the title text grew (pixels). Then pick
//!    1920x1200 from the resolution list: the screen dump is 1920x1200, the desktop fills it.
//!    Shut down from the quick menu; the host reads `desktop.conf` (`scale = 150`,
//!    `resolution = 1920x1200`).
//! 2. No options: the desktop comes back at 1920x1200 @ 150 % (startup line, screen size).
//! 3. `--res 1920x1200 --scale 150` and 4. `--res 2560x1600 --scale 200`, no disk: the device
//!    boots in that mode; launcher → Terminal: the window is the 100 % size times the scale,
//!    the terminal keeps its 80x24 grid with scaled cells, its prompt is drawn, clean log.
//! 5. Boot 3 again with free memory fragmented from boot on (`--append fragment=7`, a self-test
//!    option): the kernel log shows the framebuffers pieced from many runs, and the panel and
//!    the terminal are the same pixels as in boot 3.
//!
//! On a display whose mode is fixed by firmware (`--uefi --gpu ramfb`: the GOP framebuffer
//! handed over as a `simple-framebuffer`), boot 1 instead checks that the desktop says so
//! (startup line, Settings explains it and offers only the current resolution), that picking
//! from the list changes nothing, and that the UI scale still works; boots 2-4 (resolution
//! persistence, booting in another mode) do not apply there and are reported as skipped.
//!
//! Positions come from `wmlog` and the scale; screenshots: `target/e2e/display-*.png`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::e2e::{Image, Report, shot};
use crate::screenshot::{Session, SessionOpts};

const READY: &str = "compositor: ready";

pub(crate) fn sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

fn luma(c: u32) -> u32 {
    (((c >> 16) & 0xff) * 299 + ((c >> 8) & 0xff) * 587 + (c & 0xff) * 114) / 1000
}

/// Logical units to pixels at `scale` percent (the toolkit's rounding: half away from zero).
fn px(v: i32, scale: i32) -> i32 {
    (v * scale + 50) / 100
}

/// A `wmlog` rectangle `X,Y WxH`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct R {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

/// Frame and content in a `wmlog` window line (`... "title" frame X,Y WxH content ...`).
fn geom(line: &str) -> Option<(R, R)> {
    let rest = line
        .rsplit("\" frame ")
        .next()
        .map(|r| format!("frame {r}"))?;
    let f: Vec<&str> = rest.split_whitespace().collect();
    let rect = |pos: &str, size: &str| -> Option<R> {
        let (x, y) = pos.split_once(',')?;
        let (w, h) = size.split_once('x')?;
        Some(R {
            x: x.parse().ok()?,
            y: y.parse().ok()?,
            w: w.parse().ok()?,
            h: h.parse().ok()?,
        })
    };
    // frame X,Y WxH content X,Y WxH
    Some((rect(f.get(1)?, f.get(2)?)?, rect(f.get(4)?, f.get(5)?)?))
}

/// Waits for the next `wmlog` line of window `title` (`""`: the only window, whatever its
/// title — a terminal shows its program's).
fn wait_window(s: &mut Session, title: &str) -> Result<(R, R), String> {
    let pat = if title.is_empty() {
        String::from("\" frame ")
    } else {
        format!("\"{title}\" frame")
    };
    let line = s.wait_serial(&pat, Duration::from_secs(10))?;
    geom(&line).ok_or_else(|| format!("bad wmlog line {line:?}"))
}

pub(crate) fn click(s: &mut Session, x: i32, y: i32) -> Result<(), String> {
    s.move_to(x.max(0) as u32, y.max(0) as u32)?;
    sleep(30);
    s.button("left", true)?;
    sleep(20);
    s.button("left", false)
}

/// Width of the bounding box of accent-coloured (teal) pixels in a rectangle.
fn teal(img: &Image, x0: i32, y0: i32, w: i32, h: i32) -> i32 {
    let (mut lo, mut hi) = (i32::MAX, i32::MIN);
    for y in y0.max(0)..(y0 + h).min(img.h as i32) {
        for x in x0.max(0)..(x0 + w).min(img.w as i32) {
            let c = img.at(x as u32, y as u32);
            let (r, g, b) = ((c >> 16) & 0xff, (c >> 8) & 0xff, c & 0xff);
            if g > r + 50 && b > r + 40 {
                lo = lo.min(x);
                hi = hi.max(x);
            }
        }
    }
    if hi >= lo { hi - lo + 1 } else { 0 }
}

/// Height in rows of the dark ink (text) in a rectangle.
fn ink_rows(img: &Image, x0: i32, y0: i32, w: i32, h: i32) -> i32 {
    let rows: Vec<i32> = (y0.max(0)..(y0 + h).min(img.h as i32))
        .filter(|&y| {
            (x0.max(0)..(x0 + w).min(img.w as i32)).any(|x| luma(img.at(x as u32, y as u32)) < 110)
        })
        .collect();
    match (rows.first(), rows.last()) {
        (Some(a), Some(b)) => b - a + 1,
        _ => 0,
    }
}

/// Pixels of a rectangle that differ from its top-left pixel (something is drawn there).
fn drawn(img: &Image, x0: i32, y0: i32, w: i32, h: i32) -> u32 {
    let bg = img.at(x0.max(0) as u32, y0.max(0) as u32);
    let mut n = 0;
    for y in y0.max(0)..(y0 + h).min(img.h as i32) {
        for x in x0.max(0)..(x0 + w).min(img.w as i32) {
            if img.at(x as u32, y as u32) != bg {
                n += 1;
            }
        }
    }
    n
}

/// Width of the panel's launcher icon (the accent grid) at `scale`.
pub(crate) fn launcher_icon(img: &Image, scale: i32) -> i32 {
    let h = img.h as i32;
    teal(img, 0, h - px(64, scale), px(62, scale), px(64, scale))
}

pub(crate) struct Phase<'a> {
    rest: &'a [String],
    quiet: bool,
    pub(crate) out: &'a Path,
    disk: PathBuf,
    bad: usize,
}

impl Phase<'_> {
    fn boot(&self, opts: &[&str], disk: bool) -> Result<Session, String> {
        let mut args: Vec<String> = self.rest.to_vec();
        args.extend(opts.iter().map(|s| s.to_string()));
        let mut common = crate::parse(&args)?;
        common.disk = disk.then(|| self.disk.display().to_string());
        let mut append = String::from("wmlog swcursor");
        if !common.append.is_empty() {
            append.push(' ');
            append.push_str(&std::mem::take(&mut common.append));
        }
        Session::start(&SessionOpts {
            common,
            ready: READY.into(),
            quiet: self.quiet,
            append,
        })
    }

    pub(crate) fn finish(&mut self, s: Session, name: &str) -> Vec<String> {
        let log = s.serial_lines();
        let _ = std::fs::write(
            self.out.join(format!("serial-display-{name}.log")),
            log.join("\n") + "\n",
        );
        s.quit();
        self.bad += crate::e2e::bad_log_lines(&log);
        log
    }

    fn read_conf(&self) -> Result<String, String> {
        let mut fs = vibe_fs::host::open_image(&self.disk, true)?;
        let d = fs
            .read_file("/etc/desktop.conf")
            .map_err(|e| format!("host read: {e}"))?;
        Ok(String::from_utf8_lossy(&d).into_owned())
    }
}

/// Opens an app from the launcher by typing `query`; waits for its window (`wmlog`).
fn launch(s: &mut Session, query: &str, shown: &str, title: &str) -> Result<(R, R), String> {
    s.chord(&["meta_l"])?;
    sleep(400);
    s.type_text(query)?;
    sleep(200);
    let mark = s.position();
    s.chord(&["ret"])?;
    s.wait_serial(shown, Duration::from_secs(10))?;
    // The window list may be logged before or after the app's line.
    s.rewind(mark);
    let g = wait_window(s, title)?;
    sleep(300);
    Ok(g)
}

/// What a scaled boot saw: the serial log, the screenshot and the terminal's content.
struct Seen {
    log: Vec<String>,
    img: Image,
    content: R,
}

/// Boot with `--res` / `--scale` (and `extra` options): Terminal at that scale.
fn scaled_boot(
    p: &mut Phase<'_>,
    r: &mut Report,
    res: (i32, i32),
    scale: i32,
    extra: &[&str],
) -> Result<Seen, String> {
    let (rs, ss) = (format!("{}x{}", res.0, res.1), scale.to_string());
    let mut opts = vec!["--res", &rs, "--scale", &ss];
    opts.extend_from_slice(extra);
    let mut s = p.boot(&opts, false)?;
    let name = if extra.is_empty() {
        format!("{rs}-{scale}")
    } else {
        format!("{rs}-{scale}-fragmented")
    };
    let tag = format!("{}x{}@{}", res.0, res.1, scale);
    r.check(s.screen == (res.0 as u32, res.1 as u32), || {
        format!("{tag}: device mode {:?}", s.screen)
    });
    let startup = s.find_serial(" apps, layout ").unwrap_or_default();
    let _ = launch(&mut s, "term", "terminal: grid", "")?;
    // The terminal then asks for the size that holds its 80x24 grid at this scale.
    sleep(900);
    s.rewind(0);
    let grids: Vec<String> = s
        .serial_lines()
        .into_iter()
        .filter(|l| l.contains("terminal: grid"))
        .collect();
    let line = s
        .serial_lines()
        .into_iter()
        .rev()
        .find(|l| l.contains("compositor: window c"))
        .unwrap_or_default();
    let (_, c) = geom(&line).unwrap_or_default();
    let img = shot(&mut s, &format!("display-{name}-terminal"), p.out)?;
    r.check((img.w, img.h) == (res.0 as u32, res.1 as u32), || {
        format!("{tag}: screenshot {}x{}", img.w, img.h)
    });
    let log = p.finish(s, &name);
    r.check(
        !grids.is_empty() && grids.iter().all(|g| g.contains("grid 80x24")),
        || format!("{tag}: terminal grid changed: {grids:?}"),
    );
    r.check(startup.contains(&format!("scale {scale} %")), || {
        format!("{tag}: startup {startup:?}")
    });
    // The 100 % terminal is 736 px wide (80 cells of 9 px + 2 x 8 px padding).
    let want = 736.0 * scale as f32 / 100.0;
    r.check(
        (c.w as f32) > want * 0.93 && (c.w as f32) <= want + 2.0,
        || format!("{tag}: terminal content {c:?}, want ~{want} wide"),
    );
    // The prompt is drawn on the first row (text ink right of the padding).
    let pad = px(8, scale);
    let cell_h = (c.h - 2 * pad) / 24;
    let ink = drawn(&img, c.x + pad, c.y + pad, px(9, scale) * 8, cell_h);
    r.check(ink > (scale * scale / 100) as u32, || {
        format!("{tag}: no prompt drawn ({ink} px)")
    });
    Ok(Seen {
        log,
        img,
        content: c,
    })
}

/// Pixels that differ between two screenshots in a rectangle.
fn differ(a: &Image, b: &Image, x0: i32, y0: i32, w: i32, h: i32) -> u32 {
    let mut n = 0;
    for y in y0.max(0)..(y0 + h).min(a.h.min(b.h) as i32) {
        for x in x0.max(0)..(x0 + w).min(a.w.min(b.w) as i32) {
            if a.at(x as u32, y as u32) != b.at(x as u32, y as u32) {
                n += 1;
            }
        }
    }
    n
}

/// Boot 5: boot 3 again with free memory fragmented from boot on (`fragment=7`, a self-test
/// option: no free block of 512 KiB or more), so every framebuffer is pieced together from
/// many runs: the kernel log says so, and the panel and the terminal's first rows are the same
/// pixels as in boot 3 (pages attached out of order would move rows).
fn fragmented_boot(p: &mut Phase<'_>, r: &mut Report, plain: &Seen) -> Result<(), String> {
    let seen = scaled_boot(p, r, (1920, 1200), 150, &["--append", "fragment=7"])?;
    let log = &seen.log;
    let fragmented = log.iter().any(|l| l.contains("mm: free memory fragmented"));
    let runs: Vec<usize> = log
        .iter()
        .filter_map(|l| {
            let (_, rest) = l.split_once("framebuffer in ")?;
            rest.split_whitespace().next()?.parse().ok()
        })
        .collect();
    r.check(fragmented, || {
        "fragmented: no `fragment=` line in the log".into()
    });
    r.check(!runs.is_empty() && runs.iter().all(|&n| n > 8), || {
        format!("fragmented: framebuffers not pieced (runs {runs:?})")
    });
    let (a, b) = (&plain.img, &seen.img);
    let h = a.h as i32;
    let panel = differ(a, b, 0, h - px(64, 150), px(400, 150), px(64, 150));
    r.check(panel == 0, || {
        format!("fragmented: {panel} panel pixels differ from the plain boot")
    });
    let c = seen.content;
    r.check(c == plain.content, || {
        format!(
            "fragmented: terminal at {c:?}, plain boot {:?}",
            plain.content
        )
    });
    let rows = differ(a, b, c.x, c.y, c.w, c.h / 4);
    r.check(rows == 0, || {
        format!("fragmented: {rows} terminal pixels differ from the plain boot")
    });
    Ok(())
}

pub fn run(rest: &[String], quiet: bool, out: &Path) -> Result<(Report, usize), String> {
    let disk = out.join("display.img");
    let _ = std::fs::remove_file(&disk);
    let mut p = Phase {
        rest,
        quiet,
        out,
        disk,
        bad: 0,
    };
    let mut r = Report::default();

    // 1. Live: 150 %, then 1920x1200, through the Settings UI; shut down.
    let mut s = p.boot(&[], true)?;
    let (f0, c0) = launch(&mut s, "sett", "settings: window shown", "Settings")?;
    let before = shot(&mut s, "display-01-100", out)?;
    if s.find_serial(", fixed mode").is_some() {
        crate::e2e_display_fixed::run(&mut p, &mut r, s, (c0.x, c0.y))?;
        let bad = p.bad;
        return Ok((r, bad));
    }
    // Sidebar entry 1 (Display); its rows are 38 px under a 71 px header at 100 %.
    click(&mut s, c0.x + 80, c0.y + 71 + 38)?;
    sleep(400);
    // The scale control's 150 % segment (middle of five, 290..320 px below the content top).
    let mark = s.position();
    click(&mut s, c0.x + 240 + 103 * 5 / 2, c0.y + 305)?;
    let changed = s.wait_serial(
        "compositor: display 1280x800 scale 150 %",
        Duration::from_secs(10),
    );
    r.check(changed.is_ok(), || "boot 1: scale 150 % not applied".into());
    // The settled window list may be logged before or after that line (and older lists may
    // still come first under TCG): take the first one with the new geometry.
    s.rewind(mark);
    let (mut f1, mut c1) = wait_window(&mut s, "Settings")?;
    while c1 == c0 {
        (f1, c1) = wait_window(&mut s, "Settings")?;
    }
    sleep(600);
    let after = shot(&mut s, "display-02-150", out)?;
    r.check(c1.w == 1200, || {
        format!("boot 1: Settings content {c1:?} (want 1200 wide: 800 logical)")
    });
    r.check(c1.y - f1.y == 57 && c0.y - f0.y == 38, || {
        format!("boot 1: title bar {} -> {} px", c0.y - f0.y, c1.y - f1.y)
    });
    let (i0, i1) = (launcher_icon(&before, 100), launcher_icon(&after, 150));
    r.check(i0 >= 12 && i1 * 10 >= i0 * 13 && i1 * 10 <= i0 * 17, || {
        format!("boot 1: panel launcher icon {i0} -> {i1} px wide (want ~1.5x)")
    });
    let t0 = ink_rows(&before, f0.x + 40, f0.y, 120, c0.y - f0.y);
    let t1 = ink_rows(&after, f1.x + 60, f1.y, 180, c1.y - f1.y);
    r.check(t0 > 5 && t1 * 10 >= t0 * 13 && t1 * 10 <= t0 * 18, || {
        format!("boot 1: title text height {t0} -> {t1} px (want ~1.5x)")
    });
    // Resolution: from the scale control, Shift+Tab to the list, open it, four entries down
    // (1280x800 -> 1440x900 -> 1680x1050 -> 1920x1080 -> 1920x1200), Enter.
    s.chord(&["shift", "tab"])?;
    sleep(100);
    s.chord(&["alt", "down"])?;
    sleep(300);
    for _ in 0..4 {
        s.chord(&["down"])?;
        sleep(60);
    }
    s.chord(&["ret"])?;
    let mark = s.position();
    let mode = s.wait_serial("compositor: mode 1920x1200", Duration::from_secs(10));
    s.rewind(mark);
    r.check(mode.is_ok(), || "boot 1: no switch to 1920x1200".into());
    sleep(1000);
    let big = shot(&mut s, "display-03-1920x1200", out)?;
    r.check((big.w, big.h) == (1920, 1200), || {
        format!("boot 1: screenshot {}x{} after the switch", big.w, big.h)
    });
    if (big.w, big.h) == (1920, 1200) {
        // The wallpaper reaches the far corner and the panel sits at the new bottom.
        r.check(luma(big.at(1915, 4)) > 120, || {
            "boot 1: top-right corner not painted".into()
        });
        let i2 = launcher_icon(&big, 150);
        r.check(i2 == i1, || {
            format!("boot 1: no panel at the new bottom (icon {i2} vs {i1} px)")
        });
    }
    // Shut down from the quick menu (its last item), on the new screen.
    s.refresh_screen();
    let (w, h) = (s.screen.0 as i32, s.screen.1 as i32);
    click(&mut s, w - px(8 + 6 + 19, 150), h - px(8 + 24, 150))?;
    sleep(400);
    s.chord(&["up"])?;
    sleep(100);
    let _ = s.chord(&["ret"]);
    let off = s.wait_serial("power off requested", Duration::from_secs(10));
    r.check(off.is_ok(), || "boot 1: no clean power off".into());
    sleep(800);
    p.finish(s, "1");
    let conf = p.read_conf().unwrap_or_else(|e| e);
    r.check(
        conf.contains("scale = 150") && conf.contains("resolution = 1920x1200"),
        || format!("desktop.conf after boot 1: {conf:?}"),
    );

    // 2. No options: back at 1920x1200 @ 150 %.
    let mut s = p.boot(&[], true)?;
    sleep(500);
    let img = shot(&mut s, "display-04-reboot", out)?;
    r.check((img.w, img.h) == (1920, 1200), || {
        format!("boot 2: screen {}x{}", img.w, img.h)
    });
    let log = p.finish(s, "2");
    let line = log
        .iter()
        .find(|l| l.contains(" apps, layout "))
        .cloned()
        .unwrap_or_default();
    r.check(
        line.contains("compositor: 1920x1200") && line.contains("scale 150 %"),
        || format!("boot 2 startup: {line:?}"),
    );

    // 3, 4. Booted in a mode and scale from the command line.
    let plain = scaled_boot(&mut p, &mut r, (1920, 1200), 150, &[])?;
    scaled_boot(&mut p, &mut r, (2560, 1600), 200, &[])?;
    // 5. Fragmented memory: pieced framebuffers.
    fragmented_boot(&mut p, &mut r, &plain)?;
    let bad = p.bad;
    Ok((r, bad))
}
