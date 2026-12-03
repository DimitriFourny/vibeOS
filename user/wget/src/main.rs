//! wget: download a URL to a file (HTTP/1.1 over `vibe_http`; `https://` over TLS 1.3,
//! `vibe_rt::tls`, the certificate checked against the system trust store and the host).
//!
//! `wget [-q] [-O FILE] [-T SECS] URL` saves to the URL's file name (`index.html` for a
//! directory), or FILE (`-O -`: standard output), following redirects. On a terminal a
//! progress line is updated a few times per second. Relative paths are taken from the
//! working directory (the shell's; `/data` by default). `-T SECS` bounds connecting (TCP and
//! the TLS handshake) and every read (an idle timeout; 900 s without `-T`, as GNU wget's
//! read timeout). Redirects from https to http are followed, as GNU wget does. No
//! revocation check (CRL/OCSP).
//!
//! Exit codes follow wget: 1 generic error, 2 bad usage, 3 file I/O error, 4 network failure
//! (resolve, connect, timeout, reset, truncated, TLS handshake failure), 5 TLS verification
//! failure (certificate not trusted, host name mismatch, expired, ...; no entropy source or
//! clock), 7 protocol error, 8 the server answered with an error status.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write;

use vibe_http::http::{self, Error as HErr, Options, Request};
use vibe_http::url::Url;
use vibe_rt::cli::Io;
use vibe_rt::fs::File;
use vibe_rt::net::{self, HttpNetError};
use vibe_rt::process;
use vibe_rt::time::{Duration, Instant};
use vibe_rt::tls::{self, HttpsConnector, Problem};

vibe_rt::entry!(main);

const USAGE: &str = "usage: wget [-q] [-O FILE] [-T SECS] URL\n";

/// `p` against the working directory (inherited from the shell; `/data` by default).
fn home_path(p: &str) -> String {
    vibe_rt::env::absolute(p).into_owned()
}

struct Size(u64);

impl core::fmt::Display for Size {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let b = self.0;
        if b < 1024 {
            write!(f, "{b}B")
        } else if b < 1024 * 1024 {
            write!(f, "{}.{}K", b / 1024, b % 1024 * 10 / 1024)
        } else {
            let m = b * 10 / (1024 * 1024);
            write!(f, "{}.{}M", m / 10, m % 10)
        }
    }
}

fn describe(e: &HErr<HttpNetError>, host: &str) -> (i32, String) {
    use alloc::format;
    match e {
        HErr::Url(u) => (1, format!("{u}")),
        HErr::Io(HttpNetError::TlsUnsupported) => (1, String::from("unsupported scheme")),
        HErr::Io(HttpNetError::NoEntropy) => (
            5,
            String::from("cannot use TLS: no entropy source (cannot make keys)"),
        ),
        HErr::Io(HttpNetError::NoTime) => (
            5,
            String::from("cannot use TLS: no wall clock (cannot check certificates)"),
        ),
        HErr::Io(HttpNetError::Tls(t)) => match tls::problem(t) {
            Problem::HostMismatch => (
                5,
                format!("cannot verify {host}'s certificate: the host name does not match"),
            ),
            Problem::Untrusted
            | Problem::Expired
            | Problem::NotYetValid
            | Problem::BadCertificate => (5, format!("cannot verify {host}'s certificate: {t}")),
            Problem::NoTls13 => (4, format!("TLS handshake with {host} failed: {t}")),
            _ => (4, format!("TLS error: {t}")),
        },
        HErr::Io(HttpNetError::Resolve(_)) => {
            (4, format!("unable to resolve host address '{host}'"))
        }
        HErr::Io(HttpNetError::Connect(e)) => (
            4,
            format!("failed to connect to {host}: {}", net::error_text(*e)),
        ),
        HErr::Io(HttpNetError::Io(e)) => (4, format!("read error: {}", net::error_text(*e))),
        HErr::Truncated => (
            4,
            String::from("connection closed before the end of the file"),
        ),
        HErr::TooManyRedirects | HErr::RedirectLoop => (7, format!("{}", DisplayErr(e))),
        HErr::BadRequestHeader | HErr::BadResponse(_) | HErr::HeadTooLarge => {
            (7, format!("{}", DisplayErr(e)))
        }
    }
}

struct DisplayErr<'a>(&'a HErr<HttpNetError>);

impl core::fmt::Display for DisplayErr<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}", self.0)
    }
}

