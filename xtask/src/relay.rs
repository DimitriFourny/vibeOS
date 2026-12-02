//! `cargo xtask relay`: the guest's way to the model providers.
//!
//! vibeOS has no TLS, so the agent speaks plain HTTP to this relay on the host's loopback
//! (the guest reaches it as `10.0.2.2:PORT`); the relay adds the API key and forwards over
//! HTTPS by running the host's `curl` (xtask has no TLS either: zero crates), streaming the
//! response back as it arrives.
//!
//! | route | upstream | key (host environment, read at request time) |
//! |---|---|---|
//! | `POST /v1/messages` | `https://api.anthropic.com/v1/messages` | `ANTHROPIC_API_KEY` → `x-api-key` (+ `anthropic-version`) |
//! | `POST /deepseek/chat/completions` | `https://api.deepseek.com/chat/completions` | `DEEPSEEK_API_KEY` → `Authorization: Bearer` |
//! | `GET /status` | — | says which providers have a key: `{"relay":"vibeos","providers":{"anthropic":true,"deepseek":false}}` |
//!
//! Rules: it listens on 127.0.0.1 only; anything else is 404/405; bodies over 32 MiB are
//! 413. A key never appears on a command line (curl gets it through its own environment,
//! `--variable` + `--expand-header`), in a log, in a response or in the guest; request and
//! response bodies are not logged. `--upstream URL` (both routes) or
//! `--anthropic-upstream` / `--deepseek-upstream` point a route at a test server over plain
//! HTTP; such a route sends no key at all.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, ExitCode, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::fakemodel::{ReadError, read_request, respond_json};

pub const DEFAULT_PORT: u16 = 8787;
pub const ANTHROPIC_URL: &str = "https://api.anthropic.com/v1/messages";
pub const DEEPSEEK_URL: &str = "https://api.deepseek.com/chat/completions";
/// The API version header sent with Anthropic requests (the agent's direct path sends the
/// same).
pub use vibe_agent::provider::anthropic::ANTHROPIC_VERSION;
const BODY_MAX: usize = 32 << 20;
/// The name of the variable curl reads the key from (its own environment only).
const CURL_KEY_VAR: &str = "VIBE_RELAY_KEY";

/// Where a route's key comes from.
#[derive(Clone, Debug)]
pub enum Key {
    /// No key (a test upstream).
    None,
    /// The host environment variable, read at each request.
    Env(&'static str),
    /// A fixed value (tests only: a fake key for the fake upstream).
    #[cfg_attr(not(test), allow(dead_code))]
    Fixed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Anthropic,
    DeepSeek,
}

#[derive(Clone, Debug)]
pub struct Route {
    pub kind: Kind,
    /// The full upstream URL.
    pub url: String,
    pub key: Key,
}

impl Route {
    pub fn anthropic(upstream: Option<&str>) -> Route {
        Route {
            kind: Kind::Anthropic,
            url: upstream.map_or(ANTHROPIC_URL.into(), |u| {
                format!("{}/v1/messages", u.trim_end_matches('/'))
            }),
            key: if upstream.is_some() {
                Key::None
            } else {
                Key::Env("ANTHROPIC_API_KEY")
            },
        }
    }

    pub fn deepseek(upstream: Option<&str>) -> Route {
        Route {
            kind: Kind::DeepSeek,
            url: upstream.map_or(DEEPSEEK_URL.into(), |u| {
                format!("{}/chat/completions", u.trim_end_matches('/'))
            }),
            key: if upstream.is_some() {
                Key::None
            } else {
                Key::Env("DEEPSEEK_API_KEY")
            },
        }
    }

    /// The key now: `Ok(None)` for a keyless route, `Err(var)` when the variable is unset.
    fn key(&self) -> Result<Option<String>, &'static str> {
        match &self.key {
            Key::None => Ok(None),
            Key::Fixed(k) => Ok(Some(k.clone())),
            Key::Env(var) => match std::env::var(var) {
                Ok(v) if !v.trim().is_empty() => Ok(Some(v.trim().to_string())),
                _ => Err(var),
            },
        }
    }

    fn available(&self) -> bool {
        self.key().is_ok()
    }
}

