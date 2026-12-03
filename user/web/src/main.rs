//! web: read a web page as text — fetch a URL over HTTP or HTTPS and print its readable text
//! (no JavaScript, no layout).
//!
//! ```text
//! web [options] URL        the page's text: title, headings (#), lists, tables, links as
//!                          `text [n]` with the numbered URLs at the end
//! web [options] - | FILE   the same for HTML read from the input stream or a file
//!                          (`curl -s URL | web -`); --base URL resolves its relative links
//! ```
//!
//! Options: `-r`/`--raw` (the body as it is), `--links` (only the numbered links), `--all` (the
//! whole page; by default the main content — `main`/`article` — when the page has one), `--max
//! N` and `--offset N` (a window of N characters from character N; the end says where the next
//! one starts), `-i` (first the final URL, status and type), `--allow-private` (connect to
//! local and private addresses: loopback, 10/8, 172.16/12, 192.168/16, CGNAT, link-local),
//! `--allow ADDR[:PORT]` (that one address only), `--max-time SECS` (30), `--connect-timeout
//! SECS` (10). Redirects are followed (5 at most), each checked like the first URL. HTML is
//! rendered; `text/*`, JSON and XML are printed as they are (control characters removed);
//! other types are not printed. Bodies are read up to 4 MiB (the rest is cut, with a note).
//!
//! Exit status (curl's numbers where they exist): 0 done, 1 unsupported scheme, 2 usage, 3 URL
//! refused (user@host, whitespace, control characters...), 4 content type not shown, 6 host
//! not resolved, 7 no connection, 8 invalid reply, 9 address refused (local or private
//! without --allow-private), 18 body cut short, 22 HTTP status 400 or more (the page is still
//! printed), 26 local file unreadable, 28 timeout, 35 TLS handshake, 47 redirects, 56 receive
//! failure, 60 certificate refused, 61 compressed body (not supported yet).

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write;

use vibe_html::web::{self as hweb, Content};
use vibe_html::{Kind, Mode, Options, Page, url as hurl};
use vibe_rt::cli::{Io, Out};
use vibe_rt::fs::File;
use vibe_rt::io::Read;
use vibe_rt::net::Ipv4Addr;
use vibe_rt::process;
use vibe_rt::time::Duration;
use web::{Fetched, Outcome, Private, Request, Show, describe, fetch, size};

vibe_rt::entry!(main);

const USAGE: &str = "usage: web [-r] [--links] [--all] [--max N] [--offset N] [-i] [--base URL] \
[--allow-private] [--allow ADDR[:PORT]] [--max-time SECS] [--connect-timeout SECS] URL|-|FILE\n";

struct Opts {
    target: Option<String>,
    raw: bool,
    links: bool,
    all: bool,
    max: Option<usize>,
    offset: usize,
    info: bool,
    base: Option<String>,
    private: Private,
    max_time: Option<Duration>,
    connect: Option<Duration>,
}

fn secs(v: &str, what: &str) -> Result<Duration, String> {
    let s: f64 = v.parse().map_err(|_| format!("bad {what}"))?;
    if !(s.is_finite() && s > 0.0 && s < 1e6) {
        return Err(format!("bad {what}"));
    }
    Ok(Duration::from_micros((s * 1e6) as u64))
}

