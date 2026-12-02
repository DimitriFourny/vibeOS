//! The fake model server over real TLS 1.3, for the agent's direct path (a stored key, no
//! relay) in `test` and `e2e`.
//!
//! A listener on 127.0.0.1 (the guest reaches it as `tls.test:PORT`, which the test image maps
//! to 10.0.2.2 and the throw-away test CA certifies) hands each connection to its own
//! `openssl s_server -quiet -naccept 1 -tls1_3` with the test server certificate. With
//! `-quiet` s_server is a clean byte pipe: what the client sends arrives on its stdout, what is
//! written to its stdin goes to the client, and closing stdin ends the session with
//! close_notify. xtask pumps the TCP bytes between the guest and that s_server, reads the
//! decrypted request from its stdout, answers with the fake model's scripts
//! (`fakemodel::plan`), and records the credential headers it received (the tests check that
//! the stored key arrived, and arrived only here).
//!
//! Endings: a complete response closes stdin (close_notify); a `fake-cut` response stops
//! early and closes stdin (a clean TLS end in the middle of the stream); a `fake-cut-abrupt`
//! one stops early and cuts the TCP connection (no close_notify). `fake-redirect` answers 307
//! to the plain fake model (`http://10.0.2.2:<port>`).
//!
//! Needs OpenSSL 3+ and the test certificates (`tlsserve`); without them: `None`, and the
//! guest's direct-path tests say `skipped`.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::fakemodel::{self, Plan};

/// What the front saw (for the host-side checks after a run).
#[derive(Default)]
pub struct Seen {
    /// Credential headers received (`name: value`), with the request path.
    pub auth: Vec<(String, String)>,
    pub requests: u64,
    /// Requests carrying the tests' leftover marker: must stay 0.
    pub marked: u64,
    attempts: fakemodel::Attempts,
}

pub struct TlsFront {
    pub port: u16,
    seen: Arc<Mutex<Seen>>,
}

struct Ctx {
    ossl: String,
    certs: PathBuf,
    cert: &'static str,
    /// The plain fake model's port (the redirect target).
    plain_port: u16,
    seen: Arc<Mutex<Seen>>,
}

impl TlsFront {
    /// Starts the front (or `None` without OpenSSL 3+ or the test certificates).
    pub fn start(root: &Path, plain_port: u16) -> Result<Option<TlsFront>, String> {
        TlsFront::start_with(root, plain_port, CERT)
    }

    /// The same front presenting the test kind `cert`'s chain (`untrusted`: a CA the test
    /// image does not trust, for the image-roots-only test).
    pub fn start_with(
        root: &Path,
        plain_port: u16,
        cert: &'static str,
    ) -> Result<Option<TlsFront>, String> {
        let Some(ossl) = crate::tlsserve::openssl() else {
            eprintln!("xtask: agent TLS front skipped (no OpenSSL 3+)");
            return Ok(None);
        };
        let Some(certs) = crate::tlsserve::test_certs(root) else {
            eprintln!("xtask: agent TLS front skipped (no test certificates)");
            return Ok(None);
        };
        crate::tlsserve::split_chain(&certs, cert)?;
        let l = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("tls front: {e}"))?;
        let port = l.local_addr().map_err(|e| e.to_string())?.port();
        let seen = Arc::new(Mutex::new(Seen::default()));
        let ctx = Arc::new(Ctx {
            ossl,
            certs,
            cert,
            plain_port,
            seen: seen.clone(),
        });
        thread::spawn(move || {
            for c in l.incoming().flatten() {
                let ctx = ctx.clone();
                thread::spawn(move || {
                    if let Err(e) = conn(c, &ctx) {
                        eprintln!("xtask: tls front: {e}");
                    }
                });
            }
        });
        eprintln!("xtask: agent TLS front ({cert}) on 127.0.0.1:{port}");
        Ok(Some(TlsFront { port, seen }))
    }

    /// The kernel command-line token (`key`: `agenttls`, `agenttls2`).
    pub fn cmdline(&self, key: &str) -> String {
        format!("{key}={}", self.port)
    }

    pub fn marked(&self) -> u64 {
        self.seen.lock().unwrap().marked
    }

    /// The origin a stored test key is bound to.
    pub fn origin(&self) -> String {
        format!("https://tls.test:{}", self.port)
    }

    /// Credential headers received so far, with their request paths.
    pub fn auth_seen(&self) -> Vec<(String, String)> {
        self.seen.lock().unwrap().auth.clone()
    }

    pub fn requests(&self) -> u64 {
        self.seen.lock().unwrap().requests
    }
}

/// The certificate the front presents (ECDSA P-256, SANs `tls.test`, 10.0.2.2, ...).
const CERT: &str = "p256";

fn free_port() -> Result<u16, String> {
    Ok(TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .map_err(|e| e.to_string())?
        .port())
}

/// Copies `from` to `to` until the end or an error, then ends `to`'s writing side.
fn pump(mut from: TcpStream, mut to: TcpStream) {
    let mut b = [0u8; 16384];
    loop {
        match from.read(&mut b) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if to.write_all(&b[..n]).is_err() {
                    break;
                }
            }
        }
    }
    let _ = to.shutdown(Shutdown::Write);
}

