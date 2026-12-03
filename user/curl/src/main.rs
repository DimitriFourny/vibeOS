//! curl: transfer a URL (HTTP/1.1 over `vibe_http`; `https://` over TLS 1.3, `vibe_rt::tls`).
//!
//! `curl [options] URL` writes the body to standard output. Options: `-o FILE` (write to
//! FILE), `-O` (to the URL's file name), `-L` (follow redirects), `-I` (HEAD, show headers),
//! `-i` (include response headers), `-s` (silent: no error messages), `-v` (show the
//! connection, request and response headers), `-f` (fail with 22 on HTTP errors), `-X
//! METHOD`, `-H 'Name: value'`, `-d DATA` (POST body), `--max-time SECS` (the whole
//! transfer: connection, TLS handshake, every read and write), `--connect-timeout SECS` (the
//! TCP connection and TLS handshake; default 60), `-A AGENT`.
//! Relative output paths are taken from the working directory (the shell's; `/data` by
//! default).
//!
//! HTTPS: TLS 1.3 only, the certificate checked against the system trust store
//! (`/etc/ssl/roots.bin` + `/data/etc/ssl/certs/*.pem`) and the URL's host; there is no
//! switch to skip the check, and no revocation check (CRL/OCSP).
//!
//! Redirects (`-L`), as curl does: a redirect from `https://` to `http://` is followed (the
//! credential headers `Authorization`, `Proxy-Authorization`, `Cookie` and `X-Api-Key` are
//! dropped when the scheme, host or port changes); 307/308 repeat the request with its body,
//! 301/302 after a POST and 303 become a GET.
//!
//! Exit codes follow curl: 1 unsupported protocol, 2 bad usage, 3 malformed URL, 6 could not
//! resolve the host, 7 could not connect, 8 weird server reply, 18 partial transfer, 22 HTTP
//! error with `-f`, 23 write error, 28 timeout, 35 TLS handshake failed (the server does not
//! speak TLS 1.3, no entropy source, no clock, protocol error), 47 too many redirects, 56
//! receive failure (also a TLS connection closed without close_notify), 60 the server's
//! certificate was refused (not trusted, host name mismatch, expired, ...).

#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write;

use vibe_http::http::{self, Error as HErr, Options, Request, Trace};
use vibe_http::url::Url;
use vibe_rt::cli::Io;
use vibe_rt::fs::File;
use vibe_rt::net::{self, HttpNetError};
use vibe_rt::time::{Duration, Instant};
use vibe_rt::tls::{self, HttpsConnector, Problem};
use vibe_rt::{Error, process};

vibe_rt::entry!(main);

const USAGE: &str = "usage: curl [-o FILE | -O] [-L] [-I] [-i] [-s] [-v] [-f] [-X METHOD] \
[-H 'Name: value'] [-d DATA] [-A AGENT] [--max-time SECS] [--connect-timeout SECS] URL\n";

struct Opts {
    url: Option<String>,
    output: Option<String>,
    remote_name: bool,
    follow: bool,
    head: bool,
    include: bool,
    silent: bool,
    verbose: bool,
    fail: bool,
    method: Option<String>,
    headers: Vec<(String, String)>,
    data: Option<Vec<u8>>,
    max_time: Option<Duration>,
    connect_timeout: Option<Duration>,
    agent: String,
}

/// `p` against the working directory (inherited from the shell; `/data` by default).
fn home_path(p: &str) -> String {
    vibe_rt::env::absolute(p).into_owned()
}

