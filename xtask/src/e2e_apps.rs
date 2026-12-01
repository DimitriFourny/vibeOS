//! `cargo xtask e2e`, apps phase: boots the desktop with `wmlog` and drives the Calculator
//! and the System Monitor like a user, checking their serial echo, the compositor's window
//! reports and screen pixels:
//!
//! * Calculator: opens from the launcher, renders; typed expressions evaluate exactly
//!   (`12*3+4 = 40`, `0.1+0.2 = 0.3`); clicking keypad keys works (`7 × 6 = 42`); an error is
//!   reported and drawn in the danger colour; copy and paste of a result go through the
//!   compositor's clipboard; clicking a history entry reuses its value; Alt+F4 closes it.
//! * System Monitor (`--trace`): samples periodically, shows a spinning process as ~100 % CPU
//!   in its graph (teal pixels) and at the top of the CPU-sorted table; header clicks sort,
//!   typing filters; **no sample at all while minimized**, one right after restoring; the
//!   process exits when its window closes. Opened again from the launcher (which grants it
//!   the `process` capability of `apps.conf`), its "End process" button ends the spinner.
//!
//! Screenshots: `target/e2e/apps-*.png`.

use std::path::Path;
use std::time::{Duration, Instant};

use crate::e2e::{Image, Report, shot};
use crate::screenshot::Session;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct R {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

#[derive(Clone, Debug)]
struct Win {
    title: String,
    frame: R,
    content: R,
    focused: bool,
    minimized: bool,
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

/// `compositor: window c1w1 "Title" frame X,Y WxH content X,Y WxH Normal focused`
fn parse_win(line: &str) -> Option<Win> {
    let rest = line.split("compositor: window ").nth(1)?;
    let q0 = rest.find('"')?;
    let q1 = q0 + 1 + rest[q0 + 1..].find('"')?;
    let f: Vec<&str> = rest[q1 + 1..].split_whitespace().collect();
    if f.len() < 7 || f[0] != "frame" || f[3] != "content" {
        return None;
    }
    Some(Win {
        title: rest[q0 + 1..q1].to_string(),
        frame: parse_rect(f[1], f[2])?,
        content: parse_rect(f[4], f[5])?,
        focused: f[7..].contains(&"focused"),
        minimized: f[7..].contains(&"minimized"),
    })
}

/// Reads `wmlog` reports until one satisfies `pred` (10 s max); returns its windows.
fn wait_wins(
    s: &mut Session,
    what: &str,
    pred: impl Fn(&[Win]) -> bool,
) -> Result<Vec<Win>, String> {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        let left = end.saturating_duration_since(Instant::now());
        let head = s
            .wait_serial("compositor: windows ", left)
            .map_err(|e| format!("{what}: {e}"))?;
        let n: usize = head
            .split("compositor: windows ")
            .nth(1)
            .and_then(|r| r.split_whitespace().next())
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mut wins = Vec::new();
        for _ in 0..n {
            let l = s.wait_serial("compositor: window c", Duration::from_secs(2))?;
            wins.extend(parse_win(&l));
        }
        if pred(&wins) {
            return Ok(wins);
        }
    }
}

fn find<'a>(wins: &'a [Win], title: &str) -> Option<&'a Win> {
    wins.iter().find(|w| w.title == title)
}

fn sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

fn click(s: &mut Session, x: i32, y: i32) -> Result<(), String> {
    s.move_to(x as u32, y as u32)?;
    sleep(40);
    s.button("left", true)?;
    sleep(40);
    s.button("left", false)?;
    sleep(40);
    Ok(())
}

/// Pixels of `r` for which `f(r, g, b)` holds.
fn count(img: &Image, r: R, f: impl Fn(u32, u32, u32) -> bool) -> u32 {
    let mut n = 0;
    for y in r.y.max(0)..(r.y + r.h).min(img.h as i32) {
        for x in r.x.max(0)..(r.x + r.w).min(img.w as i32) {
            let c = img.at(x as u32, y as u32);
            if f((c >> 16) & 0xff, (c >> 8) & 0xff, c & 0xff) {
                n += 1;
            }
        }
    }
    n
}

/// Tallest vertical run of "teal" pixels inside any 3-pixel-wide column band of `r`: rows
/// with teal in the band, allowing gaps of at most 2 rows (an anti-aliased steep line).
fn tallest_teal_band(img: &Image, r: R) -> i32 {
    let teal = |c: u32| {
        let (r, g, b) = ((c >> 16) & 0xff, (c >> 8) & 0xff, c & 0xff);
        g > r + 40 && b > r + 30
    };
    let mut best = 0;
    for x0 in (r.x.max(0)..(r.x + r.w).min(img.w as i32 - 3)).step_by(2) {
        let (mut start, mut last) = (None::<i32>, i32::MIN);
        for y in r.y.max(0)..(r.y + r.h).min(img.h as i32) {
            if !(x0..x0 + 3).any(|x| teal(img.at(x as u32, y as u32))) {
                continue;
            }
            match start {
                Some(s0) if y - last <= 3 => best = best.max(y - s0),
                _ => start = Some(y),
            }
            last = y;
        }
    }
    best
}

