//! `cargo xtask e2e`, settings phase: desktop preferences persist across reboots. Four boots
//! on a scratch disk (`target/e2e/settings.img`, recreated every run):
//!
//! 1. Through the real Settings UI: open it from the launcher, click the Dark preview, pick
//!    AZERTY, type into the test field (the US `q` key must give `a`), shut down from the
//!    quick menu. The screen turned dark live; the host reads `/etc/desktop.conf` from the
//!    image (`theme = dark`, `keyboard = fr`).
//! 2. No command-line overrides: the desktop comes up dark with AZERTY (startup log line,
//!    wallpaper pixels, typing `q`/`w` gives `a`/`z`).
//! 3. `theme=light kbd=us` on the command line win for that boot only: light pixels, US
//!    layout, and the file is not rewritten.
//! 4. A corrupted `desktop.conf` (binary garbage + bad values): the desktop boots with the
//!    defaults and exactly one warning line.
//!
//! 5. Settings → Remote Login on fresh disks at 100 % light and 150 % dark
//!    (`e2e_remote::looks`).
//!
//! Screenshots: `target/e2e/settings-*.png`, `target/e2e/remote-*.png`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::e2e::{Image, Report, shot};
use crate::screenshot::{Session, SessionOpts};

const READY: &str = "compositor: ready";

fn sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

fn luma(c: u32) -> u32 {
    (((c >> 16) & 0xff) * 299 + ((c >> 8) & 0xff) * 587 + (c & 0xff) * 114) / 1000
}

/// Average luma of a small square.
fn luma_at(img: &Image, x: u32, y: u32) -> u32 {
    let mut sum = 0;
    for dy in 0..8 {
        for dx in 0..8 {
            sum += luma(img.at(x + dx, y + dy));
        }
    }
    sum / 64
}

struct Phase<'a> {
    rest: &'a [String],
    quiet: bool,
    out: &'a Path,
    disk: PathBuf,
    bad: usize,
}

