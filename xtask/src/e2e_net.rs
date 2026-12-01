//! `cargo xtask e2e`, network phase: boots the desktop with a scratch data disk and the
//! hermetic host servers (`netserve`), opens the Terminal and uses the network tools like a
//! user:
//!
//! * `ifconfig` shows the DHCP address 10.0.2.15/24, the MAC, gateway and DNS;
//! * `ping -c 3 10.0.2.2` gets three replies and prints the statistics;
//! * `curl http://10.0.2.2:PORT/hello` prints the page;
//! * `host host.test 10.0.2.2:DNSPORT` resolves through the test DNS responder;
//! * `wget` of the 8 MiB file saves it to `/data`, and `cksum` in the guest prints the CRC
//!   and size the host computes for the same bytes;
//! * an endless `ping` is interrupted with Ctrl-C: the summary is printed, the prompt is back;
//! * `nc` to the host's TCP and UDP echo servers: typed lines come back; Ctrl-D ends TCP;
//! * HTTPS against the `openssl s_server` peers (`tlsserve`; skipped without OpenSSL 3+):
//!   `curl https://tls.test:PORT/hello` prints the page, `wget` of the 8 MiB file over HTTPS
//!   gives the host's checksum, an expired and an untrusted certificate are refused with
//!   their messages;
//! * the log holds no panic.
//!
//! Screenshots: `target/e2e/net-*.png`.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use crate::e2e::{Report, shot};
use crate::netserve;
use crate::screenshot::Session;

/// Ports of the servers started for this phase (set by `e2e::main` before the boot).
pub static PORTS: OnceLock<(u16, u16, u16, u16)> = OnceLock::new();
/// Ports of the TLS servers: (good RSA, expired, untrusted), when they run.
pub static TLS_PORTS: OnceLock<(u16, u16, u16)> = OnceLock::new();

const DISK_MIB: u64 = 48;

pub fn prepare_disk(out: &Path) -> Result<String, String> {
    let p: PathBuf = out.join("net-disk.img");
    let mut fs = vibe_fs::host::create_image(&p, DISK_MIB << 20)?;
    // User certificates (`/data/etc/ssl/certs`), for the trust-store log lines: the test CA
    // (a CA), the wrong-host server's leaf (no CA flag: pinned) and a truncated certificate
    // (refused).
    if let Some(certs) = crate::tlsserve::test_certs(&crate::root()) {
        let e = |x: vibe_fs::Error| x.to_string();
        let dir = fs.mkdir_all("/etc/ssl/certs").map_err(e)?;
        let ca = std::fs::read_to_string(certs.join("ca.pem")).map_err(|e| e.to_string())?;
        let wrong =
            std::fs::read_to_string(certs.join("wronghost.pem")).map_err(|e| e.to_string())?;
        let end = "-----END CERTIFICATE-----\n";
        let leaf = &wrong[..wrong.find(end).ok_or("bad PEM")? + end.len()];
        // A CA unrelated to every test server (the X.509 corpus's throw-away root): trusting it
        // changes no verdict of this phase.
        let corpus_root =
            std::fs::read(crate::root().join("libs/tls/tests/data/x509/certs/root.der"))
                .map_err(|e| e.to_string())?;
        let other_ca = format!(
            "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
            base64(&corpus_root)
        );
        let mut der = std::fs::read(certs.join("ca.der")).map_err(|e| e.to_string())?;
        der.truncate(der.len() - 10);
        let broken = format!(
            "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
            base64(&der)
        );
        for (name, text) in [
            ("user-ca.pem", ca.as_str()),
            // A name that would hide its own log line on a terminal (ESC [8m: invisible).
            ("evil\x1b[8m.pem", other_ca.as_str()),
            ("pinned.pem", leaf),
            ("broken.pem", &broken),
        ] {
            let f = fs.create(dir, name, vibe_fs::Kind::File).map_err(e)?;
            fs.write_at(f, 0, text.as_bytes()).map_err(e)?;
        }
    }
    fs.sync().map_err(|e| e.to_string())?;
    Ok(p.display().to_string())
}

fn base64(b: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                s.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                s.push('=');
            }
        }
    }
    s
}

fn sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

