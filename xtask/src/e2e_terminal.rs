//! `cargo xtask e2e`, terminal phase: boots the desktop with `wmlog` and drives the Terminal
//! app (`/bin/terminal` running `/bin/sh`) like a user:
//!
//! * it opens from the launcher; its window maps focused with the shell's title;
//! * the prompt and a command's output are rendered: the terminal's text model (dumped to
//!   the serial log with Ctrl+Shift+F11) holds them, and the pixels of exactly those cells
//!   show text (dark on the light scheme) while the rows below stay blank;
//! * line editing (cursor keys, Home) and history (Up) produce the edited command;
//! * Tab completes a path;
//! * Ctrl-C interrupts a running foreground job, a line typed ahead behind it does not run,
//!   and the prompt comes back;
//! * a burst of several MB of output is absorbed while the pointer keeps moving, and the
//!   prompt is back afterwards;
//! * a pipeline of builtins prints through; after `cd`, a child process writes a file by a
//!   relative path into the new working directory (the environment is inherited); a script
//!   written there runs by its name with an argument (`./hello.sh world`: `$1`);
//! * `exit` closes the window and the program exits with 0;
//! * on the serial console, Ctrl-C (the byte 0x03) follows the terminal's rule: delivered
//!   to a program that catches it, the end of one that does not (status 130);
//! * the log holds no panic, protocol error or kernel warning.
//!
//! Screenshots: `target/e2e/term-*.png`.

use std::path::Path;
use std::time::Duration;

use crate::e2e::{Image, Report, shot};
use crate::screenshot::Session;

