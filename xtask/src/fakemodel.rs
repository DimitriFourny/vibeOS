//! The hermetic fake model server: plays `vibe_agent::fake` scripts in both wire formats,
//! on an ephemeral port of the host's loopback (the guest reaches it at `10.0.2.2:PORT`,
//! passed on the kernel command line as `agenttest=PORT`).
//!
//! Routes: `GET /status` (both providers available), `POST /v1/messages` (Anthropic),
//! `POST /deepseek/chat/completions` (DeepSeek, the relay's route) and `POST
//! /chat/completions` (DeepSeek, the upstream path, for the relay's tests). So the guest can
//! use it directly as its endpoint, and the relay can use it as its upstream.
//!
//! Scenarios (rate limits, overload, cut and malformed streams, slow trickle, a hanging
//! server) are picked by the model name: `vibe_agent::fake::Scenario`.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use vibe_agent::ProviderId;
use vibe_agent::fake;

/// Largest request body accepted.
const BODY_MAX: usize = 32 << 20;

/// Requests seen per provider and body (for the scenarios that fail a few times first).
pub type Attempts = HashMap<(u8, u64), u32>;

#[derive(Default)]
struct Shared {
    /// Requests seen per body (for the scenarios that fail a few times first).
    attempts: Attempts,
    /// `x-api-key` / `authorization` headers received (the relay tests check them).
    auth: Vec<String>,
    requests: u64,
    /// Requests carrying the tests' leftover marker (`LEAK_MARKER`): must stay 0.
    marked: u64,
}

pub struct FakeModel {
    pub port: u16,
    #[cfg_attr(not(test), allow(dead_code))]
    shared: Arc<Mutex<Shared>>,
}

impl FakeModel {
    pub fn start() -> Result<FakeModel, String> {
        let l = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("fake model: {e}"))?;
        let port = l.local_addr().map_err(|e| e.to_string())?.port();
        let shared = Arc::new(Mutex::new(Shared::default()));
        let sh = shared.clone();
        thread::spawn(move || {
            for c in l.incoming().flatten() {
                let sh = sh.clone();
                thread::spawn(move || {
                    let _ = serve(c, &sh);
                });
            }
        });
        Ok(FakeModel { port, shared })
    }

    /// Requests that carried [`LEAK_MARKER`].
    pub fn marked(&self) -> u64 {
        self.shared.lock().unwrap().marked
    }

    /// Credentials headers received so far (`name: value`).
    pub fn auth_seen(&self) -> Vec<String> {
        self.shared.lock().unwrap().auth.clone()
    }

    #[cfg(test)]
    pub fn requests(&self) -> u64 {
        self.shared.lock().unwrap().requests
    }

    /// The kernel command-line token for the guest.
    pub fn cmdline(&self) -> String {
        format!("agenttest={}", self.port)
    }
}

fn hash(b: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &x in b {
        h = (h ^ x as u64).wrapping_mul(0x100_0000_01b3);
    }
    h
}

/// A request head and body.
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Why a request could not be read.
pub enum ReadError {
    Io,
    /// Status and message to answer with.
    Reject(u16, &'static str),
}

/// Reads one request: a head of at most 64 KiB, a `Content-Length` body of at most `max`.
pub fn read_request(c: &mut impl Read, max: usize) -> Result<HttpRequest, ReadError> {
    let mut buf = Vec::new();
    let mut b = [0u8; 8192];
    let end = loop {
        let n = c.read(&mut b).map_err(|_| ReadError::Io)?;
        if n == 0 {
            return Err(ReadError::Io);
        }
        buf.extend_from_slice(&b[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        if buf.len() > 65536 {
            return Err(ReadError::Reject(431, "request headers too large"));
        }
    };
    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or("").split(' ');
    let method = first.next().unwrap_or("").to_string();
    let path = first.next().unwrap_or("/").to_string();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(n, v)| (n.trim().to_string(), v.trim().to_string()))
        .collect();
    let mut req = HttpRequest {
        method,
        path,
        headers,
        body: buf[end..].to_vec(),
    };
    if req.header("transfer-encoding").is_some() {
        return Err(ReadError::Reject(411, "send the body with Content-Length"));
    }
    let len: usize = match req.header("content-length") {
        Some(v) => v
            .parse()
            .map_err(|_| ReadError::Reject(400, "bad Content-Length"))?,
        None if req.method == "POST" => {
            return Err(ReadError::Reject(411, "Content-Length required"));
        }
        None => 0,
    };
    if len > max {
        return Err(ReadError::Reject(413, "request body too large"));
    }
    while req.body.len() < len {
        let n = c.read(&mut b).map_err(|_| ReadError::Io)?;
        if n == 0 {
            return Err(ReadError::Io);
        }
        req.body.extend_from_slice(&b[..n]);
    }
    req.body.truncate(len);
    Ok(req)
}

/// The guest tests' marker for input that must never reach a model (text typed or pasted
/// after a hidden key prompt): a request carrying it fails the run.
pub const LEAK_MARKER: &str = "LEAKMARK";

/// Whether the request carries [`LEAK_MARKER`] anywhere (path, headers, body).
pub fn is_marked(req: &HttpRequest) -> bool {
    let m = LEAK_MARKER.as_bytes();
    let has = |b: &[u8]| b.windows(m.len()).any(|w| w == m);
    has(&req.body)
        || has(req.path.as_bytes())
        || req
            .headers
            .iter()
            .any(|(n, v)| has(n.as_bytes()) || has(v.as_bytes()))
}

/// Fills the scripted response's placeholders: the redirect target (`redirect_origin`) and
/// the credential the request carried (the echo scenarios).
pub fn fill(r: &mut fake::Response, req: &HttpRequest, redirect_origin: &str) {
    for h in &mut r.headers {
        *h = h.replace(fake::REDIRECT_TARGET, redirect_origin);
    }
    let cred = req
        .header("x-api-key")
        .or_else(|| {
            req.header("authorization")
                .map(|v| v.trim_start_matches("Bearer "))
        })
        .unwrap_or("")
        .to_string();
    for p in &mut r.parts {
        *p = p.replace(fake::ECHO_CREDENTIAL, &cred);
    }
}

/// What to answer a request with.
pub enum Plan {
    /// A small JSON response.
    Json { status: u16, body: String },
    /// A scripted response (`vibe_agent::fake`).
    Stream(fake::Response),
}

/// The answer to `req` (the routes and scenarios of the module docs).
pub fn plan(req: &HttpRequest, attempts: &mut Attempts) -> Plan {
    let provider = match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/status") => {
            return Plan::Json {
                status: 200,
                body: String::from(
                    r#"{"relay":"vibeos-fake","providers":{"anthropic":true,"deepseek":true}}"#,
                ),
            };
        }
        ("POST", "/v1/messages") => ProviderId::Anthropic,
        ("POST", "/deepseek/chat/completions" | "/chat/completions") => ProviderId::DeepSeek,
        _ => {
            return Plan::Json {
                status: 404,
                body: String::from(
                    r#"{"error":{"type":"not_found_error","message":"no such route"}}"#,
                ),
            };
        }
    };
    let n = attempts
        .entry((provider as u8, hash(&req.body)))
        .or_insert(0);
    *n += 1;
    Plan::Stream(fake::respond(provider, &req.body, *n))
}