pub struct Config {
    pub anthropic: Option<Route>,
    pub deepseek: Option<Route>,
    pub body_max: usize,
    /// Log one line per request (never bodies).
    pub log: bool,
}

/// Starts the relay on 127.0.0.1:`port` (0: any) in background threads; returns the port.
pub fn start(port: u16, cfg: Config) -> Result<u16, String> {
    let l = TcpListener::bind(("127.0.0.1", port))
        .map_err(|e| format!("relay: cannot listen on 127.0.0.1:{port}: {e}"))?;
    let port = l.local_addr().map_err(|e| e.to_string())?.port();
    let cfg = Arc::new(cfg);
    thread::spawn(move || {
        for c in l.incoming().flatten() {
            let cfg = cfg.clone();
            thread::spawn(move || handle(c, &cfg));
        }
    });
    Ok(port)
}

/// curl 8.3 or later (for `--variable` / `--expand-header`).
pub fn check_curl() -> Result<(), String> {
    let out = Command::new("curl")
        .arg("--version")
        .output()
        .map_err(|e| format!("relay needs curl on the host: {e}"))?;
    let v = String::from_utf8_lossy(&out.stdout);
    let ver = v.split_whitespace().nth(1).unwrap_or("");
    let mut it = ver.split('.').map(|x| x.parse::<u32>().unwrap_or(0));
    let (major, minor) = (it.next().unwrap_or(0), it.next().unwrap_or(0));
    if (major, minor) < (8, 3) {
        return Err(format!("relay needs curl 8.3 or later (found '{ver}')"));
    }
    Ok(())
}

pub fn main(args: &[String]) -> Result<ExitCode, String> {
    let mut port = DEFAULT_PORT;
    let (mut a_up, mut d_up): (Option<String>, Option<String>) = (None, None);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = || {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{a} needs a value"))
        };
        match a.as_str() {
            "--port" => port = val()?.parse().map_err(|_| "bad --port")?,
            "--upstream" => {
                let u = val()?;
                a_up = Some(u.clone());
                d_up = Some(u);
            }
            "--anthropic-upstream" => a_up = Some(val()?),
            "--deepseek-upstream" => d_up = Some(val()?),
            "-h" | "--help" => {
                println!(
                    "usage: cargo xtask relay [--port N] [--upstream URL] [--anthropic-upstream URL] [--deepseek-upstream URL]"
                );
                return Ok(ExitCode::SUCCESS);
            }
            o => return Err(format!("relay: unknown option '{o}'")),
        }
    }
    check_curl()?;
    let cfg = Config {
        anthropic: Some(Route::anthropic(a_up.as_deref())),
        deepseek: Some(Route::deepseek(d_up.as_deref())),
        body_max: BODY_MAX,
        log: true,
    };
    announce(&cfg);
    let port = start(port, cfg)?;
    eprintln!(
        "relay: listening on 127.0.0.1:{port} (the guest uses http://10.0.2.2:{port}); Ctrl-C stops it"
    );
    loop {
        thread::park();
    }
}

/// Says which providers are configured (never the keys).
pub fn announce(cfg: &Config) {
    for r in [&cfg.anthropic, &cfg.deepseek].into_iter().flatten() {
        let name = match r.kind {
            Kind::Anthropic => "anthropic",
            Kind::DeepSeek => "deepseek",
        };
        let state = match (&r.key, r.available()) {
            (Key::None, _) => format!("test upstream {} (no key)", r.url),
            (Key::Env(v), true) => format!("{} (key from {v})", r.url),
            (Key::Env(v), false) => format!("no key: set {v} in this shell to enable it"),
            (Key::Fixed(_), _) => format!("{} (fixed key)", r.url),
        };
        eprintln!("relay: {name}: {state}");
    }
}

fn error_body(kind: &str, msg: &str) -> String {
    let mut o = vibe_json::Object::new();
    let mut e = vibe_json::Object::new();
    e.insert("type", kind);
    e.insert("message", msg);
    o.insert("type", "error");
    o.insert("error", vibe_json::Value::Object(e));
    vibe_json::Value::Object(o).to_string()
}

