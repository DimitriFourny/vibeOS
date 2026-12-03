//! The fetch path over a scripted network: the address rules on every redirect hop, the
//! same-origin rule, cancellation, the time budget and gzip bodies. Nothing here makes a
//! syscall (`vibe_rt` is only linked for its types and pure parts).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use vibe_flate::Level;
use vibe_flate::gzip;
use vibe_html::url;
use vibe_rt::net::{HttpNetError, Ipv4Addr};
use vibe_rt::time::{Duration, Instant};
use web::{Error, Follow, Net, NetError, Outcome, Private, Request, Show, dns_budget};

const SEC: u64 = 1_000_000_000;

#[derive(Default)]
struct Log {
    resolved: Vec<String>,
    connected: Vec<(Ipv4Addr, u16)>,
    requests: Vec<String>,
    resolve_deadlines: Vec<Instant>,
}

/// Hosts, answers by URL, a clock, and what was done.
struct Fake {
    hosts: HashMap<&'static str, Vec<Ipv4Addr>>,
    answers: HashMap<String, Vec<u8>>,
    own: Vec<Ipv4Addr>,
    clock: Rc<Cell<u64>>,
    log: Rc<RefCell<Log>>,
    /// Time a resolution takes.
    resolve_takes: u64,
    /// Set when a host is resolved (the cancel flag, say).
    on_resolve: Option<Arc<AtomicBool>>,
    /// Set when a connection is made (before anything is sent on it).
    on_connect: Option<Arc<AtomicBool>>,
    /// Set after the answer to this URL has been read whole.
    on_answer: Option<(String, Arc<AtomicBool>)>,
}

struct FakeConn {
    answer: Vec<u8>,
    at: usize,
    log: Rc<RefCell<Log>>,
    then: Option<Arc<AtomicBool>>,
}

impl vibe_http::http::Conn for FakeConn {
    type Error = NetError;
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, NetError> {
        let n = (self.answer.len() - self.at).min(buf.len()).min(1000);
        buf[..n].copy_from_slice(&self.answer[self.at..self.at + n]);
        self.at += n;
        if self.at == self.answer.len()
            && let Some(f) = &self.then
        {
            f.store(true, Ordering::Relaxed);
        }
        Ok(n)
    }
    fn write_all(&mut self, data: &[u8]) -> Result<(), NetError> {
        let mut l = self.log.borrow_mut();
        l.requests.push(String::from_utf8_lossy(data).into_owned());
        Ok(())
    }
}

impl Net for Fake {
    type Conn = FakeConn;
    fn now(&self) -> Instant {
        Instant::from_nanos(self.clock.get())
    }
    fn resolve(&mut self, host: &str, deadline: Instant) -> Result<Vec<Ipv4Addr>, NetError> {
        let mut l = self.log.borrow_mut();
        l.resolved.push(host.to_string());
        l.resolve_deadlines.push(deadline);
        self.clock.set(self.clock.get() + self.resolve_takes);
        if let Some(f) = &self.on_resolve {
            f.store(true, Ordering::Relaxed);
        }
        if let Some(a) = Ipv4Addr::parse(host) {
            return Ok(vec![a]);
        }
        self.hosts
            .get(host)
            .cloned()
            .ok_or(NetError::Http(HttpNetError::Resolve(
                vibe_rt::Error::NOT_FOUND,
            )))
    }
    fn connect(
        &mut self,
        u: &url::Url,
        addr: Ipv4Addr,
        _by: Instant,
        _deadline: Instant,
    ) -> Result<FakeConn, NetError> {
        self.log.borrow_mut().connected.push((addr, u.port));
        if let Some(f) = &self.on_connect {
            f.store(true, Ordering::Relaxed);
        }
        let key = u.to_string();
        let answer = self
            .answers
            .get(&key)
            .cloned()
            .unwrap_or_else(|| panic!("no answer for {key}"));
        let then = match &self.on_answer {
            Some((k, f)) if *k == key => Some(f.clone()),
            _ => None,
        };
        Ok(FakeConn {
            answer,
            at: 0,
            log: self.log.clone(),
            then,
        })
    }
    fn is_own(&self, a: Ipv4Addr) -> bool {
        self.own.contains(&a)
    }
}

const PUBLIC: Ipv4Addr = Ipv4Addr([93, 184, 216, 34]);
const PUBLIC2: Ipv4Addr = Ipv4Addr([93, 184, 216, 35]);
const OWN: Ipv4Addr = Ipv4Addr([81, 2, 3, 4]);