fn main() -> i32 {
    let mut io = Io::take();
    let args: Vec<&str> = process::args().skip(1).collect();
    let (mut quiet, mut out_name, mut timeout, mut url_s) = (false, None, None, None);
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "-q" => quiet = true,
            "-O" => {
                i += 1;
                out_name = args.get(i).map(|s| String::from(*s));
            }
            "-T" => {
                i += 1;
                timeout = args
                    .get(i)
                    .and_then(|s| s.parse::<u64>().ok())
                    .map(Duration::from_secs);
                if timeout.is_none() {
                    let _ = io.err().write_str(USAGE);
                    return 2;
                }
            }
            a if !a.starts_with('-') && url_s.is_none() => url_s = Some(a),
            _ => {
                let _ = io.err().write_str(USAGE);
                return 2;
            }
        }
        i += 1;
    }
    let Some(url_s) = url_s else {
        let _ = io.err().write_str(USAGE);
        return 2;
    };
    macro_rules! fail {
        ($code:expr, $($m:tt)*) => {{
            io.out.flush();
            let _ = writeln!(io.err(), "wget: {}", alloc::format!($($m)*));
            return $code;
        }};
    }
    let url = match Url::parse(url_s) {
        Ok(u) => u,
        Err(e) => fail!(1, "{url_s}: {e}"),
    };
    let mut conn = HttpsConnector::new(None);
    if let Some(t) = timeout {
        conn.connect_timeout = t;
    }
    // `-T` bounds every read too (an idle timeout, as wget's --read-timeout, default 900 s):
    // a server that stops sending cannot stall the download forever.
    conn.read_timeout = Some(timeout.unwrap_or(Duration::from_secs(900)));
    let opts = Options {
        follow_redirects: true,
        max_redirects: 20,
    };
    let progress = !quiet && io.out.is_terminal() && out_name.as_deref() != Some("-");
    let mut redirects: Vec<String> = Vec::new();
    let resp = http::fetch(
        &mut conn,
        Request::get(url.clone()),
        &opts,
        "Wget/1.21 (vibeOS)",
        &mut |t| {
            if let http::Trace::Redirect(u) = t {
                redirects.push(alloc::format!("{u}"));
            }
        },
    );
    if !quiet {
        for r in &redirects {
            let _ = writeln!(io.err(), "Location: {r} [following]");
        }
    }
    let mut resp = match resp {
        Ok(r) => r,
        Err(e) => {
            let (code, msg) = describe(&e, &url.host);
            fail!(code, "{msg}");
        }
    };
    if !quiet {
        let _ = writeln!(
            io.err(),
            "HTTP request sent, awaiting response... {} {}",
            resp.head.status,
            resp.head.reason
        );
    }
    if resp.head.status >= 400 {
        fail!(
            8,
            "server returned {} {}",
            resp.head.status,
            resp.head.reason
        );
    }
    let total = resp.content_length();
    let name = match &out_name {
        Some(n) => n.clone(),
        None => String::from(
            resp.url
                .file_name()
                .or(url.file_name())
                .unwrap_or("index.html"),
        ),
    };
    let to_stdout = name == "-";
    let path = home_path(&name);
    let file = if to_stdout {
        None
    } else {
        match File::create(&path) {
            Ok(f) => Some(f),
            Err(e) => fail!(3, "{path}: {e}"),
        }
    };
    if !quiet && !to_stdout {
        match total {
            Some(t) => {
                let _ = writeln!(io.err(), "Length: {t} ({})", Size(t));
            }
            None => {
                let _ = writeln!(io.err(), "Length: unspecified");
            }
        }
        let _ = writeln!(io.err(), "Saving to: '{path}'");
    }
    let start = Instant::now();
    let mut last_draw = start;
    let mut got = 0u64;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = match resp.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                let (code, msg) = describe(&e, &url.host);
                if progress {
                    let _ = io.err().write_str("\n");
                }
                fail!(code, "{msg}");
            }
        };
        match &file {
            Some(f) => {
                if let Err(e) = f.write_all(&buf[..n]) {
                    fail!(3, "{path}: {e}");
                }
            }
            None => io.out.write_bytes(&buf[..n]),
        }
        got += n as u64;
        if progress && last_draw.elapsed() >= Duration::from_millis(250) {
            last_draw = Instant::now();
            draw(&mut io, got, total, start);
        }
    }
    if let Some(f) = &file {
        let _ = f.sync_all();
    }
    if progress {
        draw(&mut io, got, total, start);
        let _ = io.err().write_str("\n");
    }
    if !quiet && !to_stdout {
        let ms = start.elapsed().as_millis().max(1) as u64;
        let _ = writeln!(
            io.err(),
            "'{path}' saved [{got}{}] in {}.{:03}s ({}/s)",
            total.map(|t| alloc::format!("/{t}")).unwrap_or_default(),
            ms / 1000,
            ms % 1000,
            Size(got * 1000 / ms)
        );
    }
    io.out.flush();
    0
}

fn draw(io: &mut Io, got: u64, total: Option<u64>, start: Instant) {
    let ms = start.elapsed().as_millis().max(1) as u64;
    let rate = Size(got * 1000 / ms);
    let _ = match total {
        Some(t) if t > 0 => {
            let pct = (got * 100 / t).min(100);
            let w = 30;
            let fill = (pct as usize * w) / 100;
            let mut bar = String::new();
            for k in 0..w {
                bar.push(if k < fill {
                    '='
                } else if k == fill {
                    '>'
                } else {
                    ' '
                });
            }
            write!(
                io.err(),
                "\r{pct:3}% [{bar}] {:>7} {rate}/s   ",
                alloc::format!("{}", Size(got))
            )
        }
        _ => write!(
            io.err(),
            "\r{:>7} {rate}/s   ",
            alloc::format!("{}", Size(got))
        ),
    };
    io.out.flush();
}