/// Serial lines containing `pat`.
fn lines_with(s: &Session, pat: &str) -> usize {
    s.serial_lines().iter().filter(|l| l.contains(pat)).count()
}

/// The last serial line containing `pat`.
fn last_with(s: &Session, pat: &str) -> Option<String> {
    s.serial_lines().into_iter().rev().find(|l| l.contains(pat))
}

/// `... cpu 97 % ...` of a monitor trace line.
fn trace_cpu(line: &str) -> Option<u32> {
    line.split(" cpu ")
        .nth(1)?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

pub fn run(s: &mut Session, out: &Path) -> Result<Report, String> {
    let mut r = Report::default();
    sleep(300);
    let empty = shot(s, "apps-01-desktop", out)?;
    calculator(s, out, &mut r, &empty)?;
    monitor(s, out, &mut r)?;
    let panics = s
        .serial_lines()
        .iter()
        .filter(|l| l.contains("panic"))
        .count();
    r.check(panics == 0, || format!("{panics} panics in the log"));
    Ok(r)
}

fn calculator(s: &mut Session, out: &Path, r: &mut Report, empty: &Image) -> Result<(), String> {
    s.chord(&["alt", "f1"])?;
    wait_wins(s, "launcher", |_| true)?;
    sleep(200);
    s.type_text("calc")?;
    s.chord(&["ret"])?;
    s.wait_serial("calc: window shown", Duration::from_secs(10))?;
    let wins = wait_wins(s, "calculator maps", |w| {
        find(w, "Calculator").is_some_and(|w| w.focused)
    })?;
    let win = find(&wins, "Calculator")
        .cloned()
        .ok_or("no Calculator window")?;
    let c = win.content;
    sleep(300);
    let first = shot(s, "apps-02-calc", out)?;
    let differs = count(&first, c, |_, _, _| true) as f64;
    let same = {
        let mut n = 0u32;
        for y in c.y..c.y + c.h {
            for x in c.x..c.x + c.w {
                if first.at(x as u32, y as u32) == empty.at(x as u32, y as u32) {
                    n += 1;
                }
            }
        }
        n as f64
    };
    r.check(same / differs < 0.2, || {
        format!(
            "calculator content: {:.0}% still wallpaper",
            same / differs * 100.0
        )
    });
    // The `=` key is the accent: a solid teal block at the keypad's bottom right.
    let eq = count(
        &first,
        R {
            x: c.x + c.w - 330,
            y: c.y + c.h - 70,
            w: 80,
            h: 60,
        },
        |r, g, b| g > r + 60 && b > r + 50,
    );
    r.check(eq > 1500, || {
        format!("no accent '=' key ({eq} teal pixels)")
    });

    // Keyboard.
    s.type_text("12*3+4")?;
    s.chord(&["ret"])?;
    s.wait_serial("calc: 12\u{d7}3+4 = 40", Duration::from_secs(5))?;
    s.type_text("0.1+0.2")?;
    s.chord(&["ret"])?;
    s.wait_serial("calc: 0.1+0.2 = 0.3", Duration::from_secs(5))?;
    // The keypad: 7 x 6 = (4 x 5 grid under a 48 px toolbar, a 112 px display and gaps).
    let (kx, ky) = (c.x + 14, c.y + 178);
    let (kw, kh) = ((c.w - 250 - 28 - 24) / 4, (c.h - 178 - 14 - 32) / 5);
    let key = |col: i32, row: i32| (kx + col * (kw + 8) + kw / 2, ky + row * (kh + 8) + kh / 2);
    for (col, row) in [(0, 1), (3, 1), (2, 2), (3, 4)] {
        let (x, y) = key(col, row);
        click(s, x, y)?;
        sleep(60);
    }
    s.wait_serial("calc: 7\u{d7}6 = 42", Duration::from_secs(5))?;
    // Copy the result, clear, paste it back and continue.
    s.chord(&["ctrl", "c"])?;
    sleep(150);
    s.chord(&["esc"])?;
    s.chord(&["ctrl", "v"])?;
    sleep(200);
    s.type_text("+1")?;
    s.chord(&["ret"])?;
    s.wait_serial("calc: 42+1 = 43", Duration::from_secs(5))?;
    // An error: message on the serial echo and red text in the display.
    s.type_text("1/0")?;
    s.chord(&["ret"])?;
    s.wait_serial("calc: 1\u{f7}0 = error", Duration::from_secs(5))?;
    sleep(250);
    let err = shot(s, "apps-03-calc-error", out)?;
    let display = R {
        x: c.x + 14,
        y: c.y + 56,
        w: c.w - 250 - 28,
        h: 112,
    };
    let red = count(&err, display, |r, g, b| r > g + 70 && r > b + 40);
    r.check(red > 150, || {
        format!("error text not drawn in red ({red} pixels)")
    });
    // History holds the four results: its panel has dark text in several rows.
    let hist = R {
        x: c.x + c.w - 240,
        y: c.y + 100,
        w: 230,
        h: 220,
    };
    let ink = count(&err, hist, |r, g, b| r + g + b < 3 * 110);
    r.check(ink > 200, || {
        format!("history tape looks empty ({ink} dark pixels)")
    });
    // Clicking the newest history entry (43) starts a new expression with it.
    click(s, c.x + c.w - 125, c.y + 124)?;
    sleep(100);
    s.type_text("*2")?;
    s.chord(&["ret"])?;
    s.wait_serial("calc: 43\u{d7}2 = 86", Duration::from_secs(5))?;
    s.chord(&["alt", "f4"])?;
    wait_wins(s, "calculator closes", |w| find(w, "Calculator").is_none())?;
    Ok(())
}

fn monitor(s: &mut Session, out: &Path, r: &mut Report) -> Result<(), String> {
    s.serial_line("run /bin/monitor --trace &")?;
    let job = s.wait_serial("] /bin/monitor", Duration::from_secs(5))?;
    let mon_pid: u64 = job
        .split('[')
        .nth(1)
        .and_then(|t| t.split(']').next())
        .and_then(|p| p.trim().parse().ok())
        .ok_or_else(|| format!("no pid in {job:?}"))?;
    s.wait_serial("monitor: window shown", Duration::from_secs(10))?;
    let wins = wait_wins(s, "monitor maps", |w| find(w, "System Monitor").is_some())?;
    let win = find(&wins, "System Monitor")
        .cloned()
        .ok_or("no monitor window")?;
    let c = win.content;
    s.wait_serial("monitor: sample 3 ", Duration::from_secs(6))?;
    // The per-core graphs before any load (the load check below must not pass on them).
    let cores = R {
        x: c.x + 16,
        y: c.y + 250,
        w: c.w - 32,
        h: 230,
    };
    let idle_rise = tallest_teal_band(&shot(s, "apps-04a-monitor-idle", out)?, cores);
    // Load: one spinning process.
    s.serial_line("run /bin/tests child:spin &")?;
    let job = s.wait_serial("] /bin/tests", Duration::from_secs(5))?;
    let spin_pid: u64 = job
        .split('[')
        .nth(1)
        .and_then(|t| t.split(']').next())
        .and_then(|p| p.trim().parse().ok())
        .ok_or_else(|| format!("no pid in {job:?}"))?;
    let before = lines_with(s, "monitor: sample ");
    let end = Instant::now() + Duration::from_secs(8);
    while lines_with(s, "monitor: sample ") < before + 4 && Instant::now() < end {
        sleep(100);
    }
    let line = last_with(s, "monitor: sample ").unwrap_or_default();
    let cpus = s
        .serial_lines()
        .iter()
        .find_map(|l| {
            l.split("smp: ")
                .nth(1)?
                .split_whitespace()
                .next()?
                .parse::<u32>()
                .ok()
        })
        .unwrap_or(1);
    let cpu = trace_cpu(&line).unwrap_or(0);
    let want = 100 / cpus - 100 / cpus / 5; // one CPU busy, 20 % slack
    r.check(cpu >= want, || {
        format!("spinner shows as {cpu} % CPU on {cpus} CPU(s): {line}")
    });
    r.check(line.contains("top tests"), || {
        format!("the spinner is not first by CPU: {line}")
    });
    sleep(300);
    let img = shot(s, "apps-04-monitor-load", out)?;
    let graph = R {
        x: c.x + 16,
        y: c.y + 60,
        w: c.w * 57 / 100,
        h: 250,
    };
    let teal = count(&img, graph, |r, g, b| g > r + 40 && b > r + 30);
    // The machine graph rises only to 1/cpus (a line 12 % up with 8 CPUs), so check the busy
    // core's own graph in the "Processors" card instead: it jumps from 0 to 100 %, a near
    // vertical line over more than half its 46-pixel height (the spinner shares a single CPU
    // with the monitor itself), whatever the CPU count. Idle cores draw flat lines (a few
    // pixels of height at most; with one CPU the boot activity already shows as a small step,
    // hence the comparison with the idle shot).
    let rise = tallest_teal_band(&img, cores);
    eprintln!("xtask: busy core graph rise {rise} px (idle {idle_rise} px), {cpus} CPU(s)");
    r.check(rise >= 25 && rise >= idle_rise + 10, || {
        format!(
            "no core graph shows the busy CPU (tallest teal rise {rise} px, want 25 and 10 more than idle {idle_rise} px; CPU graph {teal} teal pixels)"
        )
    });

    // Processes tab: header click sorts, typing filters.
    click(s, c.x + 148, c.y + 25)?;
    sleep(400);
    click(s, c.x + 40, c.y + 112)?; // "Name" header
    let l = s.wait_serial("monitor: sort Name asc", Duration::from_secs(5))?;
    r.check(l.contains("top compositor"), || format!("name sort: {l}"));
    click(s, c.x + 150, c.y + 70)?; // filter field
    s.type_text("tes")?;
    let l = s.wait_serial("monitor: filter \"tes\"", Duration::from_secs(5))?;
    r.check(l.contains("rows 1 top tests"), || format!("filter: {l}"));
    click(s, c.x + 100, c.y + 142)?; // the only row
    s.wait_serial(
        &format!("monitor: selected pid {spin_pid}"),
        Duration::from_secs(5),
    )?;
    sleep(1200);
    shot(s, "apps-05-monitor-processes", out)?;

    // Minimized: no sampling at all; restored: sampling resumes at once.
    click(s, win.frame.x + win.frame.w - 96, win.frame.y + 18)?;
    wait_wins(s, "monitor minimizes", |w| {
        find(w, "System Monitor").is_some_and(|w| w.minimized)
    })?;
    sleep(300);
    let n0 = lines_with(s, "monitor: sample ");
    sleep(3500);
    let n1 = lines_with(s, "monitor: sample ");
    r.check(n1 == n0, || format!("{} samples while minimized", n1 - n0));
    s.keys(&["alt"], true)?;
    sleep(40);
    s.chord(&["tab"])?;
    sleep(100);
    s.keys(&["alt"], false)?;
    wait_wins(s, "monitor restored", |w| {
        find(w, "System Monitor").is_some_and(|w| !w.minimized)
    })?;
    let end = Instant::now() + Duration::from_millis(1500);
    while lines_with(s, "monitor: sample ") == n1 && Instant::now() < end {
        sleep(50);
    }
    r.check(lines_with(s, "monitor: sample ") > n1, || {
        "no sample right after restoring".into()
    });

    s.chord(&["alt", "f4"])?;
    wait_wins(s, "monitor closes", |w| find(w, "System Monitor").is_none())?;
    // The shell reports finished background jobs before its next prompt.
    sleep(300);
    s.serial_line("echo reap")?;
    let gone = s.wait_serial(
        &format!("[{mon_pid}] /bin/monitor done (0)"),
        Duration::from_secs(5),
    );
    r.check(gone.is_ok(), || {
        "the monitor process did not exit after its window closed".into()
    });

    // From the launcher the monitor gets the `process` capability: "End process" ends the
    // spinner (a job of the serial shell, which then reports it killed).
    s.chord(&["alt", "f1"])?;
    wait_wins(s, "launcher", |_| true)?;
    sleep(200);
    s.type_text("monitor")?;
    s.chord(&["ret"])?;
    s.wait_serial("monitor: window shown", Duration::from_secs(10))?;
    let wins = wait_wins(s, "monitor maps again", |w| {
        find(w, "System Monitor").is_some_and(|w| w.focused)
    })?;
    let c = find(&wins, "System Monitor")
        .ok_or("no monitor window")?
        .content;
    sleep(300);
    click(s, c.x + 148, c.y + 25)?; // Processes tab
    sleep(400);
    click(s, c.x + 150, c.y + 70)?; // filter field
    s.type_text("tes")?;
    sleep(1200);
    click(s, c.x + 100, c.y + 142)?; // the only row: the spinner
    sleep(300);
    shot(s, "apps-06-monitor-end", out)?;
    click(s, c.x + c.w - 70, c.y + 70)?; // "End process", right end of the filter row
    let ended = s.wait_serial(
        &format!("monitor: ended pid {spin_pid}"),
        Duration::from_secs(5),
    );
    r.check(ended.is_ok(), || {
        "End process did not end the selected process".into()
    });
    sleep(300);
    s.serial_line("echo reap")?;
    let reaped = s.wait_serial(
        &format!("[{spin_pid}] /bin/tests done (-9)"),
        Duration::from_secs(5),
    );
    r.check(reaped.is_ok(), || {
        "the shell did not see its job killed".into()
    });
    s.chord(&["alt", "f4"])?;
    wait_wins(s, "monitor closes again", |w| {
        find(w, "System Monitor").is_none()
    })?;
    Ok(())
}