fn fake() -> Fake {
    let mut hosts = HashMap::new();
    hosts.insert("a.test", vec![PUBLIC]);
    hosts.insert("b.test", vec![PUBLIC2]);
    hosts.insert("loop.test", vec![Ipv4Addr([127, 0, 0, 1])]);
    hosts.insert("lan.test", vec![Ipv4Addr([10, 0, 2, 2])]);
    hosts.insert("me.test", vec![OWN]);
    hosts.insert("mixed.test", vec![Ipv4Addr([127, 0, 0, 1]), PUBLIC2]);
    Fake {
        hosts,
        answers: HashMap::new(),
        own: vec![OWN],
        clock: Rc::new(Cell::new(1000 * SEC)),
        log: Rc::new(RefCell::new(Log::default())),
        resolve_takes: 0,
        on_resolve: None,
        on_connect: None,
        on_answer: None,
    }
}

fn redirect(to: &str) -> Vec<u8> {
    format!("HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\n\r\n").into_bytes()
}

fn page(headers: &str, body: &[u8]) -> Vec<u8> {
    let mut v = format!(
        "HTTP/1.1 200 OK\r\n{headers}Content-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    v.extend_from_slice(body);
    v
}

fn html(body: &str) -> Vec<u8> {
    page(
        "Content-Type: text/html; charset=utf-8\r\n",
        body.as_bytes(),
    )
}

fn gz_page(enc: &str, gz: &[u8]) -> Vec<u8> {
    page(
        &format!("Content-Type: text/plain; charset=utf-8\r\nContent-Encoding: {enc}\r\n"),
        gz,
    )
}

fn req(u: &str) -> Request {
    Request::new(url::request(u).unwrap())
}

fn text(f: &web::Fetched) -> &str {
    match &f.outcome {
        Outcome::Page(p) => &p.text,
        o => panic!("not a page: {o:?}"),
    }
}

#[test]
fn every_redirect_hop_is_checked() {
    for (to, addr, why) in [
        ("http://loop.test/", [127, 0, 0, 1], "loopback"),
        ("http://lan.test:8787/", [10, 0, 2, 2], "private"),
        ("http://127.0.0.1/", [127, 0, 0, 1], "loopback"),
        ("http://me.test/", [81, 2, 3, 4], "this machine's own"),
    ] {
        let mut n = fake();
        n.answers
            .insert("http://a.test/".into(), redirect("http://b.test/x"));
        n.answers.insert("http://b.test/x".into(), redirect(to));
        let log = n.log.clone();
        let e = web::fetch_with(&req("http://a.test/"), &mut n, None).unwrap_err();
        assert_eq!(web::describe(&e).0, 9);
        match e {
            Error::Refused {
                addr: a, why: w, ..
            } => {
                assert_eq!(a, Ipv4Addr(addr), "{to}");
                assert!(w.contains(why), "{to}: {w}");
            }
            e => panic!("{to}: {e:?}"),
        }
        let l = log.borrow();
        // Both public hops connected; the refused one never.
        assert_eq!(l.connected, vec![(PUBLIC, 80), (PUBLIC2, 80)], "{to}");
        assert_eq!(l.resolved.len(), 3, "{to}");
    }
}

#[test]
fn a_refused_address_among_others_is_skipped() {
    let mut n = fake();
    n.answers
        .insert("http://mixed.test/".into(), html("<p>ok</p>"));
    let log = n.log.clone();
    let f = web::fetch_with(&req("http://mixed.test/"), &mut n, None).unwrap();
    assert_eq!(text(&f), "ok");
    assert_eq!(log.borrow().connected, vec![(PUBLIC2, 80)]);
}

#[test]
fn private_allowed_still_refuses_denied_and_says_little() {
    let mut n = fake();
    n.answers
        .insert("http://lan.test:8000/".into(), html("<p>lan</p>"));
    let mut r = req("http://lan.test:8787/");
    r.private = Private::All;
    r.deny = vec![(Ipv4Addr([10, 0, 2, 2]), 8787)];
    let e = web::fetch_with(&r, &mut n, None).unwrap_err();
    let (code, msg) = web::describe(&e);
    assert_eq!(code, 9);
    assert_eq!(
        msg,
        "refused: lan.test is 10.0.2.2: this address is not allowed"
    );
    assert!(n.log.borrow().connected.is_empty());
    // Another port of the same address is not denied.
    let r = Request {
        url: url::request("http://lan.test:8000/").unwrap(),
        ..r
    };
    let f = web::fetch_with(&r, &mut n, None).unwrap();
    assert_eq!(text(&f), "lan");
    // The machine's own address is a local one like the others: allowed with them.
    let mut r = req("http://me.test/");
    r.private = Private::All;
    n.answers
        .insert("http://me.test/".into(), html("<p>me</p>"));
    assert_eq!(text(&web::fetch_with(&r, &mut n, None).unwrap()), "me");
}

#[test]
fn same_origin_follows_only_the_same_scheme_host_and_port() {
    for (to, followed) in [
        ("/next", true),
        ("http://a.test:80/next", true),
        ("http://a.test:8080/next", false),
        ("https://a.test/next", false),
        ("http://b.test/next", false),
    ] {
        let mut n = fake();
        n.answers.insert("http://a.test/".into(), redirect(to));
        n.answers
            .insert("http://a.test/next".into(), html("<p>next</p>"));
        let mut r = req("http://a.test/");
        r.follow = Follow::SameOrigin;
        let f = web::fetch_with(&r, &mut n, None).unwrap();
        match (&f.outcome, followed) {
            (Outcome::Page(p), true) => assert_eq!(p.text, "next"),
            (Outcome::Redirect(u), false) => {
                assert_eq!(
                    u.to_string(),
                    url::redirect(&r.url, to).unwrap().to_string()
                )
            }
            (o, _) => panic!("{to}: {o:?}"),
        }
        assert_eq!(
            n.log.borrow().connected.len(),
            1 + followed as usize,
            "{to}"
        );
    }
}

#[test]
fn cancel_stops_before_resolving_connecting_and_at_each_hop() {
    // Set before the start: nothing resolved.
    let mut n = fake();
    let c = Arc::new(AtomicBool::new(true));
    let mut r = req("http://a.test/");
    r.cancel = Some(c.clone());
    assert_eq!(
        web::fetch_with(&r, &mut n, None).unwrap_err(),
        Error::Cancelled
    );
    assert!(n.log.borrow().resolved.is_empty());

    // Set while resolving: never connected.
    let mut n = fake();
    c.store(false, Ordering::Relaxed);
    n.on_resolve = Some(c.clone());
    assert_eq!(
        web::fetch_with(&r, &mut n, None).unwrap_err(),
        Error::Cancelled
    );
    assert_eq!(n.log.borrow().resolved.len(), 1);
    assert!(n.log.borrow().connected.is_empty());

    // Set while connecting: nothing is sent on the connection.
    let mut n = fake();
    c.store(false, Ordering::Relaxed);
    n.answers.insert("http://a.test/".into(), html("<p>a</p>"));
    n.on_connect = Some(c.clone());
    assert_eq!(
        web::fetch_with(&r, &mut n, None).unwrap_err(),
        Error::Cancelled
    );
    assert_eq!(n.log.borrow().connected.len(), 1);
    assert!(n.log.borrow().requests.is_empty());

    // Set while the redirect is read: the next hop is not resolved.
    let mut n = fake();
    c.store(false, Ordering::Relaxed);
    n.answers
        .insert("http://a.test/".into(), redirect("http://b.test/"));
    n.on_answer = Some(("http://a.test/".into(), c.clone()));
    assert_eq!(
        web::fetch_with(&r, &mut n, None).unwrap_err(),
        Error::Cancelled
    );
    assert_eq!(n.log.borrow().resolved, vec!["a.test".to_string()]);
}

#[test]
fn resolution_is_bounded_by_the_time_left() {
    let mut n = fake();
    n.answers
        .insert("http://a.test/".into(), redirect("http://b.test/"));
    n.answers.insert("http://b.test/".into(), html("<p>b</p>"));
    let start = n.clock.get();
    n.resolve_takes = 20 * SEC;
    let r = req("http://a.test/");
    let e = web::fetch_with(&r, &mut n, None).unwrap_err();
    assert_eq!(web::describe(&e).0, 28, "{e:?}");
    let l = n.log.borrow();
    let total = Instant::from_nanos(start) + r.limits.total;
    // Every resolution was given the overall deadline, not more.
    assert!(l.resolve_deadlines.iter().all(|d| *d == total));
    // The second hop's resolution ran past the deadline: no connection after it.
    assert_eq!(l.connected, vec![(PUBLIC, 80)]);

    // A resolution that ends past the deadline is not followed by a connection.
    let mut n = fake();
    n.resolve_takes = 31 * SEC;
    n.answers.insert("http://a.test/".into(), html("<p>a</p>"));
    let e = web::fetch_with(&r, &mut n, None).unwrap_err();
    assert_eq!(web::describe(&e).0, 28);
    assert!(n.log.borrow().connected.is_empty());
}

#[test]
fn dns_budget_fits_the_worst_case_in_the_time_left() {
    let hops = vibe_http::dns::MAX_CNAME_HOPS as u32 + 1;
    for left_ms in [
        0u64, 10, 100, 199, 500, 1000, 2000, 5000, 9000, 20_000, 30_000, 120_000,
    ] {
        for servers in 0..5usize {
            let left = Duration::from_millis(left_ms);
            match dns_budget(left, servers) {
                Some((t, rounds)) => {
                    assert!((1..=3).contains(&rounds));
                    let worst = t * hops * servers.max(1) as u32 * ((1 << rounds) - 1);
                    assert!(worst <= left, "{left_ms} ms, {servers}: {t:?} x {rounds}");
                    assert!(t <= Duration::from_secs(1));
                    assert!(t >= Duration::from_millis(20));
                }
                None => assert!(left_ms < 20 * hops as u64 * servers.max(1) as u64),
            }
        }
    }
    // The whole budget with one server: three rounds, as the resolver's defaults.
    assert_eq!(
        dns_budget(Duration::from_secs(30), 1),
        Some((Duration::from_secs(30) / 9 / 7, 3))
    );
    assert_eq!(dns_budget(Duration::from_millis(5), 1), None);
}

#[test]
fn the_request_asks_for_gzip() {
    let mut n = fake();
    n.answers.insert("http://a.test/".into(), html("<p>x</p>"));
    web::fetch_with(&req("http://a.test/"), &mut n, None).unwrap();
    let l = n.log.borrow();
    assert!(
        l.requests[0].contains("\r\nAccept-Encoding: gzip\r\n"),
        "{}",
        l.requests[0]
    );
}

fn words(n: usize) -> String {
    (0..n).map(|i| format!("word{i} ")).collect()
}

#[test]
fn gzip_bodies_are_decoded() {
    let body = words(20_000);
    let gz = gzip::compress(body.as_bytes(), Level::DEFAULT);
    assert!(gz.len() < body.len() / 2);
    for enc in ["gzip", "x-gzip", "GZIP"] {
        let mut n = fake();
        n.answers.insert("http://a.test/".into(), gz_page(enc, &gz));
        let mut r = req("http://a.test/");
        r.options.max = usize::MAX;
        let f = web::fetch_with(&r, &mut n, None).unwrap();
        assert_eq!(text(&f).trim_end(), body.trim_end(), "{enc}");
        assert_eq!(f.partial, None);
        assert_eq!(f.cut, None);
        // Bytes mode: the decoded bytes, exactly.
        let mut r = req("http://a.test/");
        r.show = Show::Bytes;
        let mut out = Vec::new();
        let mut sink = |b: &[u8]| out.extend_from_slice(b);
        let f = web::fetch_with(&r, &mut n, Some(&mut sink)).unwrap();
        assert!(f.partial.is_none() && f.cut.is_none());
        assert_eq!(out, body.as_bytes());
    }
    // Two members are one body.
    let mut two = gzip::compress(b"<p>one ", Level::FAST);
    two.extend_from_slice(&gzip::compress(b"two</p>", Level::FAST));
    let mut n = fake();
    n.answers.insert(
        "http://a.test/".into(),
        page(
            "Content-Type: text/html\r\nContent-Encoding: gzip\r\n",
            &two,
        ),
    );
    let f = web::fetch_with(&req("http://a.test/"), &mut n, None).unwrap();
    assert_eq!(text(&f), "one two");
}

#[test]
fn a_damaged_gzip_body_is_an_error_never_a_short_page() {
    let body = words(20_000);
    let gz = gzip::compress(body.as_bytes(), Level::DEFAULT);
    let corrupt = {
        let mut g = gz.clone();
        let n = g.len();
        g[n - 6] ^= 0x55; // the CRC-32
        g
    };
    let flipped = {
        let mut g = gz.clone();
        g[gz.len() / 2] ^= 0xff;
        g
    };
    let cases: [(&str, Vec<u8>); 6] = [
        ("truncated", gz[..gz.len() * 2 / 3].to_vec()),
        ("no trailer", gz[..gz.len() - 4].to_vec()),
        ("bad crc", corrupt),
        ("flipped", flipped),
        ("trailing", [gz.clone(), b"junk".to_vec()].concat()),
        ("not gzip", body.as_bytes()[..5000].to_vec()),
    ];
    for (what, data) in cases {
        let mut n = fake();
        n.answers
            .insert("http://a.test/".into(), gz_page("gzip", &data));
        let mut r = req("http://a.test/");
        r.options.max = usize::MAX;
        let e = match web::fetch_with(&r, &mut n, None) {
            Ok(f) => {
                assert!(f.cut.is_none(), "{what}");
                f.partial.unwrap_or_else(|| panic!("{what}: no error"))
            }
            Err(e) => e,
        };
        assert!(matches!(e, Error::Gzip(_)), "{what}: {e:?}");
        let (code, msg) = web::describe(&e);
        assert_eq!(code, 61, "{what}");
        assert!(msg.starts_with("the gzip body is damaged"), "{what}: {msg}");
    }
    // Not gzip at all: nothing is shown.
    let mut n = fake();
    n.answers
        .insert("http://a.test/".into(), gz_page("gzip", b"<p>plain</p>"));
    assert!(matches!(
        web::fetch_with(&req("http://a.test/"), &mut n, None),
        Err(Error::Gzip(_))
    ));
    // An empty body is empty.
    let mut n = fake();
    n.answers
        .insert("http://a.test/".into(), gz_page("gzip", b""));
    let f = web::fetch_with(&req("http://a.test/"), &mut n, None).unwrap();
    assert!(f.partial.is_none());
}

#[test]
fn other_encodings_are_refused() {
    for enc in ["br", "deflate", "gzip, br", "compress"] {
        let mut n = fake();
        n.answers
            .insert("http://a.test/".into(), gz_page(enc, b"xx"));
        let e = web::fetch_with(&req("http://a.test/"), &mut n, None).unwrap_err();
        assert!(matches!(e, Error::Compressed(_)), "{enc}");
        assert_eq!(web::describe(&e).0, 61);
        assert_eq!(
            web::describe_fixed(&e).1,
            "the server sent content in an encoding other than gzip"
        );
    }
}

#[test]
fn the_limit_bounds_decoded_and_received_bytes() {
    // An expanding body: 64 members of 1 MiB of zeros, about 64 KiB on the wire.
    let member = gzip::compress(&vec![b'a'; 1 << 20], Level::BEST);
    let bomb: Vec<u8> = member
        .iter()
        .copied()
        .cycle()
        .take(member.len() * 64)
        .collect();
    assert!(bomb.len() < 256 << 10, "{}", bomb.len());
    let mut n = fake();
    n.answers
        .insert("http://a.test/".into(), gz_page("gzip", &bomb));
    let mut r = req("http://a.test/");
    r.show = Show::Bytes;
    let mut got = 0usize;
    let mut sink = |b: &[u8]| got += b.len();
    let f = web::fetch_with(&r, &mut n, Some(&mut sink)).unwrap();
    assert_eq!(f.cut, Some(4 << 20));
    assert_eq!(got, 4 << 20);
    assert!(f.partial.is_none());

    // Incompressible data in stored blocks: the wire bytes reach the limit first.
    let mut data = vec![0u8; 300_000];
    let mut x = 0x1234_5678u32;
    for b in &mut data {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        *b = x as u8;
    }
    let stored = gzip::compress(&data, Level::NONE);
    assert!(stored.len() > data.len());
    let mut n = fake();
    n.answers.insert(
        "http://a.test/".into(),
        page(
            "Content-Type: text/plain\r\nContent-Encoding: gzip\r\n",
            &stored,
        ),
    );
    let mut r = req("http://a.test/");
    r.show = Show::Bytes;
    r.limits.body = 100_000;
    let mut got = Vec::new();
    let mut sink = |b: &[u8]| got.extend_from_slice(b);
    let f = web::fetch_with(&r, &mut n, Some(&mut sink)).unwrap();
    let cut = f.cut.expect("cut");
    assert!(cut <= 100_000);
    assert_eq!(&got[..], &data[..got.len()]);
}