/// The terminal's visible text (Ctrl+Shift+F11 dumps it to the serial log).
pub(crate) fn dump(s: &mut Session) -> Result<Vec<String>, String> {
    let before = s
        .serial_lines()
        .iter()
        .filter(|l| l.contains("terminal: end of screen"))
        .count();
    s.chord(&["ctrl", "shift", "f11"])?;
    for _ in 0..100 {
        let n = s
            .serial_lines()
            .iter()
            .filter(|l| l.contains("terminal: end of screen"))
            .count();
        if n > before {
            break;
        }
        sleep(50);
    }
    let lines = s.serial_lines();
    let end = lines
        .iter()
        .rposition(|l| l.contains("terminal: end of screen"))
        .ok_or("no terminal dump")?;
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

pub(crate) fn type_line(s: &mut Session, text: &str) -> Result<(), String> {
    s.type_text(text)?;
    s.chord(&["ret"])
}

/// Runs a command on a cleared screen and waits until a row satisfies `done` (or `secs`).
pub(crate) fn run_cmd(
    s: &mut Session,
    cmd: &str,
    secs: u64,
    done: impl Fn(&[String]) -> bool,
) -> Result<Vec<String>, String> {
    type_line(s, "clear")?;
    sleep(150);
    type_line(s, cmd)?;
    let t0 = std::time::Instant::now();
    loop {
        sleep(250);
        let rows = dump(s)?;
        if done(&rows) || t0.elapsed() > Duration::from_secs(secs) {
            return Ok(rows);
        }
    }
}

/// The last non-empty row.
fn last_line(rows: &[String]) -> &str {
    rows.iter()
        .rev()
        .find(|l| !l.is_empty())
        .map_or("", |l| l.as_str())
}

pub(crate) fn has(rows: &[String], text: &str) -> bool {
    rows.iter().any(|r| r.contains(text))
}

pub fn run(s: &mut Session, out: &Path) -> Result<Report, String> {
    let mut r = Report::default();
    let (http, tcp, udp, dns) = *PORTS.get().ok_or("servers not started")?;
    sleep(300);
    s.chord(&["alt", "f1"])?;
    sleep(300);
    s.type_text("term")?;
    s.chord(&["ret"])?;
    s.wait_serial("terminal: window shown", Duration::from_secs(10))?;
    s.wait_serial("terminal: first output painted", Duration::from_secs(10))?;
    sleep(300);
    let prompt = dump(s)?.get(1).cloned().unwrap_or_default();
    r.check(prompt.starts_with("vibe:/data"), || {
        format!("prompt {prompt:?}: no /data")
    });

    // 1. ifconfig.
    let rows = run_cmd(s, "ifconfig", 10, |rows| has(rows, "inet 127.0.0.1"))?;
    r.check(has(&rows, "inet 10.0.2.15/24"), || {
        format!("ifconfig: {rows:?}")
    });
    r.check(has(&rows, "ether 52:54:00:12:34:56"), || {
        format!("ifconfig MAC: {rows:?}")
    });
    r.check(has(&rows, "gateway 10.0.2.2  dns 10.0.2.3"), || {
        format!("ifconfig gateway/dns: {rows:?}")
    });
    r.check(has(&rows, "flags=<UP,RUNNING,DHCP>"), || {
        format!("ifconfig flags: {rows:?}")
    });
    shot(s, "net-01-ifconfig", out)?;

    // 2. ping -c 3.
    let rows = run_cmd(s, "ping -c 3 10.0.2.2", 15, |rows| {
        has(rows, "rtt min/avg/max")
    })?;
    let replies = rows
        .iter()
        .filter(|l| l.starts_with("64 bytes from 10.0.2.2: icmp_seq="))
        .count();
    r.check(replies == 3, || format!("ping replies: {rows:?}"));
    r.check(
        has(&rows, "3 packets transmitted, 3 received, 0% packet loss"),
        || format!("ping summary: {rows:?}"),
    );
    shot(s, "net-02-ping", out)?;

    // 3. curl.
    let rows = run_cmd(
        s,
        &format!("curl http://10.0.2.2:{http}/hello"),
        10,
        |rows| has(rows, "hello from the host"),
    )?;
    r.check(rows.iter().any(|l| l == "hello from the host"), || {
        format!("curl: {rows:?}")
    });

    // 4. DNS through the test responder.
    let rows = run_cmd(s, &format!("host alias.test 10.0.2.2:{dns}"), 10, |rows| {
        has(rows, "has address") || has(rows, "not found")
    })?;
    r.check(has(&rows, "alias.test is an alias for host.test."), || {
        format!("host alias: {rows:?}")
    });
    r.check(has(&rows, "host.test has address 10.0.2.2"), || {
        format!("host address: {rows:?}")
    });

    // 5. wget of the big file, checked with cksum against the host's computation.
    let rows = run_cmd(
        s,
        &format!("wget http://10.0.2.2:{http}/big.bin"),
        60,
        |rows| has(rows, "saved [") || has(rows, "wget:"),
    )?;
    let want_len = netserve::BIG_LEN;
    r.check(
        has(&rows, &format!("saved [{want_len}/{want_len}]")),
        || format!("wget: {rows:?}"),
    );
    r.check(has(&rows, "100% [=============================="), || {
        format!("wget progress: {rows:?}")
    });
    shot(s, "net-03-wget", out)?;
    let crc = netserve::posix_cksum(&netserve::big_body());
    let rows = run_cmd(s, "cksum big.bin", 20, |rows| has(rows, " big.bin"))?;
    let want = format!("{crc} {want_len} big.bin");
    r.check(rows.contains(&want), || {
        format!("cksum: want {want:?}, got {rows:?}")
    });

    // 6. Ctrl-C on an endless ping prints the statistics.
    type_line(s, "clear")?;
    sleep(150);
    type_line(s, "ping 10.0.2.2")?;
    sleep(2600);
    s.chord(&["ctrl", "c"])?;
    sleep(500);
    let rows = dump(s)?;
    let k = rows.iter().position(|l| l == "^C");
    r.check(
        k.is_some_and(|k| {
            rows.get(k + 1)
                .is_some_and(|l| l == "--- 10.0.2.2 ping statistics ---")
        }),
        || format!("ping Ctrl-C: {rows:?}"),
    );
    r.check(
        rows.iter()
            .any(|l| l.contains("packets transmitted") && l.contains("0% packet loss")),
        || format!("ping Ctrl-C summary: {rows:?}"),
    );
    r.check(last_line(&rows).starts_with("vibe:"), || {
        format!("no prompt after Ctrl-C: {rows:?}")
    });
    shot(s, "net-04-ctrlc", out)?;

    // 7. nc both ways: typed lines go to the host's echo servers and come back; Ctrl-D
    //    half-closes TCP (the echo server then closes, nc exits); UDP ends with Ctrl-C.
    type_line(s, "clear")?;
    sleep(150);
    type_line(s, &format!("nc 10.0.2.2 {tcp}"))?;
    sleep(800);
    type_line(s, "echo me over tcp")?;
    sleep(800);
    s.chord(&["ctrl", "d"])?;
    sleep(800);
    let rows = dump(s)?;
    let echoed = rows.iter().filter(|l| *l == "echo me over tcp").count();
    r.check(echoed == 2, || format!("nc tcp (typed + echoed): {rows:?}"));
    r.check(last_line(&rows).starts_with("vibe:"), || {
        format!("nc did not exit after Ctrl-D: {rows:?}")
    });
    type_line(s, "clear")?;
    sleep(150);
    type_line(s, &format!("nc -u 10.0.2.2 {udp}"))?;
    sleep(800);
    type_line(s, "datagram")?;
    sleep(800);
    s.chord(&["ctrl", "c"])?;
    sleep(500);
    let rows = dump(s)?;
    r.check(
        rows.iter().filter(|l| *l == "datagram").count() == 2,
        || format!("nc udp: {rows:?}"),
    );
    shot(s, "net-05-nc", out)?;

    // 8. HTTPS.
    match TLS_PORTS.get() {
        None => eprintln!("xtask: e2e net: HTTPS skipped (no TLS test servers)"),
        Some(&(good, expired, untrusted)) => {
            let rows = run_cmd(
                s,
                &format!("curl https://tls.test:{good}/hello"),
                20,
                |rows| has(rows, "hello over TLS 1.3") || has(rows, "curl:"),
            )?;
            r.check(has(&rows, "hello over TLS 1.3"), || {
                format!("curl https: {rows:?}")
            });
            // The trust store logged each user certificate (console, not curl's output).
            let log = s.serial_lines();
            for want in [
                "tls: /data/etc/ssl/certs/user-ca.pem: trusting CA ",
                "tls: /data/etc/ssl/certs/pinned.pem: trusting pinned server certificate ",
                "tls: /data/etc/ssl/certs/broken.pem: refused ",
                "tls: /data/etc/ssl/certs/evil\\x1b[8m.pem: trusting CA ",
                "tls: user certificates: 2 CA, 1 pinned, 1 refused",
            ] {
                r.check(log.iter().any(|l| l.contains(want)), || {
                    format!("no log line {want:?}")
                });
            }
            let rows = run_cmd(
                s,
                &format!("curl https://tls.test:{expired}/hello"),
                20,
                |rows| has(rows, "curl:"),
            )?;
            r.check(
                has(
                    &rows,
                    "curl: (60) SSL certificate problem: certificate has expired",
                ),
                || format!("curl expired: {rows:?}"),
            );
            let rows = run_cmd(
                s,
                &format!("wget https://tls.test:{untrusted}/hello"),
                20,
                |rows| has(rows, "wget:"),
            )?;
            r.check(
                has(&rows, "cannot verify tls.test's certificate") && has(&rows, "not trusted"),
                || format!("wget untrusted: {rows:?}"),
            );
            let rows = run_cmd(
                s,
                &format!(
                    "wget -O tls-big.bin https://tls.test:{good}/big.bin && cksum tls-big.bin"
                ),
                90,
                |rows| {
                    has(rows, "wget:")
                        || rows.iter().any(|l| {
                            l.ends_with(" tls-big.bin")
                                && l.starts_with(|c: char| c.is_ascii_digit())
                        })
                },
            )?;
            let crc = netserve::posix_cksum(&netserve::big_body());
            r.check(
                has(&rows, &format!("{crc} {} tls-big.bin", netserve::BIG_LEN)),
                || format!("wget https big: {rows:?}"),
            );
        }
    }
    shot(s, "net-06-https", out)?;

    // 9. Clean log.
    let log = s.serial_lines();
    let bad: Vec<&String> = log
        .iter()
        .filter(|l| l.contains("panic in pid") || l.contains("VIBEOS-PANIC"))
        .collect();
    r.check(bad.is_empty(), || format!("bad log lines: {bad:?}"));
    Ok(r)
}
