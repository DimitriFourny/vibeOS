//! `cargo xtask e2e`, network UI phase (`--only netui`): Settings → Network and the System
//! Monitor's network graph, with the hermetic host servers. Boots on a scratch disk
//! (`target/e2e/netui.img`, recreated every run):
//!
//! 1. Settings → Network shows the DHCP address 10.0.2.15/24 (the page's status line in the
//!    log, the accent status icon in pixels). Manual: an invalid address shows its message
//!    (red pixels under the field); 10.0.2.20/24 with gateway 10.0.2.2 is applied with Enter;
//!    the page follows the change through its net watch (status line "Manual | 10.0.2.20"),
//!    and the cable going down and up (QMP `set_link`).
//!    In the Terminal, `ifconfig` shows 10.0.2.20/24 and `curl` reaches the host server.
//!    The System Monitor, opened before a `wget` of the 8 MiB file, shows the burst in its
//!    network graph (graph-coloured pixels that were not there before) and in its trace.
//!    Shut down: the host reads `mode = static` / `address = 10.0.2.20/24` from `net.conf`.
//! 2. Reboot: init applies the file (its log line, the kernel's static address); the page
//!    shows the manual address; Automatic + Apply: DHCP returns (10.0.2.15); shut down:
//!    the file says `mode = dhcp`.
//! 3. A corrupt `net.conf` (written from the host): exactly one init line, DHCP address.
//! 4. `--no-net`: the page shows "No network adapter" (log line; grey icon, no config card).
//!
//! Positions are relative to window geometry read from `wmlog`, at 100 %. Screenshots:
//! `target/e2e/netui-*.png`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::e2e::{Image, Report, shot};
use crate::e2e_net::{has, run_cmd};
use crate::screenshot::{Session, SessionOpts};

const READY: &str = "compositor: ready";
const DISK_MIB: u64 = 48;

fn sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