fn conn(guest: TcpStream, ctx: &Ctx) -> Result<(), String> {
    let _ = guest.set_nodelay(true);
    let port = free_port()?;
    let mut child = Command::new(&ctx.ossl)
        .arg("s_server")
        .arg("-accept")
        .arg(format!("127.0.0.1:{port}"))
        .args(["-quiet", "-naccept", "1", "-tls1_3", "-alpn", "http/1.1"])
        .arg("-cert")
        .arg(ctx.certs.join(format!("{}.leaf.pem", ctx.cert)))
        .arg("-cert_chain")
        .arg(ctx.certs.join(format!("{}.chain.pem", ctx.cert)))
        .arg("-key")
        .arg(ctx.certs.join(format!("{}.key", ctx.cert)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("{}: {e}", ctx.ossl))?;
    // s_server prints nothing with -quiet: wait until it accepts connections.
    let t = Instant::now();
    let up = loop {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(s) => break s,
            Err(_) if t.elapsed() < Duration::from_secs(10) => {
                thread::sleep(Duration::from_millis(20))
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("s_server did not start: {e}"));
            }
        }
    };
    let _ = up.set_nodelay(true);
    let (g2, u2) = (
        guest.try_clone().map_err(|e| e.to_string())?,
        up.try_clone().map_err(|e| e.to_string())?,
    );
    let to_server = thread::spawn(move || pump(g2, u2));
    let (g3, u3) = (
        guest.try_clone().map_err(|e| e.to_string())?,
        up.try_clone().map_err(|e| e.to_string())?,
    );
    let to_guest = thread::spawn(move || pump(u3, g3));

    let mut stdin = child.stdin.take().ok_or("stdin")?;
    let mut stdout = child.stdout.take().ok_or("stdout")?;
    let abrupt = match fakemodel::read_request(&mut stdout, 32 << 20) {
        Ok(req) => {
            let plan = {
                let mut s = ctx.seen.lock().unwrap();
                s.requests += 1;
                if fakemodel::is_marked(&req) {
                    s.marked += 1;
                }
                for k in [
                    "x-api-key",
                    "authorization",
                    "proxy-authorization",
                    "cookie",
                ] {
                    if let Some(v) = req.header(k) {
                        s.auth.push((format!("{k}: {v}"), req.path.clone()));
                    }
                }
                fakemodel::plan(&req, &mut s.attempts)
            };
            answer(&mut stdin, plan, &req, ctx.plain_port, &guest)
        }
        Err(_) => false,
    };
    // A byte sink for the rest of what the client sends (an abandoned request).
    thread::spawn(move || {
        let mut sink = [0u8; 4096];
        while matches!(stdout.read(&mut sink), Ok(n) if n > 0) {}
    });
    if abrupt {
        // Let what was written reach the guest, then cut the TCP connection: no
        // close_notify, in the middle of the body.
        thread::sleep(Duration::from_millis(400));
        let _ = guest.shutdown(Shutdown::Both);
        let _ = up.shutdown(Shutdown::Both);
        let _ = child.kill();
    } else {
        // Closing stdin ends the session properly (close_notify).
        drop(stdin);
    }
    let _ = child.wait();
    let _ = to_server.join();
    let _ = to_guest.join();
    Ok(())
}

/// Writes the answer to s_server's stdin. Returns whether the connection must be cut
/// abruptly afterwards.
fn answer(
    w: &mut impl Write,
    plan: Plan,
    req: &fakemodel::HttpRequest,
    plain_port: u16,
    guest: &TcpStream,
) -> bool {
    match plan {
        Plan::Json { status, body } => {
            let _ = fakemodel::write_json(w, status, &body);
            false
        }
        Plan::Stream(mut r) => {
            fakemodel::fill(&mut r, req, &format!("http://10.0.2.2:{plain_port}"));
            let _ = fakemodel::write_response(w, &r);
            if r.hang {
                // Hold the connection until the guest gives up (or 60 s).
                let _ = guest.set_read_timeout(Some(Duration::from_secs(60)));
                let mut peek = [0u8; 1];
                let _ = guest.peek(&mut peek);
            }
            r.abrupt
        }
    }
}

/// Fake keys for a test run: random per run, never a real key's shape beyond the prefix.
pub fn fake_keys() -> Result<(String, String), String> {
    let mut b = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .map_err(|e| format!("/dev/urandom: {e}"))?;
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    Ok((
        format!("sk-ant-fake-{}", &hex[..16]),
        format!("sk-fake-ds-{}", &hex[16..]),
    ))
}

/// Every place in `lines` and in the files of the image at `image` (the store excepted)
/// where one of `keys` appears: `(where, which)`.
pub fn scan_for_keys(lines: &[String], image: Option<&Path>, keys: &[&str]) -> Vec<String> {
    let mut found = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        for k in keys {
            if l.contains(k) {
                found.push(format!("serial line {}", i + 1));
            }
        }
    }
    if let Some(img) = image {
        match crate::agentkey::all_files(img) {
            Ok(files) => {
                for (path, data) in files {
                    if path.starts_with(&format!("/{}/", vibe_abi::fs::SECRETS_DIR)) {
                        continue;
                    }
                    for k in keys {
                        if data.windows(k.len()).any(|w| w == k.as_bytes()) {
                            found.push(format!("{} on the data disk", path));
                        }
                    }
                }
            }
            Err(e) => found.push(format!("cannot scan {}: {e}", img.display())),
        }
    }
    found
}

/// Checks after a run: every credential the front received is one of the fake keys in the
/// provider's header, on that provider's path.
pub fn check_auth(
    seen: &[(String, String)],
    anthropic: &str,
    deepseek: &str,
) -> Result<(), String> {
    for (h, path) in seen {
        let ok = (h == &format!("x-api-key: {anthropic}") && path == "/v1/messages")
            || (h == &format!("authorization: Bearer {deepseek}") && path == "/chat/completions");
        if !ok {
            return Err(format!(
                "the TLS front received an unexpected credential on {path} ({} bytes)",
                h.len()
            ));
        }
    }
    Ok(())
}