fn parse(args: &[&str]) -> Result<Opts, String> {
    let mut o = Opts {
        url: None,
        output: None,
        remote_name: false,
        follow: false,
        head: false,
        include: false,
        silent: false,
        verbose: false,
        fail: false,
        method: None,
        headers: Vec::new(),
        data: None,
        max_time: None,
        connect_timeout: None,
        agent: String::from("curl/8.0 (vibeOS)"),
    };
    let mut i = 0;
    while i < args.len() {
        let a = args[i];
        let mut val = || -> Result<&str, String> {
            i += 1;
            args.get(i)
                .copied()
                .ok_or_else(|| alloc::format!("option {a} needs a value"))
        };
        match a {
            "-o" | "--output" => o.output = Some(String::from(val()?)),
            "-O" | "--remote-name" => o.remote_name = true,
            "-L" | "--location" => o.follow = true,
            "-I" | "--head" => o.head = true,
            "-i" | "--include" => o.include = true,
            "-s" | "--silent" => o.silent = true,
            "-v" | "--verbose" => o.verbose = true,
            "-f" | "--fail" => o.fail = true,
            "-X" | "--request" => o.method = Some(String::from(val()?)),
            "-A" | "--user-agent" => o.agent = String::from(val()?),
            "-H" | "--header" => {
                let h = val()?;
                let (n, v) = h.split_once(':').ok_or("header must be 'Name: value'")?;
                o.headers
                    .push((String::from(n.trim()), String::from(v.trim())));
            }
            "-d" | "--data" => {
                let d = val()?;
                let v = o.data.get_or_insert_with(Vec::new);
                if !v.is_empty() {
                    v.push(b'&');
                }
                v.extend_from_slice(d.as_bytes());
            }
            "--connect-timeout" => {
                let s: f64 = val()?.parse().map_err(|_| "bad --connect-timeout")?;
                if !(s.is_finite() && s > 0.0) {
                    return Err(String::from("bad --connect-timeout"));
                }
                o.connect_timeout = Some(Duration::from_micros((s * 1e6) as u64));
            }
            "-m" | "--max-time" => {
                let s: f64 = val()?.parse().map_err(|_| "bad --max-time")?;
                if !(s.is_finite() && s > 0.0) {
                    return Err(String::from("bad --max-time"));
                }
                o.max_time = Some(Duration::from_micros((s * 1e6) as u64));
            }
            a if !a.starts_with('-') && o.url.is_none() => o.url = Some(String::from(a)),
            a => return Err(alloc::format!("unknown option {a}")),
        }
        i += 1;
    }
    Ok(o)
}

/// curl's exit code and message for a failure.
fn failure(e: &HErr<HttpNetError>, host: &str) -> (i32, String) {
    use alloc::format;
    match e {
        HErr::Url(u) => (3, format!("URL rejected: {u}")),
        HErr::Io(HttpNetError::TlsUnsupported) => (1, String::from("Protocol not supported")),
        HErr::Io(HttpNetError::NoEntropy) => (
            35,
            String::from("TLS connect error: no entropy source (cannot make keys)"),
        ),
        HErr::Io(HttpNetError::NoTime) => (
            35,
            String::from("TLS connect error: no wall clock (cannot check certificates)"),
        ),
        HErr::Io(HttpNetError::Tls(t)) => match tls::problem(t) {
            Problem::HostMismatch => (
                60,
                format!("SSL: the certificate does not match the host name '{host}'"),
            ),
            Problem::Untrusted
            | Problem::Expired
            | Problem::NotYetValid
            | Problem::BadCertificate => (60, format!("SSL certificate problem: {t}")),
            Problem::NoTls13 => (35, format!("TLS connect error: {t}")),
            Problem::Truncated => (56, format!("Recv failure: {t}")),
            _ => (35, format!("TLS error: {t}")),
        },
        HErr::Io(HttpNetError::Resolve(_)) => (6, format!("Could not resolve host: {host}")),
        HErr::Io(HttpNetError::Connect(Error::TIMED_OUT)) => {
            (28, format!("Connection to {host} timed out"))
        }
        HErr::Io(HttpNetError::Connect(e)) => (
            7,
            format!("Failed to connect to {host}: {}", net::error_text(*e)),
        ),
        HErr::Io(HttpNetError::Io(Error::TIMED_OUT)) => (28, String::from("Operation timed out")),
        HErr::Io(HttpNetError::Io(e)) => (56, format!("Recv failure: {}", net::error_text(*e))),
        HErr::Truncated => (
            18,
            String::from("transfer closed with outstanding read data remaining"),
        ),
        HErr::TooManyRedirects => (47, String::from("Maximum redirects followed")),
        HErr::RedirectLoop => (47, String::from("Redirect loop detected")),
        HErr::BadRequestHeader => (2, String::from("bad request header")),
        HErr::BadResponse(w) => (8, format!("Weird server reply: {w}")),
        HErr::HeadTooLarge => (8, String::from("Weird server reply: headers too large")),
    }
}

