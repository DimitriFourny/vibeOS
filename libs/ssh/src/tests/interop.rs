//! The host's OpenSSH client (`/usr/bin/ssh`) against this library behind a `std` TCP
//! listener on 127.0.0.1, with a small fake "program" per channel. Ignored by default:
//!
//! ```sh
//! cargo test -p vibe-ssh --release -- --ignored --nocapture
//! ```
//!
//! Hermetic: throw-away keys and known_hosts under `target/ssh-interop/`; every `ssh` runs
//! with `-F /dev/null`, `IdentitiesOnly`, no agent, `BatchMode`, our known_hosts only and a
//! connect timeout; nothing in `~/.ssh` is read or written. Skipped without `ssh`.

use std::collections::BTreeMap;
use std::format;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::string::{String, ToString};
use std::time::{Duration, Instant};
use std::vec::Vec;
use std::{eprintln, thread};

use super::{Got, TestRng, own};
use crate::keys::{AuthorizedKeys, HostKey};
use crate::server::{Config, Limits, Server};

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

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/ssh-interop")
}

fn keygen(path: &Path) {
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(path.with_extension("pub"));
    let st = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "interop", "-f"])
        .arg(path)
        .status()
        .unwrap();
    assert!(st.success());
}

/// The fake program of one channel.
struct Prog {
    out: Vec<u8>,
    exit: Option<u32>,
    kind: Kind,
    count: u64,
    hash: u64,
    /// Bytes received but not acknowledged (output backlog too large).
    unacked: usize,
    line: Vec<u8>,
    until: Option<Instant>,
}

enum Kind {
    Cat,
    Sum,
    Gen(u64),
    Shell,
    Done,
}

fn fnv(h: u64, d: &[u8]) -> u64 {
    d.iter()
        .fold(h, |h, &b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3))
}

const FNV0: u64 = 0xcbf2_9ce4_8422_2325;

fn gen_byte(i: u64) -> u8 {
    (i.wrapping_mul(31) ^ (i >> 11)) as u8
}

impl Prog {
    fn start(cmd: Option<&str>, pty: bool, env: &[(String, String)]) -> Prog {
        let mut p = Prog {
            out: Vec::new(),
            exit: None,
            kind: Kind::Done,
            count: 0,
            hash: FNV0,
            unacked: 0,
            line: Vec::new(),
            until: None,
        };
        let Some(cmd) = cmd else {
            p.kind = Kind::Shell;
            p.out.extend_from_slice(if pty { b"$ " } else { b"" });
            return p;
        };
        let (name, arg) = cmd.split_once(' ').unwrap_or((cmd, ""));
        match name {
            "echo" => {
                p.out = format!("{arg}\n").into_bytes();
                p.exit = Some(0);
            }
            "exit" => p.exit = Some(arg.parse().unwrap()),
            "cat" => p.kind = Kind::Cat,
            "sum" => p.kind = Kind::Sum,
            "gen" => p.kind = Kind::Gen(arg.parse().unwrap()),
            "printenv" => {
                for (k, v) in env {
                    p.out.extend_from_slice(format!("{k}={v}\n").as_bytes());
                }
                p.out.extend_from_slice(format!("pty={pty}\n").as_bytes());
                p.exit = Some(0);
            }
            "sleep" => {
                p.until = Some(Instant::now() + Duration::from_millis(arg.parse().unwrap()));
            }
            _ => {
                p.out = b"not found\n".to_vec();
                p.exit = Some(127);
            }
        }
        p
    }

