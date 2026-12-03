//! HTTP client against scripted servers, including hostile ones.

use std::collections::HashMap;

use vibe_http::http::{self, Conn, Connector, Error, Options, Request, Trace};
use vibe_http::url::Url;

/// Serves canned bytes in small, varying pieces (exercises every buffer boundary).
struct Fake {
    data: Vec<u8>,
    pos: usize,
    step: usize,
    sent: Vec<u8>,
}

impl Conn for Fake {
    type Error = &'static str;
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, &'static str> {
        let n = buf.len().min(self.step).min(self.data.len() - self.pos);
        buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        self.step = self.step % 7 + 1 + (self.step * 31) % 4096;
        Ok(n)
    }
    fn write_all(&mut self, d: &[u8]) -> Result<(), &'static str> {
        self.sent.extend_from_slice(d);
        Ok(())
    }
}

#[derive(Default)]
struct Site {
    pages: HashMap<String, Vec<u8>>,
    requests: Vec<String>,
}

impl Connector for Site {
    type Error = &'static str;
    type Conn = Fake;
    fn connect(&mut self, url: &Url) -> Result<Fake, &'static str> {
        self.requests.push(url.to_string());
        let data = self.pages.get(&url.to_string()).cloned().ok_or("refused")?;
        Ok(Fake {
            data,
            pos: 0,
            step: 1,
            sent: Vec::new(),
        })
    }
}

fn get(site: &mut Site, url: &str) -> Result<(u16, Vec<u8>), Error<&'static str>> {
    let req = Request::get(Url::parse(url).unwrap());
    let mut r = http::fetch(site, req, &Options::default(), "test/1", &mut |_| {})?;
    let body = r.read_to_end(1 << 24)?;
    Ok((r.head.status, body))
}

fn page(s: &str) -> Vec<u8> {
    s.as_bytes().to_vec()
}

#[test]
fn content_length_chunked_and_close() {
    let mut s = Site::default();
    s.pages.insert(
        "http://h/a".into(),
        page("HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhelloEXTRA"),
    );
    s.pages.insert(
        "http://h/c".into(),
        page("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5;ext=1\r\nhello\r\n1A\r\nabcdefghijklmnopqrstuvwxyz\r\n0\r\nX-Trailer: 1\r\n\r\n"),
    );
    s.pages.insert(
        "http://h/e".into(),
        page("HTTP/1.0 200 OK\r\n\r\nuntil close"),
    );
    s.pages.insert(
        "http://h/n".into(),
        page("HTTP/1.1 204 No Content\r\nContent-Length: 9\r\n\r\n"),
    );
    s.pages.insert(
        "http://h/i".into(),
        page("HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok"),
    );
    assert_eq!(get(&mut s, "http://h/a").unwrap(), (200, b"hello".to_vec()));
    assert_eq!(
        get(&mut s, "http://h/c").unwrap().1,
        b"helloabcdefghijklmnopqrstuvwxyz".to_vec()
    );
    assert_eq!(
        get(&mut s, "http://h/e").unwrap().1,
        b"until close".to_vec()
    );
    assert_eq!(get(&mut s, "http://h/n").unwrap(), (204, Vec::new()));
    assert_eq!(get(&mut s, "http://h/i").unwrap(), (200, b"ok".to_vec()));
}

#[test]
fn large_body_streams() {
    let body: Vec<u8> = (0..3_000_000u32).map(|i| (i ^ (i >> 7)) as u8).collect();
    let mut p = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
    p.extend_from_slice(&body);
    let mut s = Site::default();
    s.pages.insert("http://h/big".into(), p);
    assert!(get(&mut s, "http://h/big").unwrap().1 == body);
}

