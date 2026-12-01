//! `cargo xtask e2e`, ssh phase: the host's OpenSSH client against the guest's `sshd`.
//! Two headless boots (no display: `--gpu none`) on a scratch disk with a throw-away key
//! authorized from the host, the guest's port 22 forwarded from 127.0.0.1 only:
//!
//! 1. `exec`: output and exit status (`echo`, a pipeline, a failing command, `exit 7`), a
//!    1 MiB upload through stdin and the same bytes downloaded back (windows both ways),
//!    an interactive pty session (`ssh -tt`) typing a command, Ctrl-C ending a running
//!    `grep` by the Ctrl-C rule (status 130 at the prompt), a stranger's key refused,
//!    password authentication not offered, two connections at once; the serial log names
//!    the key's fingerprint and never the host key.
//! 2. Reboot on the same disk: the host key is the same (`StrictHostKeyChecking=yes`
//!    against the known_hosts the first boot wrote) and matches the `.pub` file on disk.
//!
//! Hermetic and private: keys and known_hosts under `target/e2e/ssh/`; every `ssh` runs
//! with `-F /dev/null`, `IdentitiesOnly`, no agent, `BatchMode`, a connect timeout; nothing
//! in `~/.ssh` is read or written. Skipped when the host has no `ssh` client.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::e2e::Report;
use crate::qemu::Gpu;
use crate::screenshot::{Session, SessionOpts};

const READY: &str = "sshd: listening on port 22";

fn ssh_available() -> bool {
    Command::new("ssh")
        .arg("-V")
        .stderr(Stdio::null())
        .status()
        .is_ok()
        && Command::new("ssh-keygen")
            .arg("-?")
            .stderr(Stdio::null())
            .status()
            .is_ok()
}

fn keygen(path: &Path) -> Result<(), String> {
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(path.with_extension("pub"));
    let st = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "vibeos-e2e", "-f"])
        .arg(path)
        .stdin(Stdio::null())
        .status()
        .map_err(|e| format!("ssh-keygen: {e}"))?;
    if !st.success() {
        return Err("ssh-keygen failed".into());
    }
    Ok(())
}

/// A free TCP port on the host's loopback (bound and released).
fn free_port() -> Result<u16, String> {
    let l = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    Ok(l.local_addr().map_err(|e| e.to_string())?.port())
}

struct Out {
    status: i32,
    stdout: Vec<u8>,
    stderr: String,
}

impl Out {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
}

/// Input for `ssh`: chunks written with pauses (typing into a running program).
type Script = Vec<(Duration, Vec<u8>)>;

struct Host {
    dir: PathBuf,
    port: u16,
    /// `StrictHostKeyChecking` value.
    strict: &'static str,
}