fn parse(args: &[&str]) -> Result<Opts, String> {
    let mut o = Opts {
        target: None,
        raw: false,
        links: false,
        all: false,
        max: None,
        offset: 0,
        info: false,
        base: None,
        private: Private::Refuse,
        max_time: None,
        connect: None,
    };
    let mut i = 0;
    while i < args.len() {
        let a = args[i];
        let mut val = || -> Result<&str, String> {
            i += 1;
            args.get(i)
                .copied()
                .ok_or_else(|| format!("option {a} needs a value"))
        };
        match a {
            "-r" | "--raw" => o.raw = true,
            "--links" => o.links = true,
            "--all" => o.all = true,
            "-i" => o.info = true,
            "--max" => o.max = Some(val()?.parse().map_err(|_| "bad --max")?),
            "--offset" => o.offset = val()?.parse().map_err(|_| "bad --offset")?,
            "--base" => o.base = Some(String::from(val()?)),
            "--allow-private" => o.private = Private::All,
            "--allow" => {
                let v = val()?;
                let (a, p) = match v.split_once(':') {
                    Some((a, p)) => (a, Some(p.parse::<u16>().map_err(|_| "bad --allow port")?)),
                    None => (v, None),
                };
                let a = Ipv4Addr::parse(a).ok_or("--allow wants an IPv4 address")?;
                match &mut o.private {
                    Private::Only(l) => l.push((a, p)),
                    Private::Refuse => o.private = Private::Only(vec![(a, p)]),
                    Private::All => {}
                }
            }
            "--max-time" => o.max_time = Some(secs(val()?, "--max-time")?),
            "--connect-timeout" => o.connect = Some(secs(val()?, "--connect-timeout")?),
            "-h" | "--help" => return Err(String::new()),
            a if (!a.starts_with('-') || a == "-") && o.target.is_none() => {
                o.target = Some(String::from(a))
            }
            a => return Err(format!("unknown option {a}")),
        }
        i += 1;
    }
    Ok(o)
}

fn options(o: &Opts) -> Options {
    Options {
        mode: if o.all { Mode::All } else { Mode::Main },
        offset: if o.links { 0 } else { o.offset },
        max: if o.links {
            usize::MAX
        } else {
            o.max.unwrap_or(usize::MAX)
        },
        base: None,
    }
}

fn print_page(out: &mut Out, p: &Page, o: &Opts, again: &str) {
    if o.links {
        for (n, u) in &p.links {
            let _ = writeln!(out, "[{n}] {u}");
        }
        return;
    }
    if let Some(t) = &p.title
        && p.offset == 0
    {
        let _ = writeln!(out, "{t}\n");
    }
    out.write_bytes(p.text.as_bytes());
    if !p.text.is_empty() && !p.text.ends_with('\n') {
        let _ = out.write_str("\n");
    }
    if !p.links.is_empty() {
        let _ = out.write_str("\nlinks:\n");
        for (n, u) in &p.links {
            let _ = writeln!(out, "[{n}] {u}");
        }
    }
    if let Some(n) = p.next {
        let _ = writeln!(
            out,
            "\n[web: the text goes on ({} characters in all): web --offset {n}{} {again}]",
            p.total,
            o.max.map_or(String::new(), |m| format!(" --max {m}"))
        );
    }
    for n in &p.notes {
        let _ = writeln!(out, "[web: {n}]");
    }
}

/// Reads at most `max` bytes; `true` if there was more.
fn read_bounded(r: &mut dyn Read, max: usize) -> vibe_rt::Result<(Vec<u8>, bool)> {
    let mut v = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            return Ok((v, false));
        }
        let room = max - v.len();
        v.extend_from_slice(&buf[..n.min(room)]);
        if n > room {
            return Ok((v, true));
        }
    }
}

fn local(io: &mut Io, o: &Opts, target: &str) -> i32 {
    let max = web::Limits::default().body;
    let read = if target == "-" {
        match io.input.take() {
            Some(mut s) => read_bounded(&mut s, max),
            None => Ok((Vec::new(), false)),
        }
    } else {
        File::open(target).and_then(|mut f| read_bounded(&mut f, max))
    };
    let (data, cut) = match read {
        Ok(v) => v,
        Err(e) => {
            let _ = writeln!(io.out, "web: (26) {target}: {e}");
            return 26;
        }
    };
    if o.raw {
        io.out.write_bytes(&data);
        io.out.flush();
        return 0;
    }
    let lower = target.to_ascii_lowercase();
    let content = if [".html", ".htm", ".xhtml"]
        .iter()
        .any(|s| lower.ends_with(s))
    {
        Content::Html
    } else if [".txt", ".json", ".xml", ".md", ".csv"]
        .iter()
        .any(|s| lower.ends_with(s))
    {
        Content::Text
    } else {
        hweb::sniff(&data)
    };
    if content == Content::Refused {
        let _ = writeln!(
            io.out,
            "web: (4) {target}: not text ({}): not shown",
            size(data.len() as u64)
        );
        return 4;
    }
    let mut opts = options(o);
    if let Some(b) = &o.base {
        match hurl::request(b) {
            Ok(u) => opts.base = Some(u),
            Err(e) => {
                let _ = writeln!(io.out, "web: (3) --base: {e}");
                return 3;
            }
        }
    }
    let kind = if content == Content::Html {
        Kind::Html
    } else {
        Kind::Text
    };
    let p = vibe_html::extract(kind, &data, opts, None);
    print_page(&mut io.out, &p, o, target);
    if cut {
        let _ = writeln!(io.out, "[web: the input was cut at {}]", size(max as u64));
    }
    io.out.flush();
    0
}

