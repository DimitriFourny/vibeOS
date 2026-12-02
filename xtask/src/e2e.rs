//! `cargo xtask e2e`: end-to-end check of the display and input paths through the kernel's
//! `gfxdemo` boot mode (see `kernel/src/drivers/gfxdemo.rs`, whose layout is mirrored here).
//!
//! 1. Boots `gfxdemo` headless, dumps the screen (PPM) and checks every pixel of the test card:
//!    border on all four edges, colour bars (catches channel swaps), ramps, grid, and the
//!    animation track (exactly one 24x24 square, no trails).
//! 2. Dumps again later: the square must have moved, still without trails.
//! 3. Injects pointer moves/clicks (including the four corners) and keys through QMP, checks the
//!    kernel logged each with exact coordinates and evdev codes, and that click markers and the
//!    last key code were drawn.
//!
//! 4. Boots again with `ugfx` and checks the userspace path the same way: init hands the display
//!    and input to `/bin/gfxdemo`, which draws with vibe-gfx into the mapped framebuffer and
//!    presents damage (see `e2e_user.rs`).
//!
//! 5. Boots the default session (the desktop: init -> /bin/compositor) and drives it like a
//!    user: launcher, apps, typing, moving, Alt-Tab, closing, killing an app, restarting the
//!    compositor (see `e2e_desktop.rs`).
//!
//! 6. Boots the desktop again and drives the Terminal app: prompt, output, line editing,
//!    completion, Ctrl-C, an output burst, `exit` (see `e2e_terminal.rs`).
//!
//! 7. Boots the desktop once more and drives the Calculator and the System Monitor (see
//!    `e2e_apps.rs`).
//!
//! 8. Boots the desktop with a scratch data disk and drives the file manager (create,
//!    rename, copy from the system image, delete), then checks the disk image from the host
//!    (see `e2e_files.rs`).
//!
//! 9. Boots the desktop with another scratch disk and drives the text editor: typing, Save
//!    As and Open dialogs, CRLF and UTF-8 files byte-exact, unsaved-changes questions, the
//!    read-only system image, the hand-off from the file manager (see `e2e_editor.rs`).
//!
//! 10. Several boots on a scratch disk: settings persistence (see `e2e_settings.rs`).
//!
//! 11. Several boots: resolution and UI scale, live and persistent (see `e2e_display.rs`).
//!
//! 12. Boots the desktop with a scratch disk and the hermetic host servers and uses the
//!     network tools in the Terminal: ifconfig, ping, curl, host, wget + cksum, Ctrl-C on
//!     ping, https refused (see `e2e_net.rs`). Skipped with `--no-net`.
//!
//! 13. Two headless boots with sshd and the host's OpenSSH client: exec, transfers, a pty
//!     session with Ctrl-C, refused keys, the host key across a reboot (see `e2e_ssh.rs`).
//!     Skipped with `--no-net` or without an `ssh` client.
//!
//! `--only kernel|user|desktop|terminal|apps|files|editor|settings|display|net|ssh` runs one phase. PNG
//! copies of the screenshots go to `target/e2e/`, serial logs to
//! `target/e2e/serial-<phase>.log`.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use crate::screenshot::{Session, SessionOpts, split_args};

const BORDER: u32 = 0xff8000;
const TRACK_BG: u32 = 0x303030;
const SQUARE: u32 = 0x40c0ff;
const PANEL_BG: u32 = 0x101010;
const GRID: u32 = 0x606060;
const MARKER: u32 = 0xfe01fe;
const TEXT: u32 = 0xe0e0e0;
const BARS: [u32; 8] = [
    0xffffff, 0xffff00, 0x00ffff, 0x00ff00, 0xff00ff, 0xff0000, 0x0000ff, 0x000000,
];
const SQ: u32 = 24;
const TRACK_H: u32 = 40;
const GLYPHS: [u16; 16] = [
    0o75557, 0o26227, 0o71747, 0o71717, 0o55711, 0o74717, 0o74757, 0o71111, 0o75757, 0o75717,
    0o75755, 0o65656, 0o74447, 0o65556, 0o74747, 0o74744,
];