#[test]
fn redirects_relative_absolute_loops_and_limits() {
    let mut s = Site::default();
    s.pages.insert(
        "http://h/r1".into(),
        page("HTTP/1.1 301 Moved\r\nLocation: /r2\r\nContent-Length: 0\r\n\r\n"),
    );
    s.pages.insert(
        "http://h/r2".into(),
        page("HTTP/1.1 302 Found\r\nLocation: http://other:8080/dir/x\r\n\r\n"),
    );
    s.pages.insert(
        "http://other:8080/dir/x".into(),
        page("HTTP/1.1 307 T\r\nLocation: ../final?q=1\r\n\r\n"),
    );
    s.pages.insert(
        "http://other:8080/final?q=1".into(),
        page("HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\ndone"),
    );
    assert_eq!(get(&mut s, "http://h/r1").unwrap(), (200, b"done".to_vec()));
    // Loop.
    s.pages.insert(
        "http://h/l1".into(),
        page("HTTP/1.1 302 F\r\nLocation: /l2\r\n\r\n"),
    );
    s.pages.insert(
        "http://h/l2".into(),
        page("HTTP/1.1 302 F\r\nLocation: /l1\r\n\r\n"),
    );
    assert_eq!(get(&mut s, "http://h/l1").unwrap_err(), Error::RedirectLoop);
    // Endless distinct redirects.
    for k in 0..30 {
        s.pages.insert(
            format!("http://h/n{k}"),
            page(&format!("HTTP/1.1 302 F\r\nLocation: /n{}\r\n\r\n", k + 1)),
        );
    }
    assert_eq!(
        get(&mut s, "http://h/n0").unwrap_err(),
        Error::TooManyRedirects
    );
    // Redirects cross schemes: the connector is asked for the https URL.
    s.pages.insert(
        "http://h/tls".into(),
        page("HTTP/1.1 301 M\r\nLocation: https://h/\r\n\r\n"),
    );
    s.pages.insert(
        "https://h/".into(),
        page("HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nsecure"),
    );
    assert_eq!(
        get(&mut s, "http://h/tls").unwrap(),
        (200, b"secure".to_vec())
    );
    // Without following, the 3xx comes back.
    let req = Request::get(Url::parse("http://h/r1").unwrap());
    let o = Options {
        follow_redirects: false,
        ..Options::default()
    };
    let r = http::fetch(&mut s, req, &o, "t", &mut |_| {}).unwrap();
    assert_eq!(r.head.status, 301);
    assert_eq!(r.head.header("location"), Some("/r2"));
}

#[test]
fn post_becomes_get_on_303_and_trace() {
    let mut s = Site::default();
    s.pages.insert(
        "http://h/form".into(),
        page("HTTP/1.1 303 See\r\nLocation: /done\r\n\r\n"),
    );
    s.pages.insert(
        "http://h/done".into(),
        page("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n"),
    );
    let mut req = Request::get(Url::parse("http://h/form").unwrap());
    req.method = "POST".into();
    req.body = b"a=1".to_vec();
    req.headers.push(("X-Test".into(), "yes".into()));
    let mut sent = Vec::new();
    let r = http::fetch(&mut s, req, &Options::default(), "ua/2", &mut |t| {
        if let Trace::RequestSent(b) = t {
            sent.push(String::from_utf8_lossy(b).to_string());
        }
    })
    .unwrap();
    assert_eq!(r.head.status, 200);
    assert!(sent[0].starts_with("POST /form HTTP/1.1\r\nHost: h\r\nUser-Agent: ua/2\r\n"));
    assert!(sent[0].contains("Content-Length: 3\r\n") && sent[0].ends_with("\r\n\r\na=1"));
    assert!(sent[1].starts_with("GET /done HTTP/1.1\r\n") && !sent[1].contains("Content-Length"));
    assert!(sent[1].contains("X-Test: yes\r\n"));
}

/// Follows one redirect from `from` to `to` with every credential header set; returns the
/// second request as sent.
fn redirected_request(from: &str, to: &str, status: u16) -> String {
    let mut s = Site::default();
    s.pages.insert(
        from.into(),
        page(&format!(
            "HTTP/1.1 {status} Moved\r\nLocation: {to}\r\nContent-Length: 0\r\n\r\n"
        )),
    );
    s.pages.insert(
        Url::parse(to).unwrap().to_string(),
        page("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n"),
    );
    let mut req = Request::get(Url::parse(from).unwrap());
    for (n, v) in [
        ("Authorization", "Bearer A"),
        ("proxy-authorization", "Basic P"),
        ("Cookie", "c=1"),
        ("X-API-Key", "sk-fake"),
        ("X-Other", "kept"),
    ] {
        req.headers.push((n.into(), v.into()));
    }
    let mut sent = Vec::new();
    let r = http::fetch(&mut s, req, &Options::default(), "ua", &mut |t| {
        if let Trace::RequestSent(b) = t {
            sent.push(String::from_utf8_lossy(b).to_string());
        }
    })
    .unwrap();
    assert_eq!(r.head.status, 200);
    assert_eq!(sent.len(), 2);
    sent.pop().unwrap()
}

