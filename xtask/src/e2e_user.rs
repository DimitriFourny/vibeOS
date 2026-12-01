//! `cargo xtask e2e`, userspace phase: boots with `ugfx` (init starts `/bin/gfxdemo` with the
//! display and input handles) and checks, through screendumps and the serial log:
//!
//! * the scene is on screen: wallpaper gradient, panels, rendered text, tiles, the ball;
//! * hover: the tile under the injected pointer is highlighted, neighbours are not;
//! * clicks (all buttons, corners included) reach the program with exact coordinates, the
//!   kernel's tracked cursor is at the same place, and markers are drawn there;
//! * a burst of 100 pointer packets arrives without loss;
//! * typed keys (shift, backspace, enter) are echoed into the text panel;
//! * the animation moves, stops when paused (Tab), and Esc clears text and markers;
//! * take-over: F12 makes the program exit with an error; the kernel hides the cursor of the
//!   dead controller, init restarts the program, and the new instance draws and tracks the
//!   pointer again.
//!
//! Geometry comes from the program's `ugfx: rect ...` log lines; colours are mirrored from
//! `user/gfxdemo/src/scene.rs` (opaque, so screen pixels match exactly).

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use crate::e2e::{Image, Report, shot};
use crate::screenshot::Session;

const ACCENT: u32 = 0x3d7eff;
const TILE: u32 = 0xd9e0ec;
const MARKER_LEFT: u32 = 0xff2d78;
const MARKER_RIGHT: u32 = 0x22c55e;
const MARKER_MIDDLE: u32 = 0xf5b300;
const BALL: u32 = 0xff9f1c;
const WALL_TOP: u32 = 0x2a3a6e;
const WALL_BOTTOM: u32 = 0x0e1a2c;