#[derive(Clone, Copy, Debug)]
struct R {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

/// The terminal window from `compositor: window c.. "<title>" frame X,Y WxH content X,Y WxH ...`.
fn find_window(lines: &[String], title_prefix: &str) -> Option<(R, bool)> {
    let l = lines
        .iter()
        .rev()
        .find(|l| l.contains("compositor: window c") && l.contains(&format!("\"{title_prefix}")))?;
    let rest = l.split("\" ").nth(1)?;
    let f: Vec<&str> = rest.split_whitespace().collect();
    let (x, y) = f.get(4)?.split_once(',')?;
    let (w, h) = f.get(5)?.split_once('x')?;
    Some((
        R {
            x: x.parse().ok()?,
            y: y.parse().ok()?,
            w: w.parse().ok()?,
            h: h.parse().ok()?,
        },
        f.contains(&"focused"),
    ))
}

/// A fresh scratch data disk (`/data`) for the phase.
pub fn prepare_disk(out: &Path) -> Result<String, String> {
    let p = out.join("terminal-disk.img");
    let mut fs = vibe_fs::host::create_image(&p, 32 << 20)?;
    fs.sync().map_err(|e| e.to_string())?;
    Ok(p.display().to_string())
}

fn sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

/// Asks the terminal for its visible text (Ctrl+Shift+F11) and returns the rows.
fn dump(s: &mut Session) -> Result<Vec<String>, String> {
    s.chord(&["ctrl", "shift", "f11"])?;
    s.wait_serial("terminal: end of screen", Duration::from_secs(5))?;
    let lines = s.serial_lines();
    let end = lines
        .iter()
        .rposition(|l| l.contains("terminal: end of screen"))
        .ok_or("no dump")?;
    let mut rows = Vec::new();
    for l in lines[..end].iter().rev() {
        match l.split_once("terminal: row ") {
            Some((_, r)) => rows.push(r.split_once('|').map_or("", |x| x.1).to_string()),
            None => break,
        }
    }
    rows.reverse();
    Ok(rows)
}

/// Pixels of `r` that are not the terminal background `bg` (text, cursor).
fn ink(img: &Image, r: R, bg: u32) -> u32 {
    let mut n = 0;
    for y in r.y.max(0)..(r.y + r.h).min(img.h as i32) {
        for x in r.x.max(0)..(r.x + r.w).min(img.w as i32) {
            if img.at(x as u32, y as u32) != bg {
                n += 1;
            }
        }
    }
    n
}

/// Cell geometry from `terminal: grid CxR cell WxH padding P`.
fn geometry(lines: &[String]) -> Option<(i32, i32, i32, i32, i32)> {
    let l = lines.iter().rev().find(|l| l.contains("terminal: grid "))?;
    let f: Vec<&str> = l
        .split("terminal: grid ")
        .nth(1)?
        .split_whitespace()
        .collect();
    let (c, r) = f.first()?.split_once('x')?;
    let (w, h) = f.get(2)?.split_once('x')?;
    Some((
        c.parse().ok()?,
        r.parse().ok()?,
        w.parse().ok()?,
        h.parse().ok()?,
        f.get(4)?.parse().ok()?,
    ))
}

fn type_line(s: &mut Session, text: &str) -> Result<(), String> {
    s.type_text(text)?;
    s.chord(&["ret"])
}

pub fn run(s: &mut Session, out: &Path) -> Result<Report, String> {
    let mut r = Report::default();
    sleep(300);
    let empty = shot(s, "term-01-desktop", out)?;

    // 1. Launch from the launcher.
    s.chord(&["alt", "f1"])?;
    sleep(300);
    s.type_text("term")?;
    s.chord(&["ret"])?;
    s.wait_serial("terminal: window shown", Duration::from_secs(10))?;
    s.wait_serial("terminal: first output painted", Duration::from_secs(10))?;
    let mut win = None;
    for _ in 0..50 {
        win = find_window(&s.serial_lines(), "sh: /");
        if win.is_some() {
            break;
        }
        sleep(100);
    }
    let (content, focused) = win.ok_or("no terminal window titled \"sh: /\" in the wmlog")?;
    r.check(focused, || "terminal window not focused".into());
    let (cols, rows, cw, ch, pad) =
        geometry(&s.serial_lines()).ok_or("no 'terminal: grid' line")?;
    r.check((cols, rows) == (80, 24), || {
        format!("grid {cols}x{rows}, want 80x24")
    });
    let cell = |c: i32, row: i32, n: i32| R {
        x: content.x + pad + c * cw,
        y: content.y + pad + row * ch,
        w: n * cw,
        h: ch,
    };

    // 2. The prompt is drawn where the model says it is.
    sleep(200);
    let rows0 = dump(s)?;
    // `vibe:<cwd>$` (the cwd is /data when a disk is attached).
    let prompt = rows0.get(1).cloned().unwrap_or_default();
    r.check(
        prompt.starts_with("vibe:/") && prompt.ends_with('$'),
        || format!("prompt row: {prompt:?}"),
    );
    let pw = prompt.chars().count() as i32;
    let cmd = |c: &str| format!("{prompt} {c}");
    let img = shot(s, "term-02-prompt", out)?;
    // The padding is background.
    let bg = img.at(content.x as u32 + 2, content.y as u32 + 2);
    let dark = |img: &Image, r: R| ink(img, r, bg);
    let n = dark(&img, cell(0, 1, pw));
    r.check(n > 80, || format!("prompt not drawn: {n} dark pixels"));
    let n = dark(&img, cell(0, 5, 40));
    r.check(n == 0, || format!("blank rows have {n} dark pixels"));
    let wall = img.at(content.x as u32 + 400, content.y as u32 + 300);
    r.check(
        wall != empty.at(content.x as u32 + 400, content.y as u32 + 300),
        || "terminal background equals the wallpaper".into(),
    );

    // 3. A command's output, rendered.
    type_line(s, "echo marker 4242")?;
    sleep(300);
    let rows1 = dump(s)?;
    r.check(rows1.get(2).is_some_and(|l| l == "marker 4242"), || {
        format!("output row: {:?}", rows1.get(2))
    });
    let img = shot(s, "term-03-output", out)?;
    let n = dark(&img, cell(0, 2, 11));
    r.check(n > 120, || format!("output not drawn: {n} dark pixels"));
    let n = dark(&img, cell(12, 2, 30));
    r.check(n == 0, || format!("{n} dark pixels after the output text"));

    // 4. Line editing and history: "ech x" → Home, Right×3, "o" → "echo x"; Up recalls it.
    s.type_text("ech edited")?;
    s.chord(&["home"])?;
    for _ in 0..3 {
        s.chord(&["right"])?;
    }
    s.type_text("o")?;
    s.chord(&["ret"])?;
    s.chord(&["up"])?;
    s.chord(&["ctrl", "w"])?;
    type_line(s, "again")?;
    // 5. Tab completion of a path.
    s.type_text("ls /fo")?;
    s.chord(&["tab"])?;
    s.chord(&["ret"])?;
    sleep(400);
    let rows2 = dump(s)?;
    let has = |rows: &[String], t: &str| rows.iter().any(|l| l == t);
    r.check(
        has(&rows2, &cmd("echo edited")) && has(&rows2, "edited"),
        || format!("line editing: {rows2:?}"),
    );
    r.check(
        has(&rows2, &cmd("echo again")) && has(&rows2, "again"),
        || format!("history: {rows2:?}"),
    );
    r.check(
        has(&rows2, &cmd("ls /fonts/")) && rows2.iter().any(|l| l.contains("Lato-Light.ttf")),
        || format!("completion: {rows2:?}"),
    );
    shot(s, "term-04-editing", out)?;

    // 6. Ctrl-C interrupts a foreground job that never ends.
    // A line typed ahead while it runs is dropped by the Ctrl-C (a tty's INTR).
    type_line(s, "tests child:block")?;
    sleep(500);
    type_line(s, "echo ahead-lost")?;
    sleep(200);
    s.chord(&["ctrl", "c"])?;
    sleep(400);
    type_line(s, "echo alive")?;
    sleep(300);
    let rows3 = dump(s)?;
    let k = rows3.iter().position(|l| *l == cmd("tests child:block"));
    r.check(
        k.is_some_and(|k| {
            rows3.get(k + 1).is_some_and(|l| l == "^C")
                && rows3.get(k + 2).is_some_and(|l| *l == cmd("echo alive"))
                && rows3.get(k + 3).is_some_and(|l| l == "alive")
        }),
        || format!("Ctrl-C: {rows3:?}"),
    );
    r.check(!rows3.iter().any(|l| l.contains("ahead-lost")), || {
        format!("type-ahead ran after Ctrl-C: {rows3:?}")
    });
    shot(s, "term-05-interrupt", out)?;

    // 7. A burst of output while the pointer moves; the prompt comes back.
    type_line(s, "tests child:yes 4000000")?;
    for k in 0..20 {
        s.move_to(100 + 20 * k, 650)?;
        sleep(20);
    }
    s.wait_serial("yes: ", Duration::from_secs(20))?;
    sleep(500);
    let rows4 = dump(s)?;
    let last = rows4.iter().rposition(|l| !l.is_empty());
    r.check(
        last.is_some_and(|k| rows4[k] == prompt && rows4[k - 1].starts_with("yes ")),
        || format!("after the burst: {rows4:?}"),
    );
    shot(s, "term-06-burst", out)?;

    // 7b. Pipelines, and the working directory reaching children.
    for l in [
        "echo pipe ok | cat | cat",
        "mkdir -p e2e-cwd; cd e2e-cwd",
        "tests child:shell.write rel.txt written",
        "cat ../e2e-cwd/rel.txt; echo",
        "pwd | cat",
        "write hello.sh echo hello-from-script '$1'",
        "./hello.sh world",
    ] {
        type_line(s, l)?;
        sleep(150);
    }
    sleep(400);
    let rows5 = dump(s)?;
    r.check(has(&rows5, "pipe ok"), || format!("pipeline: {rows5:?}"));
    r.check(
        has(&rows5, "written") && has(&rows5, "/data/e2e-cwd"),
        || format!("cd then a child writing a relative file: {rows5:?}"),
    );
    r.check(has(&rows5, "hello-from-script world"), || {
        format!("a script run by its name with an argument: {rows5:?}")
    });
    shot(s, "term-06b-pipeline", out)?;

    // 8. exit closes the window.
    type_line(s, "exit")?;
    s.wait_serial("terminal: program exited with 0", Duration::from_secs(5))?;
    let mut gone = false;
    for _ in 0..30 {
        sleep(100);
        let l = s.serial_lines();
        if let Some(i) = l.iter().rposition(|l| l.contains("compositor: windows ")) {
            gone = l[i].contains("compositor: windows 0 ");
            if gone {
                break;
            }
        }
    }
    r.check(gone, || "the window did not close after exit".into());
    sleep(300);
    let after = shot(s, "term-07-closed", out)?;
    let mut diff = 0u64;
    for y in (0..after.h).step_by(4) {
        for x in (0..after.w).step_by(4) {
            if after.at(x, y) != empty.at(x, y) {
                diff += 1;
            }
        }
    }
    r.check(diff < 200, || {
        format!("{diff} sampled pixels differ from the empty desktop after closing")
    });

    // 8b. The serial console: Ctrl-C is delivered to a program that catches it...
    s.serial_line("tests child:tty")?;
    s.wait_serial("tty winsize 80x24", Duration::from_secs(10))?;
    s.serial_bytes(b"\x03")?;
    let caught = s.wait_serial("tty interrupt", Duration::from_secs(5));
    r.check(caught.is_ok(), || {
        "serial Ctrl-C was not delivered to a program that catches it".into()
    });
    // ... and ends one that does not.
    s.serial_line("tests child:block")?;
    sleep(500);
    s.serial_bytes(b"\x03")?;
    sleep(300);
    s.serial_line("echo serial-status $?")?;
    let st = s.wait_serial("serial-status 1", Duration::from_secs(10));
    r.check(
        st.as_deref()
            .is_ok_and(|l| l.ends_with("serial-status 130")),
        || format!("serial Ctrl-C on a blocked program: {st:?}"),
    );

    // 9. Clean log.
    let log = s.serial_lines();
    let bad: Vec<&String> = log
        .iter()
        .filter(|l| {
            l.contains("panic in pid")
                || l.contains("compositor error")
                || l.contains("cannot launch")
                || l.contains("dropping a watch")
        })
        .collect();
    r.check(bad.is_empty(), || format!("bad log lines: {bad:?}"));
    Ok(r)
}