fn has_credentials(req: &str) -> [bool; 4] {
    let l = req.to_ascii_lowercase();
    [
        l.contains("\r\nauthorization: bearer a\r\n"),
        l.contains("\r\nproxy-authorization: basic p\r\n"),
        l.contains("\r\ncookie: c=1\r\n"),
        l.contains("\r\nx-api-key: sk-fake\r\n"),
    ]
}

#[test]
fn credentials_follow_only_to_the_same_origin() {
    let none = [false; 4];
    let all = [true; 4];
    // Same origin (also with the default port spelled out): kept.
    for (from, to) in [
        ("http://h/a", "http://h/b"),
        ("http://h/a", "/b"),
        ("https://h/a", "https://h:443/b"),
        ("http://h:8080/a", "http://h:8080/b"),
    ] {
        let to = Url::parse(from).unwrap().join(to).unwrap().to_string();
        let r = redirected_request(from, &to, 302);
        assert_eq!(has_credentials(&r), all, "{from} -> {to}");
        assert!(r.contains("X-Other: kept\r\n"));
    }
    // Another host, port or scheme (either way): every credential header dropped, the rest
    // kept, whatever the status.
    for (from, to) in [
        ("http://h/a", "http://g/b"),
        ("http://h/a", "http://h:8080/b"),
        ("http://h:8080/a", "http://h/b"),
        ("https://h/a", "http://h/b"),
        ("https://h/a", "https://h:8443/b"),
        ("http://h/a", "https://h/b"),
        ("https://h/a", "https://api.h/b"),
    ] {
        for status in [301, 302, 303, 307, 308] {
            let r = redirected_request(from, to, status);
            assert_eq!(has_credentials(&r), none, "{status} {from} -> {to}");
            assert!(r.contains("X-Other: kept\r\n"), "{status} {from} -> {to}");
        }
    }
    assert!(http::is_credential("X-Api-KEY") && http::is_credential("Proxy-Authorization"));
    assert!(!http::is_credential("x-api-keys") && !http::is_credential("authorization2"));
}

#[test]
fn hostile_responses_are_errors() {
    let cases: &[(&str, &str)] = &[
        (
            "trunc-len",
            "HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nshort",
        ),
        ("bad-len", "HTTP/1.1 200 OK\r\nContent-Length: 12x\r\n\r\n"),
        ("neg-len", "HTTP/1.1 200 OK\r\nContent-Length: -1\r\n\r\n"),
        (
            "huge-len",
            "HTTP/1.1 200 OK\r\nContent-Length: 99999999999999999999999\r\n\r\n",
        ),
        (
            "conflict",
            "HTTP/1.1 200 OK\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\nab",
        ),
        (
            "bad-chunk",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\nab\r\n0\r\n\r\n",
        ),
        (
            "huge-chunk",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffffff\r\nab\r\n",
        ),
        (
            "chunk-overrun",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nabc\r\n0\r\n\r\n",
        ),
        (
            "chunk-trunc",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n10\r\nabc",
        ),
        (
            "no-final-chunk",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n",
        ),
        ("bad-status", "HTTP/1.1 2000 OK\r\n\r\n"),
        ("not-http", "SSH-2.0-OpenSSH\r\n\r\n"),
        ("http2", "HTTP/2 200\r\n\r\n"),
        ("fold", "HTTP/1.1 200 OK\r\nA: b\r\n  c\r\n\r\n"),
        ("no-colon", "HTTP/1.1 200 OK\r\nbroken header\r\n\r\n"),
        ("empty", ""),
        ("head-trunc", "HTTP/1.1 200 OK\r\nContent-"),
    ];
    for (name, body) in cases {
        let mut s = Site::default();
        s.pages.insert(format!("http://h/{name}"), page(body));
        let r = get(&mut s, &format!("http://h/{name}"));
        assert!(r.is_err(), "{name}: accepted {r:?}");
    }
    // Oversized head, too many headers, an endless line.
    let mut big = String::from("HTTP/1.1 200 OK\r\n");
    for i in 0..5000 {
        big.push_str(&format!("X-H{i}: {}\r\n", "v".repeat(20)));
    }
    big.push_str("\r\n");
    let many = {
        let mut m = String::from("HTTP/1.1 200 OK\r\n");
        for i in 0..200 {
            m.push_str(&format!("H{i}: x\r\n"));
        }
        m + "\r\n"
    };
    let line = format!("HTTP/1.1 200 OK\r\nX: {}\r\n\r\n", "a".repeat(100_000));
    for (n, p) in [("big", big), ("many", many), ("line", line)] {
        let mut s = Site::default();
        s.pages.insert(format!("http://h/{n}"), p.into_bytes());
        assert!(
            get(&mut s, &format!("http://h/{n}")).is_err(),
            "{n} accepted"
        );
    }
}

