use vibe_http::dns::{self, DnsError, Record, Resolution};
use vibe_http::url::{Scheme, Url, UrlError};

#[test]
fn url_parsing() {
    let u = Url::parse("http://Example.COM:8080/a/b?c=d#frag").unwrap();
    assert_eq!(
        (u.scheme, u.host.as_str(), u.port, u.path.as_str()),
        (Scheme::Http, "example.com", 8080, "/a/b?c=d")
    );
    assert_eq!(u.to_string(), "http://example.com:8080/a/b?c=d");
    let u = Url::parse("10.0.2.2").unwrap();
    assert_eq!(
        (u.host.as_str(), u.port, u.path.as_str()),
        ("10.0.2.2", 80, "/")
    );
    assert_eq!(Url::parse("https://x/").unwrap().port, 443);
    assert_eq!(Url::parse("http://user:pw@h/").unwrap().host, "h");
    assert_eq!(Url::parse("http://h?q").unwrap().path, "/?q");
    assert_eq!(
        Url::parse("ftp://h/").unwrap_err(),
        UrlError::UnsupportedScheme
    );
    assert_eq!(Url::parse("http://h:0/").unwrap_err(), UrlError::BadPort);
    assert_eq!(
        Url::parse("http://h:65536/").unwrap_err(),
        UrlError::BadPort
    );
    assert_eq!(Url::parse("http://h:8x/").unwrap_err(), UrlError::BadPort);
    assert_eq!(Url::parse("http://[::1]/").unwrap_err(), UrlError::Ipv6);
    assert_eq!(Url::parse("http:///x").unwrap_err(), UrlError::BadHost);
    assert_eq!(Url::parse("http://a..b/").unwrap_err(), UrlError::BadHost);
    assert_eq!(Url::parse("").unwrap_err(), UrlError::Empty);
    assert_eq!(
        Url::parse(&"a".repeat(10_000)).unwrap_err(),
        UrlError::TooLong
    );
    assert_eq!(
        Url::parse("http://h/dir/file.tar.gz?x=1")
            .unwrap()
            .file_name(),
        Some("file.tar.gz")
    );
    assert_eq!(Url::parse("http://h/dir/").unwrap().file_name(), None);
    let b = Url::parse("http://h/a/b/c").unwrap();
    assert_eq!(b.join("d").unwrap().path, "/a/b/d");
    assert_eq!(b.join("../d").unwrap().path, "/a/d");
    assert_eq!(b.join("../../../../d").unwrap().path, "/d");
    assert_eq!(b.join("/x?y").unwrap().path, "/x?y");
    assert_eq!(b.join("?q").unwrap().path, "/a/b/c?q");
    assert_eq!(b.join("//other/p").unwrap().to_string(), "http://other/p");
    assert_eq!(b.join("http://z:81/").unwrap().to_string(), "http://z:81/");
}

#[test]
fn dns_roundtrip_with_cname_chain() {
    let q = dns::build_query(0x1234, "www.Example.test", dns::TYPE_A).unwrap();
    let (id, name, ty) = dns::parse_query(&q).unwrap();
    assert_eq!(
        (id, name.as_str(), ty),
        (0x1234, "www.example.test", dns::TYPE_A)
    );
    let recs = [
        Record::Cname {
            name: "www.example.test".into(),
            target: "edge.cdn.test".into(),
        },
        Record::Cname {
            name: "edge.cdn.test".into(),
            target: "a.cdn.test".into(),
        },
        Record::A {
            name: "a.cdn.test".into(),
            addr: [10, 0, 2, 2],
            ttl: 30,
        },
        Record::A {
            name: "a.cdn.test".into(),
            addr: [10, 0, 2, 3],
            ttl: 30,
        },
    ];
    let a = dns::build_response(&q, &recs, false).unwrap();
    let r = dns::parse_response(&a, 0x1234, "www.example.test", dns::TYPE_A).unwrap();
    assert_eq!(
        r.resolve("www.example.test").unwrap(),
        Resolution::Addrs(vec![[10, 0, 2, 2], [10, 0, 2, 3]])
    );
    // A dangling CNAME asks for another query.
    let a = dns::build_response(&q, &recs[..1], false).unwrap();
    let r = dns::parse_response(&a, 0x1234, "www.example.test", dns::TYPE_A).unwrap();
    assert_eq!(
        r.resolve("www.example.test").unwrap(),
        Resolution::QueryAgain("edge.cdn.test".into())
    );
    // A loop.
    let lp = [
        Record::Cname {
            name: "www.example.test".into(),
            target: "b.test".into(),
        },
        Record::Cname {
            name: "b.test".into(),
            target: "www.example.test".into(),
        },
    ];
    let a = dns::build_response(&q, &lp, false).unwrap();
    let r = dns::parse_response(&a, 0x1234, "www.example.test", dns::TYPE_A).unwrap();
    assert_eq!(r.resolve("www.example.test"), Err(DnsError::CnameLoop));
    // NXDOMAIN, wrong id, wrong question.
    let a = dns::build_response(&q, &[], true).unwrap();
    assert_eq!(
        dns::parse_response(&a, 0x1234, "www.example.test", dns::TYPE_A),
        Err(DnsError::NoSuchName)
    );
    assert_eq!(
        dns::parse_response(&a, 0x1235, "www.example.test", dns::TYPE_A),
        Err(DnsError::Mismatch)
    );
    assert_eq!(
        dns::parse_response(&a, 0x1234, "other.test", dns::TYPE_A),
        Err(DnsError::Mismatch)
    );
    // Empty answer: no address.
    let a = dns::build_response(&q, &[], false).unwrap();
    let r = dns::parse_response(&a, 0x1234, "www.example.test", dns::TYPE_A).unwrap();
    assert_eq!(r.resolve("www.example.test"), Err(DnsError::NoAddress));
}