/// The static test card (what `gfxdemo` draws before any animation or input).
fn card(x: u32, y: u32, w: u32, h: u32) -> u32 {
    if x == 0 || y == 0 || x == w - 1 || y == h - 1 {
        return BORDER;
    }
    if y < h / 4 {
        return BARS[(x * 8 / w) as usize];
    }
    if y < h / 2 {
        let v = x * 255 / (w - 1);
        return match (y - h / 4) * 3 / (h / 2 - h / 4) {
            0 => v << 16,
            1 => v << 8,
            _ => v,
        };
    }
    if y < h / 2 + TRACK_H {
        return TRACK_BG;
    }
    if y < h * 3 / 4 {
        return PANEL_BG;
    }
    let gy = y - h * 3 / 4;
    if x.is_multiple_of(32) || gy.is_multiple_of(32) {
        GRID
    } else {
        0
    }
}

pub(crate) struct Image {
    pub(crate) w: u32,
    pub(crate) h: u32,
    rgb: Vec<u8>,
}

impl Image {
    pub(crate) fn load_ppm(p: &Path) -> Result<Image, String> {
        let d = std::fs::read(p).map_err(|e| format!("{}: {e}", p.display()))?;
        // "P6\n<w> <h>\n255\n" + RGB
        let mut fields = Vec::new();
        let mut i = 0;
        while fields.len() < 4 {
            while i < d.len() && d[i].is_ascii_whitespace() {
                i += 1;
            }
            let s = i;
            while i < d.len() && !d[i].is_ascii_whitespace() {
                i += 1;
            }
            fields.push(String::from_utf8_lossy(&d[s..i]).to_string());
        }
        i += 1;
        if fields[0] != "P6" || fields[3] != "255" {
            return Err("not a P6/255 PPM".into());
        }
        let w: u32 = fields[1].parse().map_err(|_| "bad width")?;
        let h: u32 = fields[2].parse().map_err(|_| "bad height")?;
        let rgb = d[i..].to_vec();
        if rgb.len() < (w * h * 3) as usize {
            return Err("truncated PPM".into());
        }
        Ok(Image { w, h, rgb })
    }

    pub(crate) fn at(&self, x: u32, y: u32) -> u32 {
        let o = ((y * self.w + x) * 3) as usize;
        (self.rgb[o] as u32) << 16 | (self.rgb[o + 1] as u32) << 8 | self.rgb[o + 2] as u32
    }
}

#[derive(Default)]
pub(crate) struct Report {
    pub(crate) checks: u32,
    pub(crate) failures: Vec<String>,
}

impl Report {
    pub(crate) fn check(&mut self, ok: bool, what: impl FnOnce() -> String) {
        self.checks += 1;
        if !ok {
            let m = what();
            eprintln!("e2e: FAIL {m}");
            self.failures.push(m);
        }
    }
}

/// Finds the moving square; checks the track holds exactly one clean square. Returns its x.
/// Failures are recorded in `r` without being printed (see [`check_track_stable`]).
fn check_track_quiet(img: &Image, r: &mut Report, tag: &str) -> Option<u32> {
    let (w, h) = (img.w, img.h);
    let (t0, y0) = (h / 2, h / 2 + 8);
    let mut cols = Vec::new();
    for x in 1..w - 1 {
        if img.at(x, y0) == SQUARE {
            cols.push(x);
        }
    }
    let ok = cols.len() == SQ as usize && cols.windows(2).all(|p| p[1] == p[0] + 1);
    r.checks += 1;
    if !ok {
        r.failures.push(format!(
            "{tag}: expected one {SQ}-px square in the track, found square pixels at {cols:?}"
        ));
    }
    let sx = *cols.first()?;
    let mut bad = 0;
    let mut first = None;
    for y in t0..t0 + TRACK_H {
        for x in 1..w - 1 {
            let inside = (sx..sx + SQ).contains(&x) && (y0..y0 + SQ).contains(&y);
            let want = if inside { SQUARE } else { TRACK_BG };
            if img.at(x, y) != want {
                bad += 1;
                first.get_or_insert((x, y, img.at(x, y), want));
            }
        }
    }
    r.checks += 1;
    if bad != 0 {
        r.failures.push(format!(
            "{tag}: {bad} wrong pixels in the animation track (first {first:x?}: got/want)"
        ));
    }
    Some(sx)
}