#[test]
fn fuzz_responses_never_panic() {
    let seeds = [
        "HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello",
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
        "HTTP/1.1 302 F\r\nLocation: /x\r\n\r\n",
    ];
    let mut x: u64 = 0x1234_5678;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    for _ in 0..20_000 {
        let mut p = seeds[(next() % 3) as usize].as_bytes().to_vec();
        for _ in 0..(next() % 5) {
            let i = (next() as usize) % p.len();
            match next() % 3 {
                0 => p[i] = next() as u8,
                1 => {
                    p.truncate(i);
                    if p.is_empty() {
                        break;
                    }
                }
                _ => p.insert(i, next() as u8),
            }
        }
        let mut s = Site::default();
        s.pages.insert("http://h/f".into(), p);
        s.pages
            .insert("http://h/x".into(), page("HTTP/1.1 200 OK\r\n\r\n"));
        let _ = get(&mut s, "http://h/f");
    }
}

#[test]
fn request_header_injection_is_refused() {
    let mut req = Request::get(Url::parse("http://h/").unwrap());
    req.headers.push(("X".into(), "a\r\nEvil: 1".into()));
    assert!(req.encode("ua").is_err());
    let mut req = Request::get(Url::parse("http://h/").unwrap());
    req.method = "GET /x HTTP/1.1\r\n".into();
    assert!(req.encode("ua").is_err());
}

/// Delivers `data` in the pieces `cuts` makes, one piece per read (never more).
struct Pieces {
    data: Vec<u8>,
    cuts: Vec<usize>,
    pos: usize,
}

impl Conn for Pieces {
    type Error = &'static str;
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, &'static str> {
        let end = self
            .cuts
            .iter()
            .copied()
            .find(|&c| c > self.pos)
            .unwrap_or(self.data.len())
            .min(self.data.len());
        let n = buf.len().min(end - self.pos);
        buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
    fn write_all(&mut self, _: &[u8]) -> Result<(), &'static str> {
        Ok(())
    }
}

struct Once(Option<Pieces>);

impl Connector for Once {
    type Error = &'static str;
    type Conn = Pieces;
    fn connect(&mut self, _: &Url) -> Result<Pieces, &'static str> {
        self.0.take().ok_or("refused")
    }
}

fn pull(wire: &[u8], cuts: Vec<usize>) -> Result<(u16, Vec<u8>), Error<&'static str>> {
    let mut c = Once(Some(Pieces {
        data: wire.to_vec(),
        cuts,
        pos: 0,
    }));
    let req = Request::get(Url::parse("http://a.test/").unwrap());
    let mut r = http::fetch(&mut c, req, &Options::default(), "test/1", &mut |_| {})?;
    // Small reads too, so the body is taken across the pieces in every way.
    let mut body = Vec::new();
    let mut b = [0u8; 3];
    loop {
        let n = r.read(&mut b)?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&b[..n]);
    }
    Ok((r.head.status, body))
}

/// The CR and the LF that end a line (after a chunk's data above all) may come in separate
/// reads: a chunked body split at every byte position, and in 1-byte reads.
#[test]
fn chunked_body_split_anywhere() {
    let ext = "e".repeat(1022 - 1);
    let wire = format!(
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3;x=y\r\nabc\r\n1\r\nd\r\n2;{ext}\r\nef\r\n0\r\nX-T: 1\r\n\r\n"
    );
    let wire = wire.as_bytes();
    let want = Ok((200, b"abcdef".to_vec()));
    for i in 0..=wire.len() {
        assert_eq!(pull(wire, vec![i]), want, "split at {i}");
    }
    assert_eq!(pull(wire, (1..wire.len()).collect()), want, "1-byte reads");
    // Bare LF endings too.
    let lf = b"HTTP/1.1 200 OK\nTransfer-Encoding: chunked\n\n2\nhi\n0\n\n";
    assert_eq!(pull(lf, (1..lf.len()).collect()), Ok((200, b"hi".to_vec())));
    // A CR alone is not a line end: data longer than its chunk is still refused.
    let long = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\nab\r\n0\r\n\r\n";
    for i in 0..=long.len() {
        assert!(pull(long, vec![i]).is_err(), "split at {i}");
    }
}