#[derive(Clone, Copy, Debug, Default)]
struct R {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

/// Content rectangle of the next `wmlog` line of window `title`.
fn content(s: &mut Session, title: &str) -> Result<R, String> {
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
    // frame X,Y WxH content X,Y WxH
    rect(
        f.get(4).copied().unwrap_or(""),
        f.get(5).copied().unwrap_or(""),
    )
    .ok_or_else(|| format!("bad wmlog line {line:?}"))
}

fn click(s: &mut Session, x: i32, y: i32) -> Result<(), String> {
    s.move_to(x.max(0) as u32, y.max(0) as u32)?;
    sleep(30);
    s.button("left", true)?;
    sleep(20);
    s.button("left", false)
}

/// Pixels of `r` for which `f(r, g, b)` holds.
fn count(img: &Image, r: R, f: impl Fn(i32, i32, i32) -> bool) -> u32 {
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

fn teal(r: i32, g: i32, b: i32) -> bool {
    g > r + 50 && b > r + 40
}

fn red(r: i32, g: i32, b: i32) -> bool {
    r > g + 60 && r > b + 40
}

/// The monitor's received (violet) and sent (amber) graph colours, light theme.
fn net_ink(r: i32, g: i32, b: i32) -> bool {
    (b > g + 40 && r > g + 15) || (r > b + 60 && g > b + 20)
}

/// Opens an app from the launcher (waits for its `shown` line); leaves the serial cursor
/// where it was before the app started, so its first lines can still be waited for.
fn launch(s: &mut Session, query: &str, shown: &str) -> Result<(), String> {
    s.chord(&["meta_l"])?;
    sleep(400);
    s.type_text(query)?;
    sleep(200);
    let mark = s.position();
    s.chord(&["ret"])?;
    s.wait_serial(shown, Duration::from_secs(10))?;
    s.rewind(mark);
    Ok(())
}

// Settings → Network at 100 %, relative to the content origin.
const SIDEBAR_NETWORK: (i32, i32) = (80, 71 + 38 * 2);
const SEG_AUTO: (i32, i32) = (370, 367);
const SEG_MANUAL: (i32, i32) = (626, 367);
const ADDR_FIELD: (i32, i32) = (476, 411);
const APPLY_AUTO: (i32, i32) = (716, 450);
const STATUS_ICON: R = R {
    x: 236,
    y: 100,
    w: 44,
    h: 44,
};

fn rel(c: R, p: (i32, i32)) -> (i32, i32) {
    (c.x + p.0, c.y + p.1)
}

/// Opens Settings on the Network page; returns its content rectangle.
/// (The serial cursor is left before the app's first status line.)
fn network_page(s: &mut Session) -> Result<R, String> {
    launch(s, "sett", "settings: window shown")?;
    let mark = s.position();
    let c = content(s, "Settings")?;
    sleep(300);
    let (x, y) = rel(c, SIDEBAR_NETWORK);
    click(s, x, y)?;
    sleep(500);
    s.rewind(mark);
    Ok(c)
}

struct Phase<'a> {
    rest: &'a [String],
    quiet: bool,
    out: &'a Path,
    disk: PathBuf,
    bad: usize,
    nettest: String,
}

impl Phase<'_> {
    fn boot(&self, no_net: bool) -> Result<Session, String> {
        let mut common = crate::parse(self.rest)?;
        common.disk = Some(self.disk.display().to_string());
        common.no_net |= no_net;
        let mut append = String::from("wmlog swcursor");
        for a in [self.nettest.as_str(), common.append.as_str()] {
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

    fn finish(&mut self, s: Session, name: &str) -> Vec<String> {
        let log = s.serial_lines();
        let _ = std::fs::write(
            self.out.join(format!("serial-netui-{name}.log")),
            log.join("\n") + "\n",
        );
        s.quit();
        self.bad += crate::e2e::bad_log_lines(&log);
        log
    }

    fn read_conf(&self) -> Result<String, String> {
        let mut fs = vibe_fs::host::open_image(&self.disk, true)?;
        let d = fs
            .read_file("/etc/net.conf")
            .map_err(|e| format!("host read: {e}"))?;
        Ok(String::from_utf8_lossy(&d).into_owned())
    }
}

/// Quick menu → Shut down; waits for the power off.
fn shut_down(s: &mut Session, r: &mut Report, tag: &str) -> Result<(), String> {
    let (w, h) = (s.screen.0 as i32, s.screen.1 as i32);
    click(s, w - 8 - 6 - 19, h - 8 - 24)?;
    sleep(300);
    s.chord(&["up"])?;
    sleep(100);
    let _ = s.chord(&["ret"]);
    let off = s.wait_serial("power off requested", Duration::from_secs(10));
    r.check(off.is_ok(), || format!("{tag}: no clean power off"));
    sleep(800);
    Ok(())
}

/// Boot 1, second half: Terminal (ifconfig, curl, wget) with the System Monitor watching.
fn terminal_and_monitor(
    s: &mut Session,
    r: &mut Report,
    out: &Path,
    http: u16,
) -> Result<(), String> {
    launch(s, "term", "terminal: window shown")?;
    s.wait_serial("terminal: first output painted", Duration::from_secs(10))?;
    sleep(300);
    let rows = run_cmd(s, "ifconfig", 10, |rows| has(rows, "inet 127.0.0.1"))?;
    r.check(has(&rows, "inet 10.0.2.20/24"), || {
        format!("ifconfig after Apply: {rows:?}")
    });
    r.check(!has(&rows, "DHCP"), || format!("ifconfig flags: {rows:?}"));
    let rows = run_cmd(
        s,
        &format!("curl http://10.0.2.2:{http}/hello"),
        10,
        |rows| has(rows, "hello from the host") || has(rows, "curl:"),
    )?;
    r.check(rows.iter().any(|l| l == "hello from the host"), || {
        format!("curl from 10.0.2.20: {rows:?}")
    });
    shot(s, "netui-03-terminal", out)?;
    // The monitor (traced) on top of the terminal; its graph before and after the burst.
    s.serial_line("run /bin/monitor --trace &")?;
    s.wait_serial("monitor: window shown", Duration::from_secs(10))?;
    let m = content(s, "System Monitor")?;
    s.wait_serial("monitor: sample 3 ", Duration::from_secs(8))?;
    // The network card: right two fifths of the second row of cards.
    let graph = R {
        x: m.x + m.w * 3 / 5 + 16,
        y: m.y + m.h * 55 / 100,
        w: m.w * 2 / 5 - 48,
        h: m.h * 30 / 100,
    };
    let before = count(&shot(s, "netui-04-monitor-idle", out)?, graph, net_ink);
    // Traffic from the serial console's shell, so the monitor stays on top, untouched.
    s.serial_line(&format!(
        "run /bin/wget -O /data/big.bin http://10.0.2.2:{http}/big.bin &"
    ))?;
    let saved = s.wait_serial("saved [", Duration::from_secs(60));
    r.check(saved.is_ok(), || {
        "wget from the serial shell did not finish".into()
    });
    // Two more samples so the burst is on the graph.
    let n0 = s
        .serial_lines()
        .iter()
        .filter(|l| l.contains("monitor: sample "))
        .count();
    for _ in 0..60 {
        let n = s
            .serial_lines()
            .iter()
            .filter(|l| l.contains("monitor: sample "))
            .count();
        if n >= n0 + 2 {
            break;
        }
        sleep(100);
    }
    let img = shot(s, "netui-05-monitor-traffic", out)?;
    let after = count(&img, graph, net_ink);
    r.check(after > before + 150, || {
        format!("monitor network graph: {before} -> {after} graph pixels after an 8 MiB download")
    });
    let peak_in = s
        .serial_lines()
        .iter()
        .filter_map(|l| l.split(" net ").nth(1))
        .filter_map(|v| v.split_whitespace().next()?.parse::<u64>().ok())
        .max()
        .unwrap_or(0);
    r.check(peak_in > 1 << 20, || {
        format!("monitor trace: peak receive rate {peak_in} B/s (want > 1 MiB/s)")
    });
    Ok(())
}

pub fn run(rest: &[String], quiet: bool, out: &Path) -> Result<(Report, usize), String> {
    let disk = out.join("netui.img");
    let _ = std::fs::remove_file(&disk);
    let fs = vibe_fs::host::create_image(&disk, DISK_MIB << 20)?;
    drop(fs);
    let servers = crate::netserve::Servers::start()?;
    let mut p = Phase {
        rest,
        quiet,
        out,
        disk,
        bad: 0,
        nettest: servers.cmdline(),
    };
    let mut r = Report::default();

    // 1. DHCP shown; Manual 10.0.2.20/24 applied; used by the tools; monitor; shut down.
    let mut s = p.boot(false)?;
    let c = network_page(&mut s)?;
    let st = s.wait_serial("settings: network connected: DHCP", Duration::from_secs(10));
    r.check(
        st.as_deref()
            .is_ok_and(|l| l.contains("10.0.2.15 / 24") && l.contains("gateway 10.0.2.2")),
        || format!("boot 1: DHCP status {st:?}"),
    );
    let img = shot(&mut s, "netui-01-dhcp", out)?;
    let icon = R {
        x: c.x + STATUS_ICON.x,
        y: c.y + STATUS_ICON.y,
        ..STATUS_ICON
    };
    let n = count(&img, icon, teal);
    r.check(n > 40, || {
        format!("boot 1: status icon not accent ({n} px)")
    });
    let (x, y) = rel(c, SEG_MANUAL);
    click(&mut s, x, y)?;
    sleep(300);
    let (x, y) = rel(c, ADDR_FIELD);
    click(&mut s, x, y)?;
    s.chord(&["ctrl", "a"])?;
    s.type_text("10.0.2.256")?;
    sleep(400);
    let img = shot(&mut s, "netui-02-invalid", out)?;
    let err_area = R {
        x: c.x + 370,
        y: c.y + 426,
        w: 400,
        h: 40,
    };
    let n = count(&img, err_area, red);
    r.check(n > 60, || {
        format!("boot 1: no validation message ({n} red px)")
    });
    s.chord(&["ctrl", "a"])?;
    let mark = s.position();
    s.type_text("10.0.2.20")?;
    sleep(200);
    s.chord(&["ret"])?;
    let ap = s.wait_serial("settings: network static", Duration::from_secs(10));
    r.check(
        ap.as_deref().is_ok_and(|l| {
            l.contains("static 10.0.2.20/24 gw 10.0.2.2 dns 10.0.2.3 applied and saved")
        }),
        || format!("boot 1: apply {ap:?}"),
    );
    s.rewind(mark);
    let live = s.wait_serial(
        "settings: network connected: Manual",
        Duration::from_secs(10),
    );
    r.check(
        live.as_deref().is_ok_and(|l| l.contains("10.0.2.20 / 24")),
        || format!("boot 1: the page did not follow the change: {live:?}"),
    );
    sleep(300);
    shot(&mut s, "netui-02b-manual-applied", out)?;
    // The cable, from the host: the page follows the carrier both ways.
    s.qmp("set_link", Some(r#"{"name":"n0","up":false}"#))?;
    let down = s.wait_serial("settings: network disconnected", Duration::from_secs(10));
    r.check(down.is_ok(), || {
        "boot 1: the page did not show the link going down".into()
    });
    sleep(300);
    shot(&mut s, "netui-02c-link-down", out)?;
    s.qmp("set_link", Some(r#"{"name":"n0","up":true}"#))?;
    let up = s.wait_serial(
        "settings: network connected: Manual",
        Duration::from_secs(10),
    );
    r.check(up.is_ok(), || {
        "boot 1: the page did not show the link coming back".into()
    });
    terminal_and_monitor(&mut s, &mut r, out, servers.http)?;
    shut_down(&mut s, &mut r, "boot 1")?;
    p.finish(s, "1");
    let conf = p.read_conf().unwrap_or_else(|e| e);
    r.check(
        conf.contains("mode = static")
            && conf.contains("address = 10.0.2.20/24")
            && conf.contains("gateway = 10.0.2.2"),
        || format!("net.conf after boot 1: {conf:?}"),
    );

    // 2. Applied at boot; back to Automatic through the page.
    let mut s = p.boot(false)?;
    let init = s.find_serial("init: network configured from");
    r.check(init.is_some(), || {
        "boot 2: init did not apply net.conf".into()
    });
    let c = network_page(&mut s)?;
    let st = s.wait_serial(
        "settings: network connected: Manual",
        Duration::from_secs(10),
    );
    r.check(
        st.as_deref().is_ok_and(|l| l.contains("10.0.2.20 / 24")),
        || format!("boot 2: status {st:?}"),
    );
    let (x, y) = rel(c, SEG_AUTO);
    click(&mut s, x, y)?;
    sleep(300);
    let mark = s.position();
    let (x, y) = rel(c, APPLY_AUTO);
    click(&mut s, x, y)?;
    let ap = s.wait_serial("settings: network dhcp", Duration::from_secs(10));
    r.check(
        ap.as_deref().is_ok_and(|l| l.contains("applied and saved")),
        || format!("boot 2: apply DHCP {ap:?}"),
    );
    s.rewind(mark);
    let back = s.wait_serial("settings: network connected: DHCP", Duration::from_secs(10));
    r.check(
        back.as_deref().is_ok_and(|l| l.contains("10.0.2.15 / 24")),
        || format!("boot 2: DHCP did not return: {back:?}"),
    );
    sleep(300);
    shot(&mut s, "netui-06-back-to-dhcp", out)?;
    shut_down(&mut s, &mut r, "boot 2")?;
    let log = p.finish(s, "2");
    r.check(
        log.iter()
            .any(|l| l.contains("net: 10.0.2.20/24 gateway 10.0.2.2 dns 10.0.2.3 (static)")),
        || "boot 2: the kernel never had the static address".into(),
    );
    let conf = p.read_conf().unwrap_or_else(|e| e);
    r.check(conf.contains("mode = dhcp"), || {
        format!("net.conf after boot 2: {conf:?}")
    });

    // 3. A corrupt file: one line from init, DHCP.
    {
        let mut fs = vibe_fs::host::open_image(&p.disk, false)?;
        let mut junk = b"mode = static\naddress = 999.1.1.1/77\n\x00\xff garbage\n".to_vec();
        junk.extend((0..200u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8));
        fs.write_file("/etc/net.conf", &junk)
            .map_err(|e| format!("host write: {e}"))?;
        fs.sync().map_err(|e| format!("host sync: {e}"))?;
    }
    let s = p.boot(false)?;
    sleep(500);
    let log = p.finish(s, "3");
    let lines: Vec<&String> = log
        .iter()
        .filter(|l| l.contains("init:") && l.contains("net.conf"))
        .collect();
    r.check(lines.len() == 1 && lines[0].contains("using DHCP"), || {
        format!("boot 3: init lines about net.conf: {lines:?}")
    });
    r.check(
        log.iter()
            .any(|l| l.contains("net: 10.0.2.15/24") && l.contains("(dhcp)")),
        || "boot 3: no DHCP address".into(),
    );

    // 4. No adapter.
    let mut s = p.boot(true)?;
    let c = network_page(&mut s)?;
    let st = s.wait_serial(
        "settings: network no network adapter",
        Duration::from_secs(10),
    );
    r.check(st.is_ok(), || format!("boot 4: status {st:?}"));
    let img = shot(&mut s, "netui-07-no-adapter", out)?;
    let icon = R {
        x: c.x + STATUS_ICON.x,
        y: c.y + STATUS_ICON.y,
        ..STATUS_ICON
    };
    let (t, ink) = (
        count(&img, icon, teal),
        count(&img, icon, |r, g, b| r < 160 && g < 160 && b < 160),
    );
    r.check(t == 0 && ink > 40, || {
        format!("boot 4: status icon teal {t} px, grey {ink} px (want a grey icon)")
    });
    p.finish(s, "4");
    drop(servers);
    let bad = p.bad;
    Ok((r, bad))
}