fn main() -> i32 {
    let mut io = Io::take();
    let args: Vec<&str> = process::args().skip(1).collect();
    let o = match parse(&args) {
        Ok(o) => o,
        Err(e) => {
            let _ = writeln!(io.err(), "curl: {e}\n{USAGE}");
            return 2;
        }
    };
    let Some(url_s) = o.url.clone() else {
        let _ = io.err().write_str(USAGE);
        return 2;
    };
    macro_rules! fail {
        ($code:expr, $($m:tt)*) => {{
            if !o.silent {
                io.out.flush();
                let _ = writeln!(io.err(), "curl: ({}) {}", $code, alloc::format!($($m)*));
            }
            return $code;
        }};
    }
    let url = match Url::parse(&url_s) {
        Ok(u) => u,
        Err(vibe_http::url::UrlError::UnsupportedScheme) => {
            fail!(1, "Protocol not supported: {url_s}")
        }
        Err(e) => fail!(3, "URL rejected: {e}"),
    };
    let output = if o.remote_name {
        match url.file_name() {
            Some(n) => Some(String::from(n)),
            None => fail!(23, "Remote file name has no length"),
        }
    } else {
        o.output.clone()
    };
    let mut req = Request::get(url.clone());
    req.headers = o.headers.clone();
    if let Some(d) = &o.data {
        req.method = String::from("POST");
        req.body = d.clone();
    }
    if o.head {
        req.method = String::from("HEAD");
    }
    if let Some(m) = &o.method {
        req.method = m.clone();
    }
    let deadline = o.max_time.map(Instant::after);
    let mut conn = HttpsConnector::new(deadline);
    if let Some(t) = o.connect_timeout {
        conn.connect_timeout = t;
    }
    let opts = Options {
        follow_redirects: o.follow,
        ..Options::default()
    };
    let verbose = o.verbose;
    let mut log: Vec<String> = Vec::new();
    let result = {
        let mut trace = |t: Trace| {
            if !verbose {
                return;
            }
            match t {
                Trace::Connecting(u) => {
                    log.push(alloc::format!("*   Trying {}:{}...", u.host, u.port))
                }
                Trace::RequestSent(b) => {
                    let head = b.split(|&c| c == b'\r').count();
                    let _ = head;
                    let text = String::from_utf8_lossy(b);
                    for l in text.split("\r\n") {
                        if l.is_empty() {
                            break;
                        }
                        log.push(alloc::format!("> {l}"));
                    }
                    log.push(String::from(">"));
                }
                Trace::Head(h) => {
                    for l in h.to_text().split("\r\n") {
                        if l.is_empty() {
                            break;
                        }
                        log.push(alloc::format!("< {l}"));
                    }
                    log.push(String::from("<"));
                }
                Trace::Redirect(u) => {
                    log.push(alloc::format!("* Issue another request to this URL: '{u}'"))
                }
            }
        };
        http::fetch(&mut conn, req, &opts, &o.agent, &mut trace)
    };
    if verbose
        && let Ok(r) = &result
        && let Some(t) = r.conn().tls()
    {
        let suite = t.cipher_suite().map_or("?", |s| s.name());
        let (kind, bits) = t.server_key().unwrap_or(("?", 0));
        log.insert(
            1.min(log.len()),
            alloc::format!(
                "* TLS 1.3 connection using {suite}, server key {kind} ({bits} bits), ALPN {}",
                t.alpn_protocol()
                    .map_or(String::from("none"), |p| String::from_utf8_lossy(p)
                        .into_owned())
            ),
        );
    }
    // The trace is a message (one), as curl's on its error stream.
    if !log.is_empty() {
        let mut e = io.err();
        for l in &log {
            let _ = writeln!(e, "{l}");
        }
    }
    let mut resp = match result {
        Ok(r) => r,
        Err(e) => {
            let (code, msg) = failure(&e, &url.host);
            fail!(code, "{}", msg);
        }
    };
    if o.fail && resp.head.status >= 400 {
        fail!(22, "The requested URL returned error: {}", resp.head.status);
    }
    let mut file = match &output {
        Some(name) => {
            let path = home_path(name);
            match File::create(&path) {
                Ok(f) => Some(f),
                Err(e) => fail!(23, "Failed writing to {path}: {e}"),
            }
        }
        None => None,
    };
    if o.include || o.head {
        let text = resp.head.to_text();
        match &mut file {
            Some(f) => {
                if f.write_all(text.as_bytes()).is_err() {
                    fail!(23, "Failed writing output");
                }
            }
            None => io.out.write_bytes(text.as_bytes()),
        }
    }
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = match resp.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                let (code, msg) = failure(&e, &url.host);
                fail!(code, "{}", msg);
            }
        };
        match &mut file {
            Some(f) => {
                if f.write_all(&buf[..n]).is_err() {
                    fail!(23, "Failed writing body");
                }
            }
            None => io.out.write_bytes(&buf[..n]),
        }
    }
    if let Some(f) = &file {
        let _ = f.sync_all();
    }
    io.out.flush();
    0
}