fn main() -> i32 {
    let mut io = Io::take();
    let args: Vec<&str> = process::args().skip(1).collect();
    let o = match parse(&args) {
        Ok(o) => o,
        Err(e) => {
            if !e.is_empty() {
                let _ = writeln!(io.out, "web: {e}");
            }
            let _ = io.out.write_str(USAGE);
            return 2;
        }
    };
    let Some(target) = o.target.clone() else {
        let _ = io.out.write_str(USAGE);
        return 2;
    };
    if target == "-" || (!target.contains("://") && vibe_rt::fs::exists(&target)) {
        return local(&mut io, &o, &target);
    }
    macro_rules! fail {
        ($code:expr, $msg:expr) => {{
            io.out.flush();
            let _ = writeln!(io.out, "web: ({}) {}", $code, $msg);
            io.out.flush();
            return $code;
        }};
    }
    let url = match hurl::request(&target) {
        Ok(u) => u,
        Err(e) => {
            let (code, msg) = describe(&web::Error::Url(e));
            fail!(code, msg)
        }
    };
    let mut req = Request::new(url);
    req.show = if o.raw { Show::Bytes } else { Show::Text };
    req.options = options(&o);
    req.private = o.private.clone();
    if let Some(t) = o.max_time {
        req.limits.total = t;
    }
    if let Some(t) = o.connect {
        req.limits.connect = t;
    }
    let out = &mut io.out;
    let mut raw_sink = |b: &[u8]| out.write_bytes(b);
    let r = fetch(&req, Some(&mut raw_sink));
    let f: Fetched = match r {
        Ok(f) => f,
        Err(e) => {
            let (code, msg) = describe(&e);
            fail!(code, msg)
        }
    };
    if o.info {
        let _ = writeln!(
            io.out,
            "url: {}\nstatus: {}\ntype: {}\n",
            f.url,
            f.status,
            if f.media.is_empty() {
                "unknown"
            } else {
                &f.media
            }
        );
    }
    let again = format!("{}", f.url);
    match &f.outcome {
        Outcome::Page(p) => print_page(&mut io.out, p, &o, &again),
        Outcome::Bytes => {}
        Outcome::NotShown => {
            let len = f.length.map_or(String::from("size unknown"), size);
            let t = if f.media.is_empty() {
                "binary data"
            } else {
                &f.media
            };
            fail!(
                4,
                format!(
                    "{t} ({len}) is not text: not shown (curl -o FILE {} saves it)",
                    f.url
                )
            )
        }
        Outcome::Redirect(u) => {
            let _ = writeln!(io.out, "web: redirected to {u}");
        }
    }
    if let Some(c) = f.cut {
        let _ = writeln!(io.out, "[web: the body was cut at {}]", size(c));
    }
    if let Some(e) = &f.partial {
        let (code, msg) = describe(e);
        fail!(code, msg)
    }
    io.out.flush();
    if f.status >= 400 {
        let _ = writeln!(io.out, "web: (22) the server answered {}", f.status);
        io.out.flush();
        return 22;
    }
    0
}
