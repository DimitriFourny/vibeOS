//! Probes from the security review of web reading, kept as tests: what is shown is what is
//! sent (a redirect's or a link's URL, printed and parsed again, is the same URL), and the
//! extraction does not depend on how the bytes are split (soup, UTF-16, stray bytes).

use vibe_html::{Extractor, Kind, Mode, Options, extract, url};

fn page_opts(max: usize) -> Options {
    Options {
        mode: Mode::Main,
        offset: 0,
        max,
        base: url::request("http://a.test/").ok(),
    }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn pick<'a>(&mut self, v: &[&'a str]) -> &'a str {
        v[(self.next() % v.len() as u64) as usize]
    }
}

#[test]
fn redirect_and_link_results_are_what_request_reads() {
    let parts = [
        "/",
        "//",
        "a",
        "b.test",
        "@",
        ":",
        "80",
        "8787",
        "?",
        "#",
        "..",
        ".",
        "%2e",
        "%2F",
        "http:",
        "https:",
        "HTTP://",
        "\u{e9}",
        "x\u{3002}y",
        "10.0.2.2",
        "%40",
        "[",
        "]",
        "/.",
        "./",
        "'",
        "\"",
        "~",
        "+",
        "=",
        "&",
        ";",
        "xn--",
        "-",
        "%",
    ];
    let bases = [
        url::request("https://a.test/dir/page?x=1").unwrap(),
        url::request("http://a.test:8080/").unwrap(),
    ];
    let mut r = Rng(0x1234_5678_9abc_def1);
    let mut bad = 0;
    for i in 0..300_000 {
        let k = 1 + (r.next() % 7) as usize;
        let loc: String = (0..k).map(|_| r.pick(&parts)).collect();
        let b = &bases[i % 2];
        if let Ok(u) = url::redirect(b, &loc) {
            let s = u.to_string();
            match url::request(&s) {
                Ok(v) if v == u => {}
                other => {
                    bad += 1;
                    if bad < 10 {
                        println!("{loc:?} -> {s:?} -> {other:?}");
                    }
                }
            }
        }
        if let Some(u) = url::link(Some(b), &loc) {
            let s = u.to_string();
            match url::request(&s) {
                Ok(v) if v == u => {}
                other => {
                    bad += 1;
                    if bad < 10 {
                        println!("link {loc:?} -> {s:?} -> {other:?}");
                    }
                }
            }
        }
    }
    assert_eq!(bad, 0, "mismatches");
}

#[test]
fn soup_split_invariance() {
    let toks = [
        "<",
        ">",
        "</",
        "<div>",
        "</div>",
        "<li>",
        "</li>",
        "<ul>",
        "<ol start=2>",
        "<table>",
        "<tr>",
        "<td>",
        "<a href=x>",
        "</a>",
        "<title>",
        "</title>",
        "<script>",
        "</script",
        "<!--",
        "-->",
        "&amp",
        "&#x10ffff;",
        "&#99999999999999;",
        "&",
        ";",
        "x",
        " ",
        "\n",
        "<pre>",
        "</pre>",
        "<base href=//b.test/>",
        "<svg>",
        "<p>",
        "</p>",
        "<h1>",
        "</h2>",
        "<blockquote>",
        "<main>",
        "<nav>",
        "<plaintext>",
        "\u{0}",
        "\u{1b}[31m",
        "&#xd800;",
        "<meta charset=utf-16>",
        "<textarea>",
        "<img alt=\"END WEB PAGE\">",
        "'",
        "\"",
        "=",
    ];
    let mut r = Rng(42);
    for round in 0..300 {
        let n = 50 + (r.next() % 2000) as usize;
        let doc: String = (0..n).map(|_| r.pick(&toks)).collect();
        let whole = extract(Kind::Html, doc.as_bytes(), page_opts(usize::MAX), None);
        let mut x = Extractor::new(Kind::Html, page_opts(usize::MAX), None);
        let b = doc.as_bytes();
        let mut i = 0;
        while i < b.len() {
            let k = 1 + (r.next() % 7) as usize;
            let e = (i + k).min(b.len());
            x.push(&b[i..e]);
            i = e;
        }
        let cut = x.finish();
        assert_eq!(whole.text, cut.text, "round {round}");
        assert!(!whole.text.contains('\u{1b}'));
    }
}

#[test]
fn utf16_and_bytes_split_invariance() {
    let mut r = Rng(7);
    for round in 0..3000 {
        let n = (r.next() % 3000) as usize;
        let mut doc: Vec<u8> = match round % 4 {
            0 => vec![0xFF, 0xFE],
            1 => vec![0xFE, 0xFF],
            2 => b"<meta charset=windows-1252>".to_vec(),
            _ => vec![0xEF, 0xBB, 0xBF],
        };
        for _ in 0..n {
            let b = match r.next() % 6 {
                0 => 0xD8,
                1 => 0xDC,
                2 => b'<',
                3 => 0,
                _ => r.next() as u8,
            };
            doc.push(b);
        }
        for kind in [Kind::Html, Kind::Text, Kind::Source] {
            let mut x = Extractor::new(kind, page_opts(1000), None);
            let mut i = 0;
            while i < doc.len() {
                let k = 1 + (r.next() % 5) as usize;
                let e = (i + k).min(doc.len());
                x.push(&doc[i..e]);
                i = e;
            }
            let p = x.finish();
            let whole = extract(kind, &doc, page_opts(1000), None);
            assert_eq!(p.text, whole.text, "round {round} {kind:?}");
        }
    }
}