fn handle(mut c: TcpStream, cfg: &Config) {
    let _ = c.set_nodelay(true);
    let _ = c.set_read_timeout(Some(Duration::from_secs(60)));
    let t0 = Instant::now();
    let req = match read_request(&mut c, cfg.body_max) {
        Ok(r) => r,
        Err(ReadError::Io) => return,
        Err(ReadError::Reject(s, m)) => {
            let _ = respond_json(
                &mut c,
                s,
                "Rejected",
                &error_body("invalid_request_error", &format!("relay: {m}")),
            );
            return;
        }
    };
    let route = match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/status") => {
            let b = |r: &Option<Route>| r.as_ref().is_some_and(Route::available);
            let body = format!(
                r#"{{"relay":"vibeos","providers":{{"anthropic":{},"deepseek":{}}}}}"#,
                b(&cfg.anthropic),
                b(&cfg.deepseek)
            );
            let _ = respond_json(&mut c, 200, "OK", &body);
            return;
        }
        ("POST", "/v1/messages") => cfg.anthropic.as_ref(),
        ("POST", "/deepseek/chat/completions") => cfg.deepseek.as_ref(),
        (_, "/v1/messages" | "/deepseek/chat/completions" | "/status") => {
            let _ = respond_json(
                &mut c,
                405,
                "Method Not Allowed",
                &error_body("invalid_request_error", "relay: method not allowed"),
            );
            return;
        }
        _ => {
            let _ = respond_json(
                &mut c,
                404,
                "Not Found",
                &error_body(
                    "not_found_error",
                    "relay: no such route (POST /v1/messages, POST /deepseek/chat/completions, GET /status)",
                ),
            );
            return;
        }
    };
    let Some(route) = route else {
        let _ = respond_json(
            &mut c,
            404,
            "Not Found",
            &error_body("not_found_error", "relay: this provider is not configured"),
        );
        return;
    };
    let key = match route.key() {
        Ok(k) => k,
        Err(var) => {
            let _ = respond_json(
                &mut c,
                401,
                "Unauthorized",
                &error_body(
                    "authentication_error",
                    &format!(
                        "relay: {var} is not set on the host (export it and restart `cargo xtask relay`)"
                    ),
                ),
            );
            return;
        }
    };
    let beta = req.header("anthropic-beta").map(str::to_string);
    let status = forward(&mut c, route, key, beta, &req.body);
    if cfg.log {
        eprintln!(
            "relay: {} {} -> {} ({} bytes up, {:.1} s)",
            req.method,
            req.path,
            status.map_or_else(|| "cut".to_string(), |s| s.to_string()),
            req.body.len(),
            t0.elapsed().as_secs_f64()
        );
    }
}