#[test]
fn dns_bad_names_and_hostile_messages() {
    assert_eq!(dns::build_query(1, "", 1), Err(DnsError::BadName));
    assert_eq!(dns::build_query(1, "a..b", 1), Err(DnsError::BadName));
    assert_eq!(
        dns::build_query(1, &"a".repeat(64), 1),
        Err(DnsError::BadName)
    );
    assert_eq!(dns::build_query(1, "a b", 1), Err(DnsError::BadName));
    let q = dns::build_query(7, "x.test", dns::TYPE_A).unwrap();
    // Pointer loop in an answer name.
    let mut a = dns::build_response(
        &q,
        &[Record::A {
            name: "x.test".into(),
            addr: [1, 2, 3, 4],
            ttl: 1,
        }],
        false,
    )
    .unwrap();
    let ans = 12 + 8 + 4; // header + qname "x.test" (1+1+1+4+1=8) + type/class
    a[ans] = 0xc0;
    a[ans + 1] = ans as u8; // points at itself: forward/self pointers are refused
    assert_eq!(
        dns::parse_response(&a, 7, "x.test", dns::TYPE_A),
        Err(DnsError::Malformed)
    );
    // Truncated everywhere: never panics, never succeeds with garbage.
    let good = dns::build_response(
        &q,
        &[Record::A {
            name: "x.test".into(),
            addr: [1, 2, 3, 4],
            ttl: 1,
        }],
        false,
    )
    .unwrap();
    for n in 0..good.len() {
        let _ = dns::parse_response(&good[..n], 7, "x.test", dns::TYPE_A);
    }
    // Random bytes and mutations.
    let mut x: u64 = 99;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    for _ in 0..50_000 {
        let mut m = good.clone();
        for _ in 0..(1 + next() % 4) {
            let i = (next() as usize) % m.len();
            m[i] = next() as u8;
        }
        if let Ok(r) = dns::parse_response(&m, 7, "x.test", dns::TYPE_A) {
            let _ = r.resolve("x.test");
        }
        let len = (next() % 600) as usize;
        let junk: Vec<u8> = (0..len).map(|_| next() as u8).collect();
        let _ = dns::parse_response(&junk, 7, "x.test", dns::TYPE_A);
        let _ = dns::parse_query(&junk);
    }
}

#[test]
fn hosts_file() {
    let h = "# comment\n127.0.0.1 localhost loopback\n::1 localhost\n10.0.2.2 host.test # gw\nbad line\n";
    assert_eq!(dns::hosts_lookup(h, "localhost"), Some([127, 0, 0, 1]));
    assert_eq!(dns::hosts_lookup(h, "LOOPBACK"), Some([127, 0, 0, 1]));
    assert_eq!(dns::hosts_lookup(h, "host.test"), Some([10, 0, 2, 2]));
    assert_eq!(dns::hosts_lookup(h, "gw"), None);
    assert_eq!(dns::parse_ipv4("1.2.3.4"), Some([1, 2, 3, 4]));
    assert_eq!(dns::parse_ipv4("1.2.3.256"), None);
    assert_eq!(dns::parse_ipv4("1.2.3"), None);
    assert_eq!(dns::parse_ipv4("1.2.3.4.5"), None);
}
