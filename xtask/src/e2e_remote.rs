//! Settings → Remote Login, end to end. Helpers shared by two phases:
//!
//! * settings phase ([`looks`]): the page on a fresh disk at 100 % light and at 150 % dark
//!   (pixels: theme, the switch off, the accent icon, the "no keys yet" row), status lines
//!   in the log;
//! * ssh phase (`e2e_ssh`'s third boot): with the display, `sshd` managed by the page only
//!   (no `sshd=`): paste a throw-away public key, switch on, the host's OpenSSH client logs
//!   in with it; Remove (confirmed) → refused; added again, switched off → refused.
//!
//! Positions are logical units relative to the Settings window's content origin (`wmlog`),
//! multiplied by the UI scale.

use std::path::Path;
use std::time::Duration;

use crate::e2e::{Image, Report, shot};
use crate::screenshot::{Session, SessionOpts};

pub const READY: &str = "compositor: ready";

pub fn sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

#[derive(Clone, Copy, Debug, Default)]
pub struct R {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// The content rectangle of the next `wmlog` line of window `title`.
pub fn content(s: &mut Session, title: &str) -> Result<R, String> {
    let line = s.wait_serial(&format!("\"{title}\" frame"), Duration::from_secs(10))?;
    let f: Vec<&str> = line
        .split(&format!("\"{title}\" "))
        .nth(1)
        .unwrap_or("")
        .split_whitespace()
        .collect();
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
    rect(
        f.get(4).copied().unwrap_or(""),
        f.get(5).copied().unwrap_or(""),
    )
    .ok_or_else(|| format!("bad wmlog line {line:?}"))
}

pub fn click(s: &mut Session, x: i32, y: i32) -> Result<(), String> {
    s.move_to(x.max(0) as u32, y.max(0) as u32)?;
    sleep(30);
    s.button("left", true)?;
    sleep(20);
    s.button("left", false)
}

/// Pixels of `r` for which `f(r, g, b)` holds.
pub fn count(img: &Image, r: R, f: impl Fn(i32, i32, i32) -> bool) -> u32 {
    let mut n = 0;
    for y in r.y.max(0)..(r.y + r.h).min(img.h as i32) {
        for x in r.x.max(0)..(r.x + r.w).min(img.w as i32) {
            let c = img.at(x as u32, y as u32);
            let (cr, cg, cb) = ((c >> 16) & 0xff, (c >> 8) & 0xff, c & 0xff);
            if f(cr as i32, cg as i32, cb as i32) {
                n += 1;
            }
        }
    }
    n
}

pub fn teal(r: i32, g: i32, b: i32) -> bool {
    g > r + 50 && b > r + 40
}

pub fn luma(r: i32, g: i32, b: i32) -> i32 {
    (r * 299 + g * 587 + b * 114) / 1000
}

/// Places on the page, logical, relative to the content origin (measured at 100 %).
pub mod at {
    /// Sidebar entry "Remote Login" (the fourth).
    pub const SIDEBAR: (i32, i32) = (80, 71 + 38 * 3);
    /// The on/off switch.
    pub const SWITCH: (i32, i32) = (738, 143);
    /// The "paste a key" field: off with no key; on with no key (the "to connect" rows and
    /// the "nobody can log in" warning above it).
    pub const ADD_FIELD: (i32, i32) = (450, 365);
    pub const ADD_FIELD_ON_EMPTY: (i32, i32) = (450, 460);
    /// The first key row's Remove button, on, one key.
    pub const REMOVE_FIRST: (i32, i32) = (715, 375);
    /// The port field once the page is scrolled to its end (on, one key).
    pub const PORT_FIELD_SCROLLED: (i32, i32) = (420, 300);
    /// The status card's icon (accent).
    pub const ICON: super::R = super::R {
        x: 236,
        y: 122,
        w: 44,
        h: 44,
    };
}

/// A position scaled by `pct` from the content origin `c`.
pub fn pos(c: R, p: (i32, i32), pct: i32) -> (i32, i32) {
    (c.x + p.0 * pct / 100, c.y + p.1 * pct / 100)
}

/// Opens Settings from the launcher and shows Remote Login; returns the content rectangle.
/// The serial cursor is left where it was before the app started.
pub fn open(s: &mut Session, pct: i32) -> Result<R, String> {
    s.chord(&["meta_l"])?;
    sleep(400);
    s.type_text("sett")?;
    sleep(200);
    let mark = s.position();
    s.chord(&["ret"])?;
    s.wait_serial("settings: window shown", Duration::from_secs(10))?;
    let c = content(s, "Settings")?;
    sleep(300);
    let (x, y) = pos(c, at::SIDEBAR, pct);
    click(s, x, y)?;
    sleep(500);
    s.rewind(mark);
    Ok(c)
}

/// Scrolls the page under the window's content area by `notches` (negative: up).
pub fn scroll(s: &mut Session, c: R, notches: i32) -> Result<(), String> {
    s.move_to((c.x + 600) as u32, (c.y + 400) as u32)?;
    sleep(30);
    let b = if notches > 0 {
        "wheel-down"
    } else {
        "wheel-up"
    };
    for _ in 0..notches.unsigned_abs() {
        s.button(b, true)?;
        s.button(b, false)?;
        sleep(40);
    }
    Ok(())
}

/// Boots the desktop on `disk` with `extra` boot arguments.
pub fn boot(
    rest: &[String],
    quiet: bool,
    disk: &Path,
    extra: &str,
    hostfwd: Option<String>,
) -> Result<Session, String> {
    let fwd: Vec<String> = hostfwd.into_iter().collect();
    boot_fwd(rest, quiet, disk, extra, &fwd)
}

/// [`boot`] with any number of forwarded ports.
pub fn boot_fwd(
    rest: &[String],
    quiet: bool,
    disk: &Path,
    extra: &str,
    hostfwd: &[String],
) -> Result<Session, String> {
    let mut common = crate::parse(rest)?;
    common.disk = Some(disk.display().to_string());
    common.hostfwd.extend(hostfwd.iter().cloned());
    common.timeout.get_or_insert(300);
    let mut append = String::from("wmlog swcursor");
    for a in [extra, common.append.as_str()] {
        if !a.is_empty() {
            append.push(' ');
            append.push_str(a);
        }
    }
    common.append.clear();
    Session::start(&SessionOpts {
        common,
        ready: READY.into(),
        quiet,
        append,
    })
}

/// The page on a fresh disk, 100 % light then 150 % dark.
pub fn looks(rest: &[String], quiet: bool, out: &Path) -> Result<(Report, usize), String> {
    let mut r = Report::default();
    let mut bad = 0;
    for (tag, extra, pct, dark) in [
        ("100-light", "", 100, false),
        ("150-dark", "scale=150 theme=dark", 150, true),
    ] {
        let disk = out.join(format!("remote-{tag}.img"));
        let _ = std::fs::remove_file(&disk);
        if pct == 100 {
            // authorized_keys with bytes that are not UTF-8: a comment (ignored) and a key
            // line (refused alone); the valid key is still listed, as sshd reads it.
            let mut fs = vibe_fs::host::create_image(&disk, 64 << 20)?;
            let mut keys = Vec::new();
            let k1 = vibe_ssh::HostKey::from_seed(&[0x31; 32]);
            let k2 = vibe_ssh::HostKey::from_seed(&[0x32; 32]);
            keys.extend_from_slice(vibe_ssh::keys::openssh_line(k1.public(), "good").as_bytes());
            keys.extend_from_slice(b"\n# caf\xe9\n");
            keys.extend_from_slice(vibe_ssh::keys::openssh_line(k2.public(), "caf").as_bytes());
            keys.extend_from_slice(b"\xe9\n");
            crate::ssh::write_file(&mut fs, "/etc/ssh/authorized_keys", &keys)?;
            fs.sync().map_err(|e| e.to_string())?;
        }
        let mut s = boot(rest, quiet, &disk, extra, None)?;
        let res = (|| -> Result<(), String> {
            let c = open(&mut s, pct)?;
            // Checking, then init's answer.
            let line = s.wait_serial("settings: remote login off", Duration::from_secs(10));
            r.check(
                line.as_ref()
                    .is_ok_and(|l| l.contains("settings: remote login off | off")),
                || format!("{tag}: status line {line:?}"),
            );
            sleep(500);
            let img = shot(&mut s, &format!("remote-{tag}"), out)?;
            // The page background follows the theme.
            let bg = R {
                x: c.x + c.w - 60 * pct / 100,
                y: c.y + c.h - 30 * pct / 100,
                w: 8,
                h: 8,
            };
            let l = count(&img, bg, |r, g, b| {
                if dark {
                    luma(r, g, b) < 80
                } else {
                    luma(r, g, b) > 170
                }
            });
            r.check(l >= 60, || {
                format!(
                    "{tag}: page background not {}",
                    if dark { "dark" } else { "light" }
                )
            });
            // The accent icon of the status card.
            let ic = at::ICON;
            let (x, y) = pos(c, (ic.x, ic.y), pct);
            let icon = R {
                x,
                y,
                w: ic.w * pct / 100,
                h: ic.h * pct / 100,
            };
            let n = count(&img, icon, teal);
            r.check(n > (20 * pct * pct / 10000) as u32, || {
                format!("{tag}: no accent icon on the status card ({n} px)")
            });
            if pct == 100 {
                let line = s.find_serial("settings: remote keys ").unwrap_or_default();
                r.check(line.contains("1 usable, 1 refused"), || {
                    format!("{tag}: authorized_keys with a non-UTF-8 line: {line:?}")
                });
                // The console shell's programs have no capability.
                s.serial_line("/bin/tests child:fakesshd nocap")?;
                let line = s.wait_serial("nocap: ", Duration::from_secs(10));
                r.check(
                    line.as_ref().is_ok_and(|l| l.contains("nocap: none")),
                    || format!("{tag}: capability from the console shell: {line:?}"),
                );
                // Settings started from a terminal (not by the launcher): no capability.
                s.chord(&["meta_l"])?;
                sleep(400);
                s.type_text("term")?;
                sleep(200);
                s.chord(&["ret"])?;
                s.wait_serial("terminal: first output painted", Duration::from_secs(10))?;
                sleep(300);
                // A program the terminal's shell starts has none either (its output is on
                // the terminal's screen).
                let rows = crate::e2e_net::run_cmd(
                    &mut s,
                    "/bin/tests child:fakesshd nocap",
                    10,
                    |rows| crate::e2e_net::has(rows, "nocap: "),
                )?;
                r.check(crate::e2e_net::has(&rows, "nocap: none"), || {
                    format!("{tag}: capability in the GUI terminal: {rows:?}")
                });
                s.type_text("/bin/settings\n")?;
                let line = s.wait_serial(
                    "settings: remote login: not managed",
                    Duration::from_secs(10),
                );
                r.check(
                    line.as_ref().is_ok_and(|l| l.contains("(no capability)")),
                    || format!("{tag}: Settings from a terminal: {line:?}"),
                );
            }
            Ok(())
        })();
        let log = s.serial_lines();
        let _ = std::fs::write(
            out.join(format!("serial-remote-{tag}.log")),
            log.join("\n") + "\n",
        );
        s.quit();
        bad += crate::e2e::bad_log_lines(&log);
        res?;
    }
    Ok((r, bad))
}