    fn input(&mut self, d: &[u8]) {
        match self.kind {
            Kind::Cat => self.out.extend_from_slice(d),
            Kind::Sum => {
                self.count += d.len() as u64;
                self.hash = fnv(self.hash, d);
            }
            Kind::Shell => {
                for &b in d {
                    match b {
                        3 => {
                            self.line.clear();
                            self.out.extend_from_slice(b"^C\r\n$ ");
                        }
                        b'\r' | b'\n' => {
                            let l = String::from_utf8_lossy(&self.line).to_string();
                            self.line.clear();
                            if l == "exit" {
                                self.out.extend_from_slice(b"\r\n");
                                self.exit = Some(0);
                            } else {
                                self.out.extend_from_slice(
                                    format!("\r\nyou said: {l}\r\n$ ").as_bytes(),
                                );
                            }
                        }
                        _ => {
                            self.line.push(b);
                            self.out.push(b);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn eof(&mut self) {
        match self.kind {
            Kind::Sum => {
                self.out
                    .extend_from_slice(format!("{} {:016x}\n", self.count, self.hash).as_bytes());
                self.exit = Some(0);
            }
            Kind::Cat | Kind::Shell => self.exit = Some(0),
            _ => {}
        }
    }

    /// Produces lazily generated output.
    fn run(&mut self) {
        if let Kind::Gen(n) = self.kind
            && self.out.len() < 64 * 1024
        {
            let take = (n - self.count).min(64 * 1024);
            for i in 0..take {
                self.out.push(gen_byte(self.count + i));
            }
            self.count += take;
            if self.count == n {
                self.exit = Some(0);
                self.kind = Kind::Done;
            }
        }
        if self.until.is_some_and(|t| Instant::now() >= t) {
            self.until = None;
            self.exit = Some(0);
        }
    }
}

/// Serves one connection until it ends.
fn serve(mut sock: TcpStream, limits: Limits, authorized: AuthorizedKeys) {
    sock.set_nonblocking(true).unwrap();
    sock.set_nodelay(true).unwrap();
    let t0 = Instant::now();
    let now = || t0.elapsed().as_millis() as u64;
    let mut seed = [0u8; 8];
    std::fs::File::open("/dev/urandom")
        .unwrap()
        .read_exact(&mut seed)
        .unwrap();
    let host = Rc::new(HostKey::from_seed(&[0x5a; 32]));
    let cfg = Config {
        authorized_keys: authorized.into(),
        limits,
    };
    let mut s = Server::new(host, cfg, TestRng(u64::from_le_bytes(seed)), now());
    let mut progs: BTreeMap<u32, Prog> = BTreeMap::new();
    loop {
        let mut busy = false;
        // Out.
        while !s.output().is_empty() {
            match sock.write(s.output()) {
                Ok(n) => {
                    s.output_sent(n);
                    busy = true;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => return,
            }
        }
        if s.error().is_some() {
            let _ = sock.set_nonblocking(false);
            let _ = sock.write_all(s.output());
            return;
        }
        // In.
        let space = s.input_space();
        if !space.is_empty() {
            match sock.read(space) {
                Ok(0) => return,
                Ok(n) => {
                    s.input_filled(n);
                    busy = true;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => return,
            }
        }
        // Events.
        loop {
            let ev = match s.poll(now()) {
                Ok(Some(e)) => own(e),
                Ok(None) => break,
                Err(e) => {
                    eprintln!("interop server: {e}");
                    break;
                }
            };
            busy = true;
            match ev {
                Got::Start(ch) => {
                    let p = Prog::start(
                        s.channel_command(ch),
                        s.channel_pty(ch).is_some(),
                        s.channel_env(ch),
                    );
                    progs.insert(ch, p);
                    if s.channel_peer_eof(ch) {
                        progs.get_mut(&ch).unwrap().eof();
                    }
                }
                Got::Data(ch, d) => {
                    let p = progs.get_mut(&ch).unwrap();
                    p.input(&d);
                    if p.out.len() < 256 * 1024 {
                        let _ = s.channel_consumed(ch, d.len());
                    } else {
                        p.unacked += d.len();
                    }
                }
                Got::Eof(ch) => {
                    if let Some(p) = progs.get_mut(&ch) {
                        p.eof();
                    }
                }
                Got::Closed(ch) => {
                    progs.remove(&ch);
                }
                Got::Signal(ch, _) => {
                    if let Some(p) = progs.get_mut(&ch) {
                        p.out.extend_from_slice(b"signal\n");
                        p.exit = Some(130);
                    }
                }
                _ => {}
            }
        }
        if s.error().is_some() {
            continue;
        }
        // Programs.
        let mut done = Vec::new();
        for (&ch, p) in progs.iter_mut() {
            p.run();
            let room = s.channel_room(ch);
            if room > 0 && !p.out.is_empty() {
                let n = s.channel_send(ch, &p.out).unwrap_or(0);
                p.out.drain(..n);
                busy |= n > 0;
            }
            if p.unacked > 0 && p.out.len() < 256 * 1024 {
                let _ = s.channel_consumed(ch, p.unacked);
                p.unacked = 0;
            }
            if p.out.is_empty()
                && let Some(code) = p.exit.take()
            {
                let _ = s.channel_exit_status(ch, code);
                let _ = s.channel_eof(ch);
                let _ = s.channel_close(ch);
                done.push(ch);
            }
        }
        for ch in done {
            if let Some(p) = progs.get_mut(&ch) {
                p.kind = Kind::Done;
            }
        }
        if !busy {
            thread::sleep(Duration::from_millis(1));
        }
    }
}

struct Fixture {
    port: u16,
    dir: PathBuf,
}

fn start_server(limits: Limits, authorized: AuthorizedKeys) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    thread::spawn(move || {
        for c in l.incoming() {
            let Ok(c) = c else { continue };
            let a = authorized.clone();
            thread::spawn(move || serve(c, limits, a));
        }
    });
    port
}

struct Out {
    status: i32,
    stdout: Vec<u8>,
    stderr: String,
}

impl Fixture {
    fn ssh(&self, key: &str, extra: &[&str], cmd: Option<&str>, stdin: Option<Vec<u8>>) -> Out {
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
            .args([
                "-o",
                "StrictHostKeyChecking=accept-new",
                "-o",
                "ConnectTimeout=10",
            ])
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
            .arg("-i")
            .arg(d.join(key))
            .args(["-p", &self.port.to_string()])
            .args(extra)
            .arg("vibe@127.0.0.1");
        if let Some(cmd) = cmd {
            c.arg(cmd);
        }
        c.stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let mut child = c.spawn().expect("ssh");
        if let Some(data) = stdin {
            let mut w = child.stdin.take().unwrap();
            thread::spawn(move || {
                let _ = w.write_all(&data);
            });
        }
        let mut so = child.stdout.take().unwrap();
        let mut se = child.stderr.take().unwrap();
        let t_out = thread::spawn(move || {
            let mut v = Vec::new();
            let _ = so.read_to_end(&mut v);
            v
        });
        let t_err = thread::spawn(move || {
            let mut v = String::new();
            let _ = se.read_to_string(&mut v);
            v
        });
        let deadline = Instant::now() + Duration::from_secs(120);
        let status = loop {
            if let Some(st) = child.try_wait().unwrap() {
                break st.code().unwrap_or(-1);
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                panic!("ssh hung");
            }
            thread::sleep(Duration::from_millis(5));
        };
        Out {
            status,
            stdout: t_out.join().unwrap(),
            stderr: t_err.join().unwrap(),
        }
    }
}

fn authorized(dir: &Path) -> AuthorizedKeys {
    let text = std::fs::read_to_string(dir.join("id.pub")).unwrap();
    let (k, skipped) = AuthorizedKeys::parse(&text);
    assert!(skipped.is_empty());
    assert_eq!(k.len(), 1);
    k
}

#[test]
#[ignore]
fn openssh_client() {
    if !ssh_available() {
        eprintln!("ssh or ssh-keygen not installed: skipped");
        return;
    }
    let d = dir();
    std::fs::create_dir_all(&d).unwrap();
    let _ = std::fs::remove_file(d.join("known_hosts"));
    keygen(&d.join("id"));
    keygen(&d.join("stranger"));
    let auth = authorized(&d);
    let f = Fixture {
        port: start_server(Limits::default(), auth.clone()),
        dir: d.clone(),
    };
    let t = Instant::now();

    // exec: output and exit status.
    let o = f.ssh("id", &[], Some("echo hello world"), None);
    assert_eq!(o.status, 0, "{}", o.stderr);
    assert_eq!(o.stdout, b"hello world\n");
    let o = f.ssh("id", &[], Some("exit 42"), None);
    assert_eq!(o.status, 42);
    eprintln!("exec, exit status: ok ({} ms)", t.elapsed().as_millis());

    // Several MiB up (our window), down (theirs), and both at once.
    let big: Vec<u8> = (0..6u64 << 20).map(|i| gen_byte(i * 7)).collect();
    let o = f.ssh("id", &[], Some("sum"), Some(big.clone()));
    assert_eq!(o.status, 0, "{}", o.stderr);
    assert_eq!(
        String::from_utf8_lossy(&o.stdout),
        format!("{} {:016x}\n", big.len(), fnv(FNV0, &big))
    );
    let n = 5u64 << 20;
    let o = f.ssh("id", &[], Some(&format!("gen {n}")), None);
    assert_eq!(o.status, 0);
    assert_eq!(o.stdout.len() as u64, n);
    assert!(
        o.stdout
            .iter()
            .enumerate()
            .all(|(i, &b)| b == gen_byte(i as u64))
    );
    let o = f.ssh("id", &[], Some("cat"), Some(big.clone()));
    assert_eq!(o.status, 0);
    assert!(
        o.stdout == big,
        "cat: {} of {} bytes back",
        o.stdout.len(),
        big.len()
    );
    eprintln!(
        "6 MiB up, 5 MiB down, 6 MiB both ways: ok ({} ms)",
        t.elapsed().as_millis()
    );

    // Re-keys forced by the client (count NEWKEYS in its debug output).
    let o = f.ssh(
        "id",
        &["-v", "-o", "RekeyLimit=256K"],
        Some("cat"),
        Some(big[..3 << 20].to_vec()),
    );
    assert_eq!(o.status, 0, "{}", o.stderr);
    assert!(o.stdout == big[..3 << 20]);
    let rekeys = o.stderr.matches("SSH2_MSG_NEWKEYS received").count();
    assert!(rekeys >= 5, "{rekeys} key exchanges");
    eprintln!("client re-keys: {rekeys} exchanges, data intact");

    // Re-keys started by the server.
    let f2 = Fixture {
        port: start_server(
            Limits {
                rekey_bytes: 300_000,
                ..Limits::default()
            },
            auth.clone(),
        ),
        dir: d.clone(),
    };
    let o = f2.ssh("id", &["-v"], Some("cat"), Some(big[..3 << 20].to_vec()));
    assert_eq!(o.status, 0, "{}", o.stderr);
    assert!(o.stdout == big[..3 << 20]);
    let rekeys = o.stderr.matches("SSH2_MSG_NEWKEYS received").count();
    assert!(rekeys >= 5, "{rekeys} key exchanges");
    eprintln!("server re-keys: {rekeys} exchanges, data intact");

    // Strict KEX and the suite were negotiated.
    let o = f.ssh("id", &["-vvv"], Some("echo x"), None);
    std::fs::write(d.join("vvv.log"), &o.stderr).unwrap();
    assert!(
        o.stderr.contains("kex: algorithm: curve25519-sha256"),
        "{}",
        o.stderr
    );
    assert!(o.stderr.contains("chacha20-poly1305@openssh.com"));
    assert!(
        o.stderr.contains("will use strict KEX ordering"),
        "strict KEX not used"
    );

    // Wrong key refused; passwords not offered.
    let o = f.ssh("stranger", &[], Some("echo no"), None);
    assert_eq!(o.status, 255);
    assert!(
        o.stderr.contains("Permission denied (publickey)"),
        "{}",
        o.stderr
    );
    assert!(o.stdout.is_empty());
    let o = f.ssh(
        "id",
        &[
            "-o",
            "PreferredAuthentications=password,keyboard-interactive",
        ],
        Some("echo no"),
        None,
    );
    assert_eq!(o.status, 255);
    assert!(
        o.stderr.contains("Permission denied (publickey)"),
        "{}",
        o.stderr
    );

    // A pty: typed lines, Ctrl-C, exit.
    let o = f.ssh("id", &["-tt"], None, Some(b"abc\rd\x03ls\rexit\r".to_vec()));
    assert_eq!(o.status, 0, "{}", o.stderr);
    let text = String::from_utf8_lossy(&o.stdout);
    assert!(text.contains("you said: abc"), "{text}");
    assert!(text.contains("^C"), "{text}");
    assert!(text.contains("you said: ls"), "{text}");

    // env: LANG passes, others do not; pty flag.
    let o = f.ssh(
        "id",
        &["-o", "SetEnv=LANG=C.UTF-8 FOO=bar"],
        Some("printenv"),
        None,
    );
    let text = String::from_utf8_lossy(&o.stdout);
    assert!(text.contains("LANG=C.UTF-8"), "{text}");
    assert!(!text.contains("FOO"), "{text}");
    assert!(text.contains("pty=false"));

    // Keep-alives answered (REQUEST_FAILURE) during a quiet command.
    let o = f.ssh(
        "id",
        &["-o", "ServerAliveInterval=1", "-o", "ServerAliveCountMax=2"],
        Some("sleep 3500"),
        None,
    );
    assert_eq!(o.status, 0, "{}", o.stderr);

    // Our keep-alive probes: OpenSSH answers them, so an idle session survives several
    // intervals (1 s probes, 2 unanswered allowed, a 3.5 s quiet command).
    let f3 = Fixture {
        port: start_server(
            Limits {
                alive_interval_ms: 1000,
                alive_max: 2,
                ..Limits::default()
            },
            auth.clone(),
        ),
        dir: d.clone(),
    };
    let o = f3.ssh("id", &["-v"], Some("sleep 3500"), None);
    assert_eq!(o.status, 0, "{}", o.stderr);
    let probes = o
        .stderr
        .matches("rtype keepalive@openssh.com want_reply 1")
        .count();
    assert!(probes >= 2, "{probes} probes seen by the client");
    eprintln!("keep-alive: {probes} probes answered, idle session kept");

    // Remote port forwarding refused.
    let o = f.ssh(
        "id",
        &["-o", "ExitOnForwardFailure=yes", "-R", "0:127.0.0.1:9"],
        Some("echo fwd"),
        None,
    );
    assert_ne!(o.status, 0, "remote forwarding must be refused");

    // Two connections at once.
    let threads: Vec<_> = (0..2)
        .map(|i| {
            let f = Fixture {
                port: f.port,
                dir: d.clone(),
            };
            thread::spawn(move || {
                let o = f.ssh("id", &[], Some(&format!("gen {}", (2 << 20) + i)), None);
                (o.status, o.stdout.len())
            })
        })
        .collect();
    for (i, t) in threads.into_iter().enumerate() {
        assert_eq!(t.join().unwrap(), (0, (2 << 20) + i));
    }
    // The host key stayed the same throughout (StrictHostKeyChecking would have refused a
    // change).
    let kh = std::fs::read_to_string(d.join("known_hosts")).unwrap();
    // (One line per server port: the other servers have the same key.)
    let keys: Vec<&str> = kh
        .lines()
        .filter_map(|l| l.split_once(' ').map(|x| x.1))
        .collect();
    assert_eq!(keys.len(), 3, "{kh}");
    assert!(
        keys.iter().all(|k| *k == keys[0]) && keys[0].starts_with("ssh-ed25519 "),
        "{kh}"
    );
    eprintln!(
        "OpenSSH interop: all checks passed in {} ms",
        t.elapsed().as_millis()
    );
}

/// `ssh-keygen -lf` and Settings → Remote Login agree on fingerprints (user keys and the
/// host key's `.pub` line), and a real OpenSSH private key file is refused as one. Keys are
/// throw-away, under `target/ssh-interop/`.
#[test]
#[ignore]
fn fingerprints_match_ssh_keygen() {
    use crate::authorized::{self, AddError};
    if !ssh_available() {
        eprintln!("ssh or ssh-keygen not installed: skipped");
        return;
    }
    let d = dir();
    std::fs::create_dir_all(&d).unwrap();
    let keygen_fp = |pub_path: &Path| -> String {
        let out = Command::new("ssh-keygen")
            .arg("-lf")
            .arg(pub_path)
            .output()
            .unwrap();
        assert!(out.status.success());
        // `256 SHA256:... comment (ED25519)`
        let s = String::from_utf8(out.stdout).unwrap();
        s.split_whitespace().nth(1).unwrap().to_string()
    };
    let mut file = String::new();
    for i in 0..3 {
        let p = d.join(format!("fp{i}"));
        keygen(&p);
        let pub_path = p.with_extension("pub");
        let line = std::fs::read_to_string(&pub_path).unwrap();
        file = authorized::add(&file, &line).unwrap();
        let e = authorized::entries(&file);
        let last = e.last().unwrap();
        assert_eq!(last.fingerprint().unwrap(), keygen_fp(&pub_path));
        assert_eq!(last.comment(), "interop");
        // The private half: refused without being kept.
        let private = std::fs::read_to_string(&p).unwrap();
        assert_eq!(authorized::check_new(&private), Err(AddError::PrivateKey));
    }
    // The host key's `.pub` line as sshd writes it.
    let hk = HostKey::from_seed(&[0x42; 32]);
    let pub_path = d.join("hostkey.pub");
    std::fs::write(
        &pub_path,
        crate::keys::openssh_line(hk.public(), "vibeOS host key") + "\n",
    )
    .unwrap();
    assert_eq!(hk.fingerprint(), keygen_fp(&pub_path));
}