/// The curl arguments for `route` (the key is never among them: only a reference to
/// curl's own environment variable).
pub fn curl_args(route: &Route, with_key: bool, beta: Option<&str>) -> Vec<String> {
    let mut a: Vec<String> = [
        "-q", // no ~/.curlrc
        "--silent",
        "--show-error",
        "--no-buffer",
        "--include",
        "--suppress-connect-headers",
        "--connect-timeout",
        "30",
        "--max-time",
        "3600",
        "-X",
        "POST",
        "--data-binary",
        "@-",
        "-H",
        "Content-Type: application/json",
        "-H",
        "Expect:",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    if route.kind == Kind::Anthropic {
        a.push("-H".into());
        a.push(format!("anthropic-version: {ANTHROPIC_VERSION}"));
        if let Some(b) = beta
            && !b.contains(['\r', '\n'])
        {
            a.push("-H".into());
            a.push(format!("anthropic-beta: {b}"));
        }
    }
    if with_key {
        a.push("--variable".into());
        a.push(format!("%{CURL_KEY_VAR}"));
        a.push("--expand-header".into());
        a.push(match route.kind {
            Kind::Anthropic => format!("x-api-key: {{{{{CURL_KEY_VAR}}}}}"),
            Kind::DeepSeek => format!("Authorization: Bearer {{{{{CURL_KEY_VAR}}}}}"),
        });
    }
    a.push(route.url.clone());
    a
}

/// Forwards one request through curl, streaming the response to the guest (chunked).
/// Returns the upstream status (`None`: no response).
fn forward(
    c: &mut TcpStream,
    route: &Route,
    key: Option<String>,
    beta: Option<String>,
    body: &[u8],
) -> Option<u16> {
    let mut cmd = Command::new("curl");
    cmd.args(curl_args(route, key.is_some(), beta.as_deref()))
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("DEEPSEEK_API_KEY")
        .env_remove(CURL_KEY_VAR)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(k) = &key {
        cmd.env(CURL_KEY_VAR, k);
    }
    let mut child = match cmd.spawn() {
        Ok(ch) => ch,
        Err(e) => {
            let _ = respond_json(
                c,
                502,
                "Bad Gateway",
                &error_body("api_error", &format!("relay: cannot run curl: {e}")),
            );
            return None;
        }
    };
    let mut stdin = child.stdin.take().unwrap();
    let body = body.to_vec();
    let writer = thread::spawn(move || {
        let _ = stdin.write_all(&body);
    });
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let err_reader = thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });
    // The head(s) curl prints with --include, then the body.
    let mut buf = Vec::new();
    let mut b = vec![0u8; 16 * 1024];
    let head = loop {
        match find_head(&buf) {
            Some((end, status, headers)) => {
                buf.drain(..end);
                if (100..200).contains(&status) {
                    continue;
                }
                break Some((status, headers));
            }
            None => match stdout.read(&mut b) {
                Ok(0) | Err(_) => break None,
                Ok(n) => buf.extend_from_slice(&b[..n]),
            },
        }
    };
    let Some((status, headers)) = head else {
        let _ = child.wait();
        let _ = writer.join();
        let err = err_reader.join().unwrap_or_default();
        let msg = format!("relay: no response from {} ({})", route.url, err.trim());
        let _ = respond_json(c, 502, "Bad Gateway", &error_body("api_error", &msg));
        return None;
    };
    let mut out = format!("HTTP/1.1 {status} {}\r\n", reason(status));
    for (n, v) in &headers {
        let l = n.to_ascii_lowercase();
        let keep = matches!(
            l.as_str(),
            "content-type" | "retry-after" | "x-should-retry" | "request-id"
        ) || l.starts_with("anthropic-ratelimit-")
            || l.starts_with("x-ratelimit-");
        if keep {
            out.push_str(&format!("{n}: {v}\r\n"));
        }
    }
    out.push_str("Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n");
    let mut ok = c.write_all(out.as_bytes()).is_ok();
    if ok && !buf.is_empty() {
        ok = c.write_all(&vibe_agent::fake::chunk(&buf)).is_ok();
    }
    while ok {
        match stdout.read(&mut b) {
            Ok(0) | Err(_) => break,
            Ok(n) => ok = c.write_all(&vibe_agent::fake::chunk(&b[..n])).is_ok(),
        }
    }
    if !ok {
        // The guest went away (Ctrl-C): stop the upstream request too.
        let _ = child.kill();
    }
    let done = child.wait().is_ok_and(|s| s.success());
    let _ = writer.join();
    let _ = err_reader.join();
    if ok && done {
        let _ = c.write_all(b"0\r\n\r\n");
        let _ = c.flush();
        // Let the guest close first.
        let _ = c.set_read_timeout(Some(Duration::from_secs(5)));
        let mut sink = [0u8; 256];
        while matches!(c.read(&mut sink), Ok(n) if n > 0) {}
    }
    // Otherwise the response ends without its last chunk: the guest sees a cut stream.
    Some(status)
}

/// A complete head at the start of `buf`: (its length, status, headers). Accepts
/// `HTTP/1.1 200 OK` and `HTTP/2 200`.
type Headers = Vec<(String, String)>;

fn find_head(buf: &[u8]) -> Option<(usize, u16, Headers)> {
    let end = buf.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
    let text = String::from_utf8_lossy(&buf[..end]);
    let mut lines = text.split("\r\n");
    let status = lines.next()?.split_whitespace().nth(1)?.parse().ok()?;
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(n, v)| (n.trim().to_string(), v.trim().to_string()))
        .collect();
    Some((end, status, headers))
}