impl Host {
    fn ssh(
        &self,
        key: &str,
        extra: &[&str],
        cmd: Option<&str>,
        input: Option<Script>,
    ) -> Result<Out, String> {
        let d = &self.dir;
        let mut c = Command::new("ssh");
        c.args(["-F", "/dev/null"])
            .args(["-o", "IdentitiesOnly=yes", "-o", "IdentityAgent=none"])
            .arg("-o")
            .arg(format!(
                "UserKnownHostsFile={}",
                d.join("known_hosts").display()
            ))
            .args([
                "-o",
                "GlobalKnownHostsFile=/dev/null",
                "-o",
                "BatchMode=yes",
            ])
            .arg("-o")
            .arg(format!("StrictHostKeyChecking={}", self.strict))
            .args(["-o", "ConnectTimeout=20", "-o", "ConnectionAttempts=1"])
            .args([
                "-o",
                "ControlMaster=no",
                "-o",
                "ControlPath=none",
                "-o",
                "UpdateHostKeys=no",
            ])
            .args([
                "-o",
                "PasswordAuthentication=no",
                "-o",
                "KbdInteractiveAuthentication=no",
            ])
            .args(["-o", "LogLevel=ERROR"])
            .arg("-i")
            .arg(d.join(key))
            .args(["-p", &self.port.to_string()])
            .args(extra)
            .arg("vibe@127.0.0.1");
        if let Some(cmd) = cmd {
            c.arg(cmd);
        }
        c.stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let mut child = c.spawn().map_err(|e| format!("ssh: {e}"))?;
        if let Some(script) = input {
            let mut w = child.stdin.take().unwrap();
            std::thread::spawn(move || {
                for (pause, bytes) in script {
                    std::thread::sleep(pause);
                    if w.write_all(&bytes).is_err() {
                        return;
                    }
                    let _ = w.flush();
                }
            });
        }
        let mut so = child.stdout.take().unwrap();
        let mut se = child.stderr.take().unwrap();
        let t_out = std::thread::spawn(move || {
            let mut v = Vec::new();
            let _ = so.read_to_end(&mut v);
            v
        });
        let t_err = std::thread::spawn(move || {
            let mut v = String::new();
            let _ = se.read_to_string(&mut v);
            v
        });
        let deadline = Instant::now() + Duration::from_secs(90);
        let status = loop {
            if let Some(st) = child.try_wait().map_err(|e| e.to_string())? {
                break st.code().unwrap_or(-1);
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("ssh {cmd:?} did not finish in 90 s"));
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        Ok(Out {
            status,
            stdout: t_out.join().unwrap_or_default(),
            stderr: t_err.join().unwrap_or_default(),
        })
    }
}

fn boot(rest: &[String], quiet: bool, disk: &Path, port: u16) -> Result<Session, String> {
    let mut common = crate::parse(rest)?;
    common.disk = Some(disk.display().to_string());
    common.gpu = Gpu::None;
    common.hostfwd.push(format!("tcp:127.0.0.1:{port}-:22"));
    common.timeout.get_or_insert(300);
    let mut append = String::from("sshd=22");
    if !common.append.is_empty() {
        append.push(' ');
        append.push_str(&std::mem::take(&mut common.append));
    }
    Session::start(&SessionOpts {
        common,
        ready: READY.into(),
        quiet,
        append,
    })
}

/// Runs the phase; returns its report and the count of kernel warning/error log lines.
pub fn run(rest: &[String], quiet: bool, out: &Path) -> Result<(Report, usize), String> {
    let mut r = Report::default();
    if !ssh_available() {
        eprintln!("xtask: e2e ssh: skipped (no ssh client on this host)");
        return Ok((r, 0));
    }
    let dir = out.join("ssh");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    keygen(&dir.join("id"))?;
    keygen(&dir.join("stranger"))?;
    let disk = out.join("ssh-disk.img");
    let mut fs = vibe_fs::host::create_image(&disk, 64 << 20)?;
    fs.sync().map_err(|e| e.to_string())?;
    drop(fs);
    crate::ssh::authorize_key(&disk, &dir.join("id.pub"))?;
    let user_key = crate::ssh::read_pub(&dir.join("id.pub"))?[0];
    let mut bad = 0;

    // ---- first boot ------------------------------------------------------------------
    let port = free_port()?;
    let mut s = boot(rest, quiet, &disk, port)?;
    let h = Host {
        dir: dir.clone(),
        port,
        strict: "accept-new",
    };
    let res = first_boot(&h, &mut s, &mut r, &user_key);
    let log = s.serial_lines();
    let _ = std::fs::write(out.join("serial-ssh-1.log"), log.join("\n") + "\n");
    s.quit();
    bad += crate::e2e::bad_log_lines(&log);
    res?;
    // The host key never reaches the log (no form of its private half).
    let mut fs = vibe_fs::host::open_image(&disk, true)?;
    let key_file = crate::ssh::read_file_bytes(&mut fs, "/etc/ssh/host_ed25519_key")?;
    let host_pub = crate::ssh::read_file(&mut fs, "/etc/ssh/host_ed25519_key.pub")?;
    drop(fs);
    r.check(key_file.as_ref().is_some_and(|k| k.len() == 72), || {
        "host key file missing or not 72 bytes".into()
    });
    if let Some(k) = &key_file {
        let seed = &k[8..40];
        let hex: String = seed.iter().map(|b| format!("{b:02x}")).collect();
        let all = log.join("\n");
        r.check(!all.contains(&hex) && !all.contains(&hex[..16]), || {
            "the host key's private half appears in the serial log".into()
        });
    }

    // ---- second boot: same host key ---------------------------------------------------
    let port = free_port()?;
    let s = boot(rest, quiet, &disk, port)?;
    let h = Host {
        dir: dir.clone(),
        port,
        strict: "yes",
    };
    // known_hosts names the host by port: copy the first boot's line to the new port.
    let kh = std::fs::read_to_string(dir.join("known_hosts")).map_err(|e| e.to_string())?;
    let key = kh
        .lines()
        .next()
        .and_then(|l| l.split_once(' '))
        .map(|x| x.1.to_string());
    r.check(key.is_some(), || {
        "no known_hosts entry after the first boot".into()
    });
    let key = key.unwrap_or_default();
    std::fs::write(
        dir.join("known_hosts"),
        format!("[127.0.0.1]:{port} {key}\n"),
    )
    .map_err(|e| e.to_string())?;
    let res = (|| -> Result<(), String> {
        let o = h.ssh("id", &[], Some("echo same key"), None)?;
        r.check(o.status == 0 && o.text() == "same key\n", || {
            format!(
                "after reboot: status {} {:?} {}",
                o.status,
                o.text(),
                o.stderr
            )
        });
        Ok(())
    })();
    let log = s.serial_lines();
    let _ = std::fs::write(out.join("serial-ssh-2.log"), log.join("\n") + "\n");
    s.quit();
    bad += crate::e2e::bad_log_lines(&log);
    res?;
    r.check(
        host_pub.as_deref().is_some_and(|p| {
            let mut w = p.split_whitespace();
            let mut k = key.split_whitespace();
            w.next() == k.next() && w.next() == k.next()
        }),
        || format!("host key .pub on disk {host_pub:?} differs from what ssh saw ({key})"),
    );
    r.check(
        !log.iter().any(|l| l.contains("generated a new host key")),
        || "the second boot generated a new host key".into(),
    );
    Ok((r, bad))
}

fn first_boot(
    h: &Host,
    s: &mut Session,
    r: &mut Report,
    user_key: &[u8; 32],
) -> Result<(), String> {
    let t = Instant::now();
    // exec, output, exit status.
    let o = h.ssh("id", &[], Some("echo hello from vibeOS"), None)?;
    r.check(o.status == 0 && o.text() == "hello from vibeOS\n", || {
        format!(
            "echo: status {}, out {:?}, err {}",
            o.status,
            o.text(),
            o.stderr
        )
    });
    let o = h.ssh(
        "id",
        &[],
        Some("echo alpha beta gamma | grep beta | wc -w"),
        None,
    )?;
    r.check(o.status == 0 && o.text().trim() == "3", || {
        format!("pipeline: status {}, out {:?}", o.status, o.text())
    });
    let o = h.ssh("id", &[], Some("false"), None)?;
    r.check(o.status == 1, || format!("false: status {}", o.status));
    let o = h.ssh("id", &[], Some("exit 7"), None)?;
    r.check(o.status == 7, || format!("exit 7: status {}", o.status));
    let o = h.ssh("id", &[], Some("no-such-command"), None)?;
    r.check(o.status == 127, || {
        format!("unknown command: status {}", o.status)
    });
    eprintln!("e2e ssh: exec checks done ({} ms)", t.elapsed().as_millis());

    // 1 MiB up through stdin, then back down.
    let big: Vec<u8> = (0..1u32 << 20)
        .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
        .collect();
    let o = h.ssh(
        "id",
        &[],
        Some("cat > /data/big; wc -c /data/big"),
        Some(vec![(Duration::ZERO, big.clone())]),
    )?;
    r.check(
        o.status == 0 && o.text().contains(&(1u32 << 20).to_string()),
        || {
            format!(
                "upload: status {}, out {:?}, err {}",
                o.status,
                o.text(),
                o.stderr
            )
        },
    );
    let o = h.ssh("id", &[], Some("cat /data/big"), None)?;
    r.check(o.status == 0 && o.stdout == big, || {
        format!(
            "download: status {}, {} of {} bytes",
            o.status,
            o.stdout.len(),
            big.len()
        )
    });
    eprintln!(
        "e2e ssh: 1 MiB up and down ({} ms)",
        t.elapsed().as_millis()
    );

    // An interactive session in a pty: a typed command, Ctrl-C on a running program.
    let ms = |m| Duration::from_millis(m);
    let script: Script = vec![
        (ms(1500), b"echo typed-in-pty\r".to_vec()),
        (ms(1000), b"grep zzz\r".to_vec()),
        (ms(2500), vec![3]),
        (ms(1500), b"echo status-$?\r".to_vec()),
        (ms(1000), b"exit\r".to_vec()),
    ];
    let o = h.ssh("id", &["-tt"], None, Some(script))?;
    let text = o.text();
    r.check(text.contains("typed-in-pty\r\n"), || {
        format!("pty: {text:?}")
    });
    r.check(text.contains("status-130"), || format!("Ctrl-C: {text:?}"));
    r.check(o.status == 0, || {
        format!("pty session: status {} {}", o.status, o.stderr)
    });
    eprintln!("e2e ssh: pty session ({} ms)", t.elapsed().as_millis());

    // A stranger's key; passwords not offered.
    let o = h.ssh("stranger", &[], Some("echo no"), None)?;
    r.check(o.status == 255 && o.stdout.is_empty(), || {
        format!("stranger: status {}, out {:?}", o.status, o.text())
    });
    r.check(o.stderr.contains("Permission denied (publickey)"), || {
        format!("stranger: {}", o.stderr)
    });
    let o = h.ssh(
        "id",
        &[
            "-o",
            "PreferredAuthentications=password,keyboard-interactive",
        ],
        Some("echo no"),
        None,
    )?;
    r.check(
        o.status == 255 && o.stderr.contains("Permission denied (publickey)"),
        || format!("password: status {}, {}", o.status, o.stderr),
    );

    // Two connections at once: the first waits for its input while the second runs. (Not
    // started at the same instant: QEMU's user networking resets host connections that
    // arrive at a forwarded port together, before the guest sees them.)
    let data: Vec<u8> = vec![b'x'; 200_000];
    let first = {
        let h = Host {
            dir: h.dir.clone(),
            port: h.port,
            strict: h.strict,
        };
        let d = data.clone();
        std::thread::spawn(move || {
            h.ssh(
                "id",
                &[],
                Some("wc -c"),
                Some(vec![(Duration::from_millis(3000), d)]),
            )
        })
    };
    std::thread::sleep(Duration::from_millis(800));
    let o = h.ssh(
        "id",
        &[],
        Some("wc -c"),
        Some(vec![(Duration::ZERO, data.clone())]),
    )?;
    r.check(o.status == 0 && o.text().trim() == "200000", || {
        format!(
            "second connection: status {}, out {:?}, err {}",
            o.status,
            o.text(),
            o.stderr
        )
    });
    let o = first.join().map_err(|_| "thread")??;
    r.check(o.status == 0 && o.text().trim() == "200000", || {
        format!(
            "first connection: status {}, out {:?}, err {}",
            o.status,
            o.text(),
            o.stderr
        )
    });
    // Both were authenticated before either ended.
    let log = s.serial_lines();
    let auths: Vec<usize> = log
        .iter()
        .enumerate()
        .filter(|(_, l)| l.contains("authenticated 'vibe'"))
        .map(|(i, _)| i)
        .collect();
    let ends: Vec<usize> = log
        .iter()
        .enumerate()
        .filter(|(_, l)| l.contains("disconnected:"))
        .map(|(i, _)| i)
        .collect();
    r.check(
        auths.len() >= 2 && ends.len() >= 2 && auths[auths.len() - 1] < ends[ends.len() - 2],
        || "the two connections did not overlap".into(),
    );
    eprintln!(
        "e2e ssh: two connections at once ({} ms)",
        t.elapsed().as_millis()
    );

    // The log: the key's fingerprint on success, refusals, no secrets.
    let fp = vibe_ssh::keys::fingerprint(user_key);
    s.wait_serial(&format!("with key {fp}"), Duration::from_secs(5))?;
    r.check(s.find_serial("refused key").is_some(), || {
        "no refusal logged".into()
    });
    Ok(())
}