/// Writes a JSON response with its reason phrase.
pub fn write_json(c: &mut impl Write, status: u16, body: &str) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        _ => "Rejected",
    };
    respond_json(c, status, reason, body)
}

/// Writes a scripted response: the head, each piece as a chunk (with its pause), and the last
/// chunk when it is complete.
pub fn write_response(c: &mut impl Write, r: &fake::Response) -> std::io::Result<()> {
    c.write_all(r.head().as_bytes())?;
    c.flush()?;
    for p in &r.parts {
        if r.pause_ms > 0 {
            thread::sleep(Duration::from_millis(r.pause_ms));
        }
        c.write_all(&fake::chunk(p.as_bytes()))?;
        c.flush()?;
    }
    if r.complete {
        c.write_all(b"0\r\n\r\n")?;
        c.flush()?;
    }
    Ok(())
}

/// A small JSON response (`Content-Length`, close).
pub fn respond_json(
    c: &mut impl Write,
    status: u16,
    reason: &str,
    body: &str,
) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    c.write_all(head.as_bytes())?;
    c.write_all(body.as_bytes())
}

/// Waits (bounded) for the client to close first, so TIME_WAIT stays on its side.
fn linger(c: &mut TcpStream, secs: u64) {
    let _ = c.set_read_timeout(Some(Duration::from_secs(secs)));
    let mut sink = [0u8; 1024];
    while matches!(c.read(&mut sink), Ok(n) if n > 0) {}
}

fn serve(mut c: TcpStream, sh: &Mutex<Shared>) -> std::io::Result<()> {
    let _ = c.set_nodelay(true);
    let _ = c.set_read_timeout(Some(Duration::from_secs(30)));
    let req = match read_request(&mut c, BODY_MAX) {
        Ok(r) => r,
        Err(ReadError::Io) => return Ok(()),
        Err(ReadError::Reject(s, m)) => {
            return respond_json(
                &mut c,
                s,
                "Rejected",
                &format!("{{\"error\":{{\"message\":\"{m}\"}}}}"),
            );
        }
    };
    let plan = {
        let mut s = sh.lock().unwrap();
        s.requests += 1;
        if is_marked(&req) {
            s.marked += 1;
        }
        for k in [
            "x-api-key",
            "authorization",
            "proxy-authorization",
            "cookie",
        ] {
            if let Some(v) = req.header(k) {
                s.auth.push(format!("{k}: {v}"));
            }
        }
        plan(&req, &mut s.attempts)
    };
    let mut r = match plan {
        Plan::Json { status, body } => {
            write_json(&mut c, status, &body)?;
            linger(&mut c, 5);
            return Ok(());
        }
        Plan::Stream(r) => r,
    };
    fill(&mut r, &req, "http://127.0.0.1:1");
    write_response(&mut c, &r)?;
    if r.complete {
        c.write_all(b"0\r\n\r\n")?;
        linger(&mut c, 5);
    } else if r.hang {
        // Hold the connection until the client gives up (or 60 s).
        linger(&mut c, 60);
    }
    // A cut response: just close.
    Ok(())
}