/// [`check_track_quiet`] on `img`, with a second and third look on displays the host scans out
/// directly (ramfb, a firmware framebuffer: the kernel logs "no hardware cursor"). There is no
/// present on those, so `screendump` reads the framebuffer while the demo may be half way
/// through moving the square (erased, not yet redrawn): one torn sample is not a trail. A
/// real trail fails all three. Displays with a present (virtio-gpu) get exactly one look.
fn check_track_stable(
    s: &mut Session,
    out: &Path,
    img: &Image,
    r: &mut Report,
    tag: &str,
) -> Result<Option<u32>, String> {
    let direct = s.find_serial("no hardware cursor").is_some();
    let mut t = Report::default();
    let mut x = check_track_quiet(img, &mut t, tag);
    for _ in 0..2 {
        if t.failures.is_empty() || !direct {
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
        let again = shot(s, &format!("{tag}-again"), out)?;
        t = Report::default();
        x = check_track_quiet(&again, &mut t, tag);
    }
    r.checks += t.checks;
    for m in t.failures {
        eprintln!("e2e: FAIL {m}");
        r.failures.push(m);
    }
    Ok(x)
}

/// Every pixel outside the track equals the static card (except `skip` areas).
fn check_card(img: &Image, r: &mut Report, tag: &str, skip: &dyn Fn(u32, u32) -> bool) {
    let (w, h) = (img.w, img.h);
    let mut bad = 0u32;
    let mut first = None;
    for y in 0..h {
        if (h / 2..h / 2 + TRACK_H).contains(&y) && y != 0 && y != h - 1 {
            continue;
        }
        for x in 0..w {
            if skip(x, y) {
                continue;
            }
            let want = card(x, y, w, h);
            let got = img.at(x, y);
            if got != want {
                bad += 1;
                first.get_or_insert((x, y, got, want));
            }
        }
    }
    r.check(bad == 0, || {
        format!(
            "{tag}: {bad} pixels differ from the test card (first (x, y, got, want) = {first:x?})"
        )
    });
    // Spot checks with readable messages: corners and bar edges (off-by-one, channel swap).
    for (x, y) in [(0, 0), (w - 1, 0), (0, h - 1), (w - 1, h - 1)] {
        if !skip(x, y) {
            r.check(img.at(x, y) == BORDER, || {
                format!("{tag}: corner ({x},{y}) not border")
            });
        }
    }
    for i in 1..8 {
        let x = i * w / 8;
        let (a, b) = (img.at(x - 1, 10), img.at(x, 10));
        r.check(a == BARS[i as usize - 1] && b == BARS[i as usize], || {
            format!("{tag}: bar edge at x={x}: {a:06x}|{b:06x}")
        });
    }
}

fn glyph_pixel(code: u32, digits: u32, scale: u32, dx: u32, dy: u32) -> bool {
    let (cell, row) = (dx / scale, dy / scale);
    let (d, col) = (cell / 4, cell % 4);
    if col == 3 || d >= digits || row >= 5 {
        return false;
    }
    let nib = (code >> (4 * (digits - 1 - d))) & 0xf;
    GLYPHS[nib as usize] >> (3 * (4 - row) + (2 - col)) & 1 != 0
}

pub(crate) fn shot(s: &mut Session, name: &str, out: &Path) -> Result<Image, String> {
    let ppm = out.join(format!("{name}.ppm"));
    s.screendump(&ppm)?;
    s.screendump(&out.join(format!("{name}.png")))?;
    let img = Image::load_ppm(&ppm)?;
    let _ = std::fs::remove_file(&ppm);
    Ok(img)
}

type Phase = fn(&mut Session, &Path) -> Result<Report, String>;

pub fn main(args: &[String]) -> Result<ExitCode, String> {
    let (pos, own, rest) = split_args(args, &["--quiet"], &["--only"]);
    if !pos.is_empty() {
        return Err(format!("e2e takes no positional arguments ({pos:?})"));
    }
    let only = own
        .iter()
        .find(|(k, _)| k == "--only")
        .map(|(_, v)| v.clone());
    let quiet = own.iter().any(|(k, _)| k == "--quiet");
    let phases: [(&str, &str, &str, Phase); 9] = [
        ("kernel", "gfxdemo", "gfxdemo: ready", run),
        ("user", "ugfx", "ugfx: ready", crate::e2e_user::run),
        (
            "desktop",
            "wmlog debugkeys",
            "compositor: ready",
            crate::e2e_desktop::run,
        ),
        (
            "terminal",
            "wmlog",
            "compositor: ready",
            crate::e2e_terminal::run,
        ),
        ("apps", "wmlog", "compositor: ready", crate::e2e_apps::run),
        ("files", "wmlog", "compositor: ready", crate::e2e_files::run),
        (
            "editor",
            "wmlog",
            "compositor: ready",
            crate::e2e_editor::run,
        ),
        ("net", "wmlog", "compositor: ready", crate::e2e_net::run),
        ("agent", "wmlog", "compositor: ready", crate::e2e_agent::run),
    ];
    if let Some(o) = &only
        && !phases.iter().any(|p| p.0 == o)
        && o != "settings"
        && o != "display"
        && o != "netui"
        && o != "ssh"
    {
        return Err(format!(
            "--only takes kernel, user, desktop, terminal, apps, files, editor, settings, display, net, netui, agent or ssh, not '{o}'"
        ));
    }
    let out: PathBuf = crate::root().join("target").join("e2e");
    std::fs::create_dir_all(&out).map_err(|e| e.to_string())?;
    let (mut checks, mut failures, mut bad) = (0, 0, 0);
    for (name, flag, ready, phase) in phases {
        if only.as_deref().is_some_and(|o| o != name) {
            continue;
        }
        let mut common = crate::parse(&rest)?;
        if name == "terminal" {
            // The shell's working directory and the files its programs write there.
            common.disk = Some(crate::e2e_terminal::prepare_disk(&out)?);
        }
        if name == "files" {
            // The file manager works on a scratch data disk, checked from the host after.
            common.disk = Some(crate::e2e_files::prepare_disk(&out)?);
        }
        if name == "editor" {
            // The editor too, and it hands a file over from the file manager.
            common.disk = Some(crate::e2e_editor::prepare_disk(&out)?);
            // Several editor sessions: more than the default minute under TCG.
            common.timeout.get_or_insert(400);
        }
        // The network phase: a data disk and the host servers (alive until the phase ends).
        let mut _servers = None;
        let mut _tls = None;
        let mut append = String::from(flag);
        if name == "net" {
            if common.no_net {
                eprintln!("xtask: e2e net: skipped (--no-net)");
                continue;
            }
            common.disk = Some(crate::e2e_net::prepare_disk(&out)?);
            let sv = crate::netserve::Servers::start()?;
            let _ = crate::e2e_net::PORTS.set((sv.http, sv.tcp_echo, sv.udp_echo, sv.dns));
            append.push(' ');
            append.push_str(&sv.cmdline());
            // TLS peers (skipped, with a message, without OpenSSL 3+).
            if let Some(t) = crate::tlsserve::TlsServers::start(&crate::root(), sv.http)? {
                let _ = crate::e2e_net::TLS_PORTS.set((
                    t.port("rsa2048"),
                    t.port("expired"),
                    t.port("untrusted"),
                ));
                append.push(' ');
                append.push_str(&t.cmdline());
                _tls = Some(t);
            }
            _servers = Some(sv);
        }
        // The agent phase: the fake model behind the relay, which serves DeepSeek only (as
        // for a person with only a DeepSeek key); a data disk pointing the agent at it.
        let mut _model = None;
        if name == "agent" {
            if common.no_net {
                eprintln!("xtask: e2e agent: skipped (--no-net)");
                continue;
            }
            crate::relay::check_curl()?;
            let m = crate::fakemodel::FakeModel::start()?;
            let cfg = crate::relay::Config {
                anthropic: None,
                deepseek: Some(crate::relay::Route::deepseek(Some(&format!(
                    "http://127.0.0.1:{}",
                    m.port
                )))),
                body_max: 32 << 20,
                log: !quiet,
            };
            let port = crate::relay::start(0, cfg)?;
            let _ = crate::e2e_agent::RELAY_PORT.set(port);
            common.disk = Some(crate::e2e_agent::prepare_disk(&out, port)?);
            // The direct path: the same fake model behind real TLS (skipped, with a
            // message, without OpenSSL 3+).
            if let Some(f) = crate::tlsfront::TlsFront::start(&crate::root(), m.port)? {
                let _ = crate::e2e_agent::FRONT.set(f);
            }
            _model = Some(m);
        }
        if !common.append.is_empty() {
            append.push(' ');
            append.push_str(&std::mem::take(&mut common.append));
        }
        let so = SessionOpts {
            common,
            ready: ready.into(),
            quiet,
            append,
        };
        let mut s = Session::start(&so)?;
        let r = phase(&mut s, &out);
        let log = s.serial_lines();
        let _ = std::fs::write(
            out.join(format!("serial-{name}.log")),
            log.join("\n") + "\n",
        );
        s.quit();
        let mut r = r?;
        if name == "files" {
            crate::e2e_files::check_disk(&out, &mut r)?;
        }
        if name == "editor" {
            crate::e2e_editor::check_disk(&out, &mut r)?;
        }
        if name == "agent" {
            crate::e2e_agent::check_disk(&out, &mut r)?;
            crate::e2e_agent::check_keys(&out, &log, &mut r)?;
        }
        let b = bad_log_lines(&log);
        eprintln!(
            "xtask: e2e {name}: {} checks, {} failed, {b} warning/error log lines",
            r.checks,
            r.failures.len()
        );
        checks += r.checks;
        failures += r.failures.len();
        bad += b;
    }
    // Settings persistence: several boots on a scratch disk (its own sessions).
    if only.as_deref().is_none_or(|o| o == "settings") {
        let (r, b) = crate::e2e_settings::run(&rest, quiet, &out)?;
        eprintln!(
            "xtask: e2e settings: {} checks, {} failed, {b} warning/error log lines",
            r.checks,
            r.failures.len()
        );
        checks += r.checks;
        failures += r.failures.len();
        bad += b;
    }
    // Resolution and UI scale: several boots (its own sessions).
    if only.as_deref().is_none_or(|o| o == "display") {
        let (r, b) = crate::e2e_display::run(&rest, quiet, &out)?;
        eprintln!(
            "xtask: e2e display: {} checks, {} failed, {b} warning/error log lines",
            r.checks,
            r.failures.len()
        );
        checks += r.checks;
        failures += r.failures.len();
        bad += b;
    }
    // Settings → Network and the monitor's network graph: several boots (its own sessions).
    if only.as_deref().is_none_or(|o| o == "netui") {
        if crate::parse(&rest)?.no_net {
            eprintln!("xtask: e2e netui: skipped (--no-net)");
        } else {
            let (r, b) = crate::e2e_netui::run(&rest, quiet, &out)?;
            eprintln!(
                "xtask: e2e netui: {} checks, {} failed, {b} warning/error log lines",
                r.checks,
                r.failures.len()
            );
            checks += r.checks;
            failures += r.failures.len();
            bad += b;
        }
    }
    // The SSH server against the host's OpenSSH client: two boots (its own sessions).
    if only.as_deref().is_none_or(|o| o == "ssh") {
        if crate::parse(&rest)?.no_net {
            eprintln!("xtask: e2e ssh: skipped (--no-net)");
        } else {
            let (r, b) = crate::e2e_ssh::run(&rest, quiet, &out)?;
            eprintln!(
                "xtask: e2e ssh: {} checks, {} failed, {b} warning/error log lines",
                r.checks,
                r.failures.len()
            );
            checks += r.checks;
            failures += r.failures.len();
            bad += b;
        }
    }
    if failures == 0 && bad == 0 {
        eprintln!(
            "xtask: e2e PASSED ({checks} checks; screenshots in {})",
            out.display()
        );
        Ok(ExitCode::SUCCESS)
    } else {
        eprintln!(
            "xtask: e2e FAILED: {failures} of {checks} checks, {bad} warning/error log lines (see {})",
            out.display()
        );
        Ok(ExitCode::FAILURE)
    }
}

/// Kernel log lines at warning/error level, and panics.
pub(crate) fn bad_log_lines(log: &[String]) -> usize {
    // Log lines look like "[   0.001234 W0] ...": the level letter precedes the CPU number.
    let level = |l: &str| {
        l.strip_prefix('[')
            .and_then(|r| r.split(']').next())
            .and_then(|h| h.split_whitespace().nth(1))
            .and_then(|t| t.chars().next())
    };
    log.iter()
        .filter(|l| matches!(level(l), Some('W' | 'E')) || l.contains("PANIC"))
        .count()
}

fn run(s: &mut Session, out: &Path) -> Result<Report, String> {
    let mut r = Report::default();
    let (w, h) = s.screen;
    // 1. Static card + track.
    let img = shot(s, "card", out)?;
    r.check((img.w, img.h) == (w, h), || {
        format!("screendump is {}x{}, display {w}x{h}", img.w, img.h)
    });
    check_card(&img, &mut r, "card", &|_, _| false);
    let x1 = check_track_stable(s, out, &img, &mut r, "card")?;
    // 2. Animation moves, without trails.
    std::thread::sleep(Duration::from_millis(250));
    let img = shot(s, "anim", out)?;
    let x2 = check_track_stable(s, out, &img, &mut r, "anim")?;
    r.check(x1.is_some() && x2.is_some() && x1 != x2, || {
        format!("square did not move: {x1:?} -> {x2:?}")
    });
    // 3. Pointer: moves and clicks, corners included (track rows avoided: the animation
    //    repaints them).
    let clicks = [
        (100, h - 100, "left"),
        (0, 0, "left"),
        (w - 1, h - 1, "right"),
        (w - 1, 0, "middle"),
        (0, h - 1, "left"),
        (w / 2 + 3, h / 2 + TRACK_H + 100, "left"),
    ];
    for &(x, y, btn) in &clicks {
        s.move_to(x, y)?;
        let l = s.wait_serial("gfxdemo: pointer", Duration::from_secs(10))?;
        r.check(l.ends_with(&format!("gfxdemo: pointer {x},{y}")), || {
            format!("move to {x},{y}: kernel saw \"{l}\"")
        });
        s.button(btn, true)?;
        s.button(btn, false)?;
        let code = match btn {
            "left" => 0x110,
            "right" => 0x111,
            _ => 0x112,
        };
        let l = s.wait_serial("gfxdemo: click", Duration::from_secs(10))?;
        r.check(
            l.ends_with(&format!("gfxdemo: click {code:#x} at {x},{y}")),
            || format!("{btn} click at {x},{y}: kernel saw \"{l}\""),
        );
    }
    // Burst: 100 pointer packets back to back; none may be lost.
    let before = s.serial_lines().len();
    for i in 0..100 {
        s.move_to(200 + i, 300 + i % 50)?;
    }
    s.wait_serial("gfxdemo: pointer 299,349", Duration::from_secs(10))?;
    let got = s.serial_lines()[before..]
        .iter()
        .filter(|l| l.contains("gfxdemo: pointer "))
        .count();
    r.check(got == 100, || {
        format!("burst of 100 pointer packets: kernel saw {got}")
    });
    // 4. Keys: evdev codes for press and release, chords in order.
    let mut expect: Vec<(u32, &str)> = Vec::new();
    s.chord(&["a"])?;
    expect.extend([(30, "down"), (30, "up")]);
    s.type_text("Hi")?;
    expect.extend([
        (42, "down"),
        (35, "down"),
        (35, "up"),
        (42, "up"),
        (23, "down"),
        (23, "up"),
    ]);
    s.chord(&["ctrl", "alt", "delete"])?;
    expect.extend([
        (29, "down"),
        (56, "down"),
        (111, "down"),
        (111, "up"),
        (56, "up"),
        (29, "up"),
    ]);
    for (code, what) in &expect {
        let l = s.wait_serial("gfxdemo: key", Duration::from_secs(10))?;
        r.check(l.ends_with(&format!("gfxdemo: key {code} {what}")), || {
            format!("expected key {code} {what}, kernel saw \"{l}\"")
        });
    }
    std::thread::sleep(Duration::from_millis(100));
    // 5. Markers and the last key code on screen; everything else still the card.
    let img = shot(s, "input", out)?;
    let near = |x: u32, y: u32, cx: u32, cy: u32| x.abs_diff(cx) <= 4 && y.abs_diff(cy) <= 4;
    let (kx, ky, scale) = (16, h / 2 + TRACK_H + 12, 6);
    let in_text = |x: u32, y: u32| {
        (ky..ky + 5 * scale).contains(&y) && (kx..kx + 100 + 12 * scale).contains(&x)
    };
    let skip =
        |x: u32, y: u32| in_text(x, y) || clicks.iter().any(|&(cx, cy, _)| near(x, y, cx, cy));
    check_card(&img, &mut r, "input", &skip);
    for &(cx, cy, _) in &clicks {
        for d in -4i32..=4 {
            for (x, y) in [(cx as i32 + d, cy as i32), (cx as i32, cy as i32 + d)] {
                if x >= 0 && y >= 0 && (x as u32) < w && (y as u32) < h {
                    let got = img.at(x as u32, y as u32);
                    r.check(got == MARKER, || {
                        format!("click marker at {cx},{cy}: pixel ({x},{y}) is {got:06x}")
                    });
                }
            }
        }
    }
    let mut bad = 0;
    for dy in 0..5 * scale {
        for dx in 0..3 * 4 * scale {
            let want = if glyph_pixel(111, 3, scale, dx, dy) {
                TEXT
            } else {
                PANEL_BG
            };
            if img.at(kx + dx, ky + dy) != want {
                bad += 1;
            }
        }
    }
    r.check(bad == 0, || {
        format!("last key code \"06F\" not drawn correctly ({bad} pixels)")
    });
    check_track_stable(s, out, &img, &mut r, "input")?;
    Ok(r)
}