impl Phase<'_> {
    fn boot(&self, extra: &str) -> Result<Session, String> {
        let mut common = crate::parse(self.rest)?;
        common.disk = Some(self.disk.display().to_string());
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
            quiet: self.quiet,
            append,
        })
    }

    /// Ends a boot: keeps its log, counts kernel warnings/errors.
    fn finish(&mut self, s: Session, name: &str) -> Vec<String> {
        let log = s.serial_lines();
        let _ = std::fs::write(
            self.out.join(format!("serial-settings-{name}.log")),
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

fn click(s: &mut Session, x: i32, y: i32) -> Result<(), String> {
    s.move_to(x.max(0) as u32, y.max(0) as u32)?;
    sleep(30);
    s.button("left", true)?;
    sleep(20);
    s.button("left", false)
}

/// Opens Settings from the launcher; returns its content origin (from `wmlog`).
fn open_settings(s: &mut Session) -> Result<(i32, i32), String> {
    s.chord(&["meta_l"])?;
    sleep(400);
    s.type_text("sett")?;
    sleep(200);
    s.chord(&["ret"])?;
    s.wait_serial("settings: window shown", Duration::from_secs(10))?;
    let line = s.wait_serial("\"Settings\" frame", Duration::from_secs(10))?;
    // `... "Settings" frame X,Y WxH content X,Y WxH Normal focused`
    let f: Vec<&str> = line
        .split("\"Settings\" ")
        .nth(1)
        .unwrap_or("")
        .split_whitespace()
        .collect();
    let xy = f
        .get(4)
        .and_then(|v| v.split_once(','))
        .ok_or("bad wmlog line")?;
    let (x, y) = (
        xy.0.parse().map_err(|_| "bad x")?,
        xy.1.parse().map_err(|_| "bad y")?,
    );
    sleep(300);
    Ok((x, y))
}

/// Sidebar entries of the Settings app.
const KEYBOARD: i32 = 4;

/// Sidebar entry `k` of the Settings window at content origin `c`.
fn section(s: &mut Session, c: (i32, i32), k: i32) -> Result<(), String> {
    click(s, c.0 + 80, c.1 + 71 + 38 * k)?;
    sleep(300);
    Ok(())
}

/// Types `keys` (US key names) into the keyboard test field; waits for the app's log line.
fn type_test(s: &mut Session, c: (i32, i32), keys: &str, want: &str) -> Result<bool, String> {
    section(s, c, KEYBOARD)?;
    click(s, c.0 + 497, c.1 + 306)?;
    sleep(150);
    s.type_text(keys)?;
    Ok(s.wait_serial(
        &format!("settings: test field \"{want}\""),
        Duration::from_secs(5),
    )
    .is_ok())
}

pub fn run(rest: &[String], quiet: bool, out: &Path) -> Result<(Report, usize), String> {
    let disk = out.join("settings.img");
    let _ = std::fs::remove_file(&disk);
    let mut p = Phase {
        rest,
        quiet,
        out,
        disk,
        bad: 0,
    };
    let mut r = Report::default();
    let startup = |log: &[String]| {
        log.iter()
            .find(|l| l.contains("compositor: 1280x800") || l.contains(" apps, layout "))
            .cloned()
            .unwrap_or_default()
    };

    // 1. Change theme and layout through the Settings UI, then shut down cleanly.
    let mut s = p.boot("")?;
    let before = shot(&mut s, "settings-01-light", out)?;
    r.check(luma_at(&before, 24, 24) > 150, || {
        "boot 1: the desktop should start light".into()
    });
    let c = open_settings(&mut s)?;
    click(&mut s, c.0 + 588, c.1 + 202)?; // the "Dark" preview
    let saved = s.wait_serial("compositor: settings saved", Duration::from_secs(5));
    r.check(saved.is_ok(), || "boot 1: theme change not saved".into());
    sleep(400);
    let dark = shot(&mut s, "settings-02-dark-live", out)?;
    r.check(luma_at(&dark, 24, 24) < 80, || {
        format!(
            "boot 1: wallpaper not dark (luma {})",
            luma_at(&dark, 24, 24)
        )
    });
    r.check(
        luma_at(&dark, (c.0 + 300) as u32, (c.1 + 440) as u32) < 80,
        || "boot 1: the Settings window did not follow the theme".into(),
    );
    section(&mut s, c, KEYBOARD)?;
    click(&mut s, c.0 + 248, c.1 + 174)?; // "Français — AZERTY"
    let saved = s.wait_serial("compositor: settings saved", Duration::from_secs(5));
    r.check(saved.is_ok(), || "boot 1: layout change not saved".into());
    let typed = type_test(&mut s, c, "q", "a")?;
    r.check(typed, || {
        "boot 1: AZERTY not applied to the next key (q should type a)".into()
    });
    shot(&mut s, "settings-03-azerty", out)?;
    // Quick menu → Shut down (last item).
    let (w, h) = (s.screen.0 as i32, s.screen.1 as i32);
    click(&mut s, w - 8 - 6 - 19, h - 8 - 24)?;
    sleep(300);
    s.chord(&["up"])?;
    sleep(100);
    // QEMU may exit before the key release is sent.
    let _ = s.chord(&["ret"]);
    let off = s.wait_serial("power off requested", Duration::from_secs(10));
    r.check(off.is_ok(), || "boot 1: no clean power off".into());
    sleep(800);
    p.finish(s, "1");
    let conf = p.read_conf().unwrap_or_else(|e| e);
    r.check(
        conf.contains("theme = dark") && conf.contains("keyboard = fr"),
        || format!("desktop.conf after boot 1: {conf:?}"),
    );

    // 2. No overrides: dark + AZERTY from the file.
    let mut s = p.boot("")?;
    sleep(300);
    let img = shot(&mut s, "settings-04-reboot-dark", out)?;
    r.check(luma_at(&img, 24, 24) < 80, || {
        "boot 2: the desktop did not come up dark".into()
    });
    let c = open_settings(&mut s)?;
    let typed = type_test(&mut s, c, "qw", "az")?;
    r.check(typed, || {
        "boot 2: AZERTY keymap not restored (qw should type az)".into()
    });
    let log = p.finish(s, "2");
    let line = startup(&log);
    r.check(line.contains("layout FR, dark theme"), || {
        format!("boot 2 startup: {line:?}")
    });

    // 3. Command-line overrides win for one boot and are not written back.
    let mut s = p.boot("theme=light kbd=us")?;
    sleep(300);
    let img = shot(&mut s, "settings-05-override-light", out)?;
    r.check(luma_at(&img, 24, 24) > 150, || {
        "boot 3: theme=light did not win".into()
    });
    sleep(1500);
    let log = p.finish(s, "3");
    let line = startup(&log);
    r.check(line.contains("layout US, light theme"), || {
        format!("boot 3 startup: {line:?}")
    });
    r.check(!log.iter().any(|l| l.contains("settings saved")), || {
        "boot 3: overrides were written back".into()
    });
    let conf3 = p.read_conf().unwrap_or_else(|e| e);
    r.check(conf3 == conf, || {
        format!("boot 3 changed desktop.conf: {conf3:?}")
    });

    // 4. A corrupted file: defaults and one warning.
    {
        let mut fs = vibe_fs::host::open_image(&p.disk, false)?;
        let mut junk = b"theme = purple\n\x00\xff\xfe garbage\nkeyboard = klingon\n".to_vec();
        junk.extend((0..300u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8));
        fs.write_file("/etc/desktop.conf", &junk)
            .map_err(|e| format!("host write: {e}"))?;
        fs.sync().map_err(|e| format!("host sync: {e}"))?;
    }
    let mut s = p.boot("")?;
    sleep(300);
    let img = shot(&mut s, "settings-06-corrupt-defaults", out)?;
    r.check(luma_at(&img, 24, 24) > 150, || {
        "boot 4: corrupt file did not give the light default".into()
    });
    let log = p.finish(s, "4");
    let line = startup(&log);
    r.check(line.contains("layout US, light theme"), || {
        format!("boot 4 startup: {line:?}")
    });
    let warnings = log
        .iter()
        .filter(|l| l.contains("compositor: warning"))
        .count();
    r.check(warnings == 1, || {
        format!("boot 4: {warnings} warning lines (want exactly 1)")
    });
    // 5. Settings → Remote Login on fresh disks: 100 % light, 150 % dark.
    let (r5, bad5) = crate::e2e_remote::looks(rest, quiet, out)?;
    r.checks += r5.checks;
    r.failures.extend(r5.failures);
    let bad = p.bad + bad5;
    Ok((r, bad))
}