#[derive(Clone, Copy, Debug)]
struct R {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

impl R {
    fn center(&self) -> (u32, u32) {
        (self.x + self.w / 2, self.y + self.h / 2)
    }
}

fn parse_rects(log: &[String]) -> HashMap<String, R> {
    let mut m = HashMap::new();
    for l in log {
        let Some(rest) = l.split("ugfx: rect ").nth(1) else {
            continue;
        };
        let f: Vec<&str> = rest.split_whitespace().collect();
        if f.len() != 3 {
            continue;
        }
        let xy: Vec<u32> = f[1].split(',').filter_map(|v| v.parse().ok()).collect();
        let wh: Vec<u32> = f[2].split('x').filter_map(|v| v.parse().ok()).collect();
        if xy.len() == 2 && wh.len() == 2 {
            m.insert(
                f[0].to_string(),
                R {
                    x: xy[0],
                    y: xy[1],
                    w: wh[0],
                    h: wh[1],
                },
            );
        }
    }
    m
}

fn near(a: u32, b: u32, tol: i32) -> bool {
    (0..3).all(|k| {
        let (x, y) = ((a >> (8 * k)) & 0xff, (b >> (8 * k)) & 0xff);
        (x as i32 - y as i32).abs() <= tol
    })
}

fn luma(c: u32) -> u32 {
    (((c >> 16) & 0xff) * 299 + ((c >> 8) & 0xff) * 587 + (c & 0xff) * 114) / 1000
}

/// Pixels darker than panel text would be (text rendering present).
fn dark_pixels(img: &Image, r: R) -> u32 {
    let mut n = 0;
    for y in r.y..(r.y + r.h).min(img.h) {
        for x in r.x..(r.x + r.w).min(img.w) {
            if luma(img.at(x, y)) < 110 {
                n += 1;
            }
        }
    }
    n
}

/// Pixels in the `sz x sz` block centred at `(cx, cy)` that are not exactly `want`.
fn block_mismatch(img: &Image, cx: u32, cy: u32, sz: u32, want: u32) -> u32 {
    let mut bad = 0;
    for y in cy - sz / 2..cy + sz / 2 {
        for x in cx - sz / 2..cx + sz / 2 {
            if img.at(x, y) != want {
                bad += 1;
            }
        }
    }
    bad
}

/// Leftmost x of the ball on the track's centre row.
fn ball_x(img: &Image, track: R) -> Option<u32> {
    let y = track.y + track.h / 2;
    (track.x..track.x + track.w).find(|&x| img.at(x, y) == BALL)
}

fn sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

pub fn run(s: &mut Session, out: &Path) -> Result<Report, String> {
    let mut r = Report::default();
    let (w, h) = s.screen;
    let log = s.serial_lines();
    let rects = parse_rects(&log);
    let get = |n: &str| {
        rects
            .get(n)
            .copied()
            .ok_or_else(|| format!("gfxdemo did not log its '{n}' rectangle"))
    };
    let (header, clock, stats, text, grid, track) = (
        get("header")?,
        get("clock")?,
        get("stats")?,
        get("text")?,
        get("grid")?,
        get("track")?,
    );
    let (t0, tl) = (get("tile0")?, get("tile_last")?);
    let (cols, rows) = log
        .iter()
        .find_map(|l| l.split("ugfx: tiles ").nth(1).map(str::to_string))
        .and_then(|v| {
            let (c, r) = v.trim().split_once('x')?;
            Some((c.parse::<u32>().ok()?, r.parse::<u32>().ok()?))
        })
        .ok_or("gfxdemo did not log its tile grid")?;
    let tile = |i: u32| R {
        x: t0.x + (i % cols) * (tl.x - t0.x) / (cols - 1),
        y: t0.y + (i / cols) * (tl.y - t0.y) / (rows - 1),
        w: t0.w,
        h: t0.h,
    };

    // A plain framebuffer (`--gpu ramfb`, or GOP under `--uefi`) has no hardware cursor:
    // the kernel neither tracks nor resets one, so those two checks change (see below).
    let hw_cursor = s.find_serial("no hardware cursor").is_none();

    // 1. The scene.
    sleep(200);
    let img = shot(s, "ugfx-start", out)?;
    r.check((img.w, img.h) == (w, h), || {
        format!("screendump is {}x{}, display {w}x{h}", img.w, img.h)
    });
    let (a, b) = (img.at(3, 3), img.at(3, h - 4));
    r.check(near(a, WALL_TOP, 8) && near(b, WALL_BOTTOM, 8), || {
        format!("wallpaper gradient: top {a:06x} (want ~{WALL_TOP:06x}), bottom {b:06x} (want ~{WALL_BOTTOM:06x})")
    });
    for i in 0..cols * rows {
        let (cx, cy) = tile(i).center();
        let bad = block_mismatch(&img, cx, cy, 20, TILE);
        r.check(bad == 0, || {
            format!("start: tile {i} centre not {TILE:06x} ({bad} px)")
        });
    }
    let gap = img.at(t0.x + t0.w + 4, t0.y + t0.h / 2);
    r.check(luma(gap) > 215, || {
        format!("panel background between tiles is {gap:06x}")
    });
    for (name, rect, min) in [
        ("header", header, 800),
        ("clock", clock, 300),
        ("stats", stats, 300),
    ] {
        let n = dark_pixels(&img, rect);
        r.check(n >= min, || {
            format!("{name} panel: only {n} text pixels (want >= {min})")
        });
    }
    let n = dark_pixels(&img, text);
    r.check(n == 0, || {
        format!("text area not empty at start ({n} dark pixels)")
    });
    r.check(ball_x(&img, track).is_some(), || {
        "no ball on the track".into()
    });
    let _ = grid;

    // 2. Hover highlight follows the pointer.
    let hov = cols + 2;
    let (hx, hy) = tile(hov).center();
    s.move_to(hx, hy)?;
    let l = s.wait_serial("ugfx: pointer", Duration::from_secs(10))?;
    r.check(l.ends_with(&format!("ugfx: pointer {hx},{hy}")), || {
        format!("move to {hx},{hy}: gfxdemo saw \"{l}\"")
    });
    sleep(150);
    let img = shot(s, "ugfx-hover", out)?;
    let bad = block_mismatch(&img, hx, hy, 30, ACCENT);
    r.check(bad == 0, || {
        format!("hovered tile {hov} not highlighted ({bad} px)")
    });
    for i in [hov - 1, hov + 1, hov - cols, hov + cols] {
        let (cx, cy) = tile(i).center();
        let bad = block_mismatch(&img, cx, cy, 20, TILE);
        r.check(bad == 0, || {
            format!("tile {i} next to the hovered one changed ({bad} px)")
        });
    }

    // 3. Clicks with every button, corners included; the kernel-tracked cursor agrees.
    let clicks = [
        (hx, hy, "left", MARKER_LEFT, 0x110),
        (0, 0, "left", MARKER_LEFT, 0x110),
        (w - 1, h - 1, "right", MARKER_RIGHT, 0x111),
        (12, h / 2, "right", MARKER_RIGHT, 0x111),
        (w / 2, 12, "middle", MARKER_MIDDLE, 0x112),
        (w - 12, h / 2 + 3, "left", MARKER_LEFT, 0x110),
    ];
    for &(x, y, btn, _, code) in &clicks {
        s.move_to(x, y)?;
        let l = s.wait_serial("ugfx: pointer", Duration::from_secs(10))?;
        r.check(l.ends_with(&format!("ugfx: pointer {x},{y}")), || {
            format!("move to {x},{y}: gfxdemo saw \"{l}\"")
        });
        s.button(btn, true)?;
        s.button(btn, false)?;
        let l = s.wait_serial("ugfx: click", Duration::from_secs(10))?;
        // Without a hardware cursor nothing tracks the pointer in the kernel.
        let ok = if hw_cursor {
            l.ends_with(&format!(
                "ugfx: click {code:#x} at {x},{y} (kernel cursor {x},{y})"
            ))
        } else {
            l.contains(&format!("ugfx: click {code:#x} at {x},{y} (kernel cursor "))
        };
        r.check(ok, || {
            format!("{btn} click at {x},{y}: gfxdemo saw \"{l}\"")
        });
    }
    sleep(150);
    let img = shot(s, "ugfx-click", out)?;
    for &(x, y, btn, color, _) in &clicks {
        let got = img.at(x, y);
        r.check(got == color, || {
            format!("{btn} marker at {x},{y}: centre is {got:06x}, want {color:06x}")
        });
        if x + 8 < w {
            let ring = img.at(x + 8, y);
            r.check(ring == 0xffffff, || {
                format!("marker ring at {},{y} is {ring:06x}", x + 8)
            });
        }
    }

    // 4. A burst of 100 pointer packets: none lost.
    let before = s.serial_lines().len();
    for i in 0..100 {
        s.move_to(300 + i, 500 + i % 40)?;
    }
    s.wait_serial("ugfx: pointer 399,519", Duration::from_secs(10))?;
    let got = s.serial_lines()[before..]
        .iter()
        .filter(|l| l.contains("ugfx: pointer "))
        .count();
    r.check(got == 100, || {
        format!("burst of 100 pointer packets: gfxdemo saw {got}")
    });

    // 5. Keys are echoed.
    s.type_text("Hello e2e")?;
    s.wait_serial("ugfx: text \"Hello e2e\"", Duration::from_secs(10))?;
    s.chord(&["backspace"])?;
    s.wait_serial("ugfx: text \"Hello e2\"", Duration::from_secs(10))?;
    s.chord(&["ret"])?;
    s.type_text("ok!")?;
    s.wait_serial("ugfx: text \"Hello e2\\nok!\"", Duration::from_secs(10))?;
    let log = s.serial_lines();
    for code in [35, 18, 38, 24, 14, 28, 2] {
        let want = format!("ugfx: key {code} down");
        r.check(log.iter().any(|l| l.ends_with(&want)), || {
            format!("no \"{want}\" in the log")
        });
    }
    sleep(150);
    let img = shot(s, "ugfx-text", out)?;
    let n = dark_pixels(&img, text);
    r.check(n >= 300, || {
        format!("typed text not drawn ({n} dark pixels in the text area)")
    });

    // 6. The animation runs at display pace, and stops when paused.
    let a = ball_x(&img, track);
    sleep(300);
    let img = shot(s, "ugfx-anim", out)?;
    let b = ball_x(&img, track);
    r.check(a.is_some() && b.is_some() && a != b, || {
        format!("ball did not move: {a:?} -> {b:?}")
    });
    s.chord(&["tab"])?;
    s.wait_serial("ugfx: animation paused", Duration::from_secs(10))?;
    sleep(150);
    let a = ball_x(&shot(s, "ugfx-paused", out)?, track);
    sleep(400);
    let b = ball_x(&shot(s, "ugfx-paused2", out)?, track);
    r.check(a.is_some() && a == b, || {
        format!("paused ball moved: {a:?} -> {b:?}")
    });
    s.chord(&["tab"])?;
    s.wait_serial("ugfx: animation running", Duration::from_secs(10))?;

    // 7. Esc clears text and markers.
    s.chord(&["esc"])?;
    s.wait_serial("ugfx: cleared", Duration::from_secs(10))?;
    sleep(150);
    let img = shot(s, "ugfx-cleared", out)?;
    let n = dark_pixels(&img, text);
    r.check(n == 0, || {
        format!("text area not cleared ({n} dark pixels)")
    });
    for &(x, y, btn, color, _) in &clicks {
        let got = img.at(x, y);
        r.check(got != color, || {
            format!("{btn} marker at {x},{y} not cleared")
        });
    }
    let (hx2, hy2) = tile(hov).center();
    let still = img.at(hx2, hy2);
    r.check(still == TILE, || {
        format!("tile {hov} still highlighted ({still:06x}) after the pointer left")
    });

    // 8. Take-over after a crash.
    s.chord(&["f12"])?;
    s.wait_serial("ugfx: exiting with 3", Duration::from_secs(10))?;
    if hw_cursor {
        let l = s.wait_serial("display: controller pid", Duration::from_secs(10))?;
        r.check(l.contains("cursor hidden, tracking off"), || {
            format!("kernel did not reset the dead controller's cursor: \"{l}\"")
        });
    }
    let mark = s.position();
    s.wait_serial(
        "init: /bin/gfxdemo exited with 3, restarting",
        Duration::from_secs(10),
    )?;
    s.wait_serial("ugfx: ready", Duration::from_secs(20))?;
    if !hw_cursor {
        // No cursor was shown or tracked, so there is nothing to reset (and no log line).
        let reset = s.serial_lines()[mark..]
            .iter()
            .any(|l| l.contains("display: controller pid"));
        r.check(!reset, || {
            "cursor reset logged without a hardware cursor".into()
        });
    }
    sleep(200);
    let img = shot(s, "ugfx-restarted", out)?;
    for i in 0..cols * rows {
        let (cx, cy) = tile(i).center();
        let bad = block_mismatch(&img, cx, cy, 20, TILE);
        r.check(bad == 0, || {
            format!("restarted: tile {i} centre not {TILE:06x} ({bad} px)")
        });
    }
    r.check(ball_x(&img, track).is_some(), || {
        "restarted: no ball".into()
    });
    let (x, y) = (w / 2 + 7, 14);
    s.move_to(x, y)?;
    s.wait_serial(&format!("ugfx: pointer {x},{y}"), Duration::from_secs(10))?;
    s.button("left", true)?;
    s.button("left", false)?;
    let l = s.wait_serial("ugfx: click", Duration::from_secs(10))?;
    let ok = if hw_cursor {
        l.ends_with(&format!(
            "ugfx: click 0x110 at {x},{y} (kernel cursor {x},{y})"
        ))
    } else {
        l.contains(&format!("ugfx: click 0x110 at {x},{y} (kernel cursor "))
    };
    r.check(ok, || {
        format!("restarted instance: click saw \"{l}\"")
    });
    Ok(r)
}