fn reason(s: u16) -> &'static str {
    match s {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        402 => "Payment Required",
        403 => "Forbidden",
        404 => "Not Found",
        413 => "Payload Too Large",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        529 => "Overloaded",
        _ => "Status",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fakemodel::FakeModel;
    use vibe_http::push::ResponseDecoder;

    /// Sends a raw request to the relay; returns (status, headers, body, time to the first
    /// body byte, total time).
    fn call(port: u16, raw: &[u8]) -> (u16, String, Vec<u8>, Duration, Duration) {
        let t0 = Instant::now();
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        s.write_all(raw).unwrap();
        let mut d = ResponseDecoder::new(false);
        let mut body = Vec::new();
        let mut first = None;
        let mut b = [0u8; 4096];
        loop {
            let n = s.read(&mut b).unwrap_or(0);
            if n == 0 {
                break;
            }
            d.feed(&b[..n], &mut body).unwrap();
            if first.is_none() && !body.is_empty() {
                first = Some(t0.elapsed());
            }
            if d.is_done() {
                break;
            }
        }
        let h = d.head().unwrap();
        (
            h.status,
            h.to_text(),
            body,
            first.unwrap_or_default(),
            t0.elapsed(),
        )
    }

    fn post(path: &str, body: &str, extra: &str) -> Vec<u8> {
        format!("POST {path} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{extra}\r\n{body}", body.len()).into_bytes()
    }

    fn anthropic_body(model: &str, script: &str) -> String {
        format!(
            r#"{{"model":"{model}","max_tokens":100,"stream":true,"messages":[{{"role":"user","content":[{{"type":"text","text":"{script}"}}]}}]}}"#
        )
    }

    fn deepseek_body(model: &str, script: &str) -> String {
        format!(
            r#"{{"model":"{model}","stream":true,"stream_options":{{"include_usage":true}},"messages":[{{"role":"user","content":"{script}"}}]}}"#
        )
    }

    fn relay(up: &FakeModel, key: Key, max: usize) -> u16 {
        let base = format!("http://127.0.0.1:{}", up.port);
        let mut a = Route::anthropic(Some(&base));
        let mut d = Route::deepseek(Some(&base));
        a.key = key.clone();
        d.key = key;
        start(
            0,
            Config {
                anthropic: Some(a),
                deepseek: Some(d),
                body_max: max,
                log: false,
            },
        )
        .unwrap()
    }

    #[test]
    fn streams_both_routes_without_a_key() {
        check_curl().unwrap();
        let up = FakeModel::start().unwrap();
        let port = relay(&up, Key::None, BODY_MAX);
        let (st, head, body, _, _) = call(
            port,
            &post(
                "/v1/messages",
                &anthropic_body("fake", "say hello relay"),
                "anthropic-beta: server-side-fallback-2026-07-01\r\n",
            ),
        );
        assert_eq!(st, 200, "{head}");
        assert!(head.contains("text/event-stream"), "{head}");
        let text = String::from_utf8(body).unwrap();
        assert!(
            text.contains("message_stop") && text.contains("\"text_delta\""),
            "{text}"
        );
        let (st, _, body, _, _) = call(
            port,
            &post(
                "/deepseek/chat/completions",
                &deepseek_body("fake", "say hi"),
                "",
            ),
        );
        assert_eq!(st, 200);
        assert!(
            String::from_utf8(body)
                .unwrap()
                .ends_with("data: [DONE]\n\n")
        );
        assert!(
            up.auth_seen().is_empty(),
            "a test upstream gets no key: {:?}",
            up.auth_seen()
        );
        // Status: keyless test routes are available.
        let (st, _, body, _, _) = call(port, b"GET /status HTTP/1.1\r\nHost: x\r\n\r\n");
        assert_eq!(st, 200);
        assert_eq!(
            String::from_utf8(body).unwrap(),
            r#"{"relay":"vibeos","providers":{"anthropic":true,"deepseek":true}}"#
        );
    }

    #[test]
    fn adds_the_key_without_putting_it_on_the_command_line() {
        let fake_key = "test-key-not-real-0123";
        let r = Route {
            key: Key::Fixed(fake_key.into()),
            ..Route::deepseek(Some("http://127.0.0.1:1"))
        };
        let args = curl_args(&r, true, None);
        assert!(!args.iter().any(|a| a.contains(fake_key)), "{args:?}");
        assert!(args.contains(&"Authorization: Bearer {{VIBE_RELAY_KEY}}".to_string()));
        let up = FakeModel::start().unwrap();
        let port = relay(&up, Key::Fixed(fake_key.into()), BODY_MAX);
        let (st, ..) = call(
            port,
            &post("/v1/messages", &anthropic_body("fake", "say k"), ""),
        );
        assert_eq!(st, 200);
        let (st, ..) = call(
            port,
            &post(
                "/deepseek/chat/completions",
                &deepseek_body("fake", "say k"),
                "",
            ),
        );
        assert_eq!(st, 200);
        assert_eq!(
            up.auth_seen(),
            [
                format!("x-api-key: {fake_key}"),
                format!("authorization: Bearer {fake_key}")
            ]
        );
    }

    #[test]
    fn rejects_and_reports() {
        let up = FakeModel::start().unwrap();
        let port = relay(&up, Key::None, 1000);
        let (st, ..) = call(port, b"GET /v1/messages HTTP/1.1\r\nHost: x\r\n\r\n");
        assert_eq!(st, 405);
        let (st, ..) = call(port, &post("/v2/other", "{}", ""));
        assert_eq!(st, 404);
        let (st, ..) = call(port, &post("/v1/messages", &"x".repeat(2000), ""));
        assert_eq!(st, 413);
        let (st, ..) = call(
            port,
            b"POST /v1/messages HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
        );
        assert_eq!(st, 411);
        assert_eq!(up.requests(), 0, "nothing rejected reaches the upstream");
        // Errors from the upstream pass through with their retry headers.
        let (st, head, body, ..) = call(
            port,
            &post("/v1/messages", &anthropic_body("fake-429", "say x"), ""),
        );
        assert_eq!(st, 429);
        assert!(
            head.to_ascii_lowercase().contains("retry-after: 1"),
            "{head}"
        );
        assert!(
            String::from_utf8(body)
                .unwrap()
                .contains("rate_limit_error")
        );
        // A route whose key variable is unset: 401 naming the variable, status false.
        let a = Route {
            key: Key::Env("VIBE_RELAY_TEST_UNSET_VARIABLE"),
            ..Route::anthropic(Some("http://127.0.0.1:1"))
        };
        let port = start(
            0,
            Config {
                anthropic: Some(a),
                deepseek: None,
                body_max: BODY_MAX,
                log: false,
            },
        )
        .unwrap();
        let (st, _, body, ..) = call(
            port,
            &post("/v1/messages", &anthropic_body("fake", "say x"), ""),
        );
        assert_eq!(st, 401);
        assert!(
            String::from_utf8(body)
                .unwrap()
                .contains("VIBE_RELAY_TEST_UNSET_VARIABLE is not set")
        );
        let (_, _, body, ..) = call(port, b"GET /status HTTP/1.1\r\nHost: x\r\n\r\n");
        assert_eq!(
            String::from_utf8(body).unwrap(),
            r#"{"relay":"vibeos","providers":{"anthropic":false,"deepseek":false}}"#
        );
        let (st, ..) = call(port, &post("/deepseek/chat/completions", "{}", ""));
        assert_eq!(st, 404);
    }

    #[test]
    fn upstream_down_is_a_502() {
        check_curl().unwrap();
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let dead = l.local_addr().unwrap().port();
        drop(l);
        let port = start(
            0,
            Config {
                anthropic: Some(Route::anthropic(Some(&format!("http://127.0.0.1:{dead}")))),
                deepseek: None,
                body_max: BODY_MAX,
                log: false,
            },
        )
        .unwrap();
        let (st, _, body, ..) = call(
            port,
            &post("/v1/messages", &anthropic_body("fake", "say x"), ""),
        );
        assert_eq!(st, 502);
        assert!(
            String::from_utf8(body)
                .unwrap()
                .contains("no response from")
        );
    }

    #[test]
    fn streams_unbuffered() {
        let up = FakeModel::start().unwrap();
        let port = relay(&up, Key::None, BODY_MAX);
        let script =
            "say a fairly long answer that the slow server trickles out one event at a time";
        let (st, _, body, first, total) = call(
            port,
            &post(
                "/deepseek/chat/completions",
                &deepseek_body("fake-slow", script),
                "",
            ),
        );
        assert_eq!(st, 200);
        assert!(String::from_utf8(body).unwrap().contains("[DONE]"));
        assert!(
            total > Duration::from_millis(1500),
            "trickle took {total:?}"
        );
        assert!(
            first < total / 3,
            "first byte after {first:?} of {total:?}: buffered?"
        );
    }
}
