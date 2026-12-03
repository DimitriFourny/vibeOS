//! URLs as a web reader requests and shows them.
//!
//! * [`request`]: a URL a person or a model asked for, checked strictly: `http://` or
//!   `https://` only, no user name or password (`user@host`), no whitespace, control
//!   characters or backslashes anywhere, no IPv6 literal; the host in its ASCII form
//!   (international names in Punycode, `xn--...`, so look-alike letters cannot hide the real
//!   host); the path and query percent-encoded where a browser would encode them and dot
//!   segments removed; the fragment dropped (it is never sent). Its `Display` is exactly what
//!   is requested: what an approval shows is what goes on the wire.
//! * [`redirect`]: a `Location` header resolved against the URL that answered it, with the
//!   same checks (a redirect cannot smuggle a user name or whitespace in).
//! * [`link`]: an `href` of a page resolved the way browsers parse it (surrounding spaces and
//!   inner tabs/line breaks removed, spaces encoded, `\` read as `/`); links to other schemes
//!   (`mailto:`, `javascript:`...) and to the page's own fragments give `None`.
//!
//! International host names: each label is lower-cased (`char::to_lowercase`) and encoded
//! with Punycode (RFC 3492); there is no Unicode normalisation (NFC) and no IDNA mapping table
//! beyond the ideographic full stops, and a label holding punctuation or symbols is refused.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

pub use vibe_http::url::{Scheme, Url};

/// Longest URL accepted (as given, and once encoded).
pub const MAX_URL: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    Empty,
    TooLong,
    /// Not `http://` or `https://` (or no scheme at all).
    Scheme,
    /// `user:password@` in the authority.
    Userinfo,
    Whitespace,
    Control,
    Backslash,
    BadHost,
    BadPort,
    Ipv6,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Refusal::Empty => "empty URL",
            Refusal::TooLong => "URL too long",
            Refusal::Scheme => "only http:// and https:// URLs are fetched (give the scheme)",
            Refusal::Userinfo => "URLs with a user name or password (user@host) are refused",
            Refusal::Whitespace => {
                "URLs with spaces or other whitespace are refused (encode them as %20)"
            }
            Refusal::Control => "URLs with control characters are refused",
            Refusal::Backslash => "URLs with a backslash are refused",
            Refusal::BadHost => "bad host name",
            Refusal::BadPort => "bad port",
            Refusal::Ipv6 => "IPv6 addresses are not supported",
        })
    }
}

fn check_chars(s: &str) -> Result<(), Refusal> {
    for c in s.chars() {
        if c.is_control() {
            return Err(Refusal::Control);
        }
        if c.is_whitespace() {
            return Err(Refusal::Whitespace);
        }
        if c == '\\' {
            return Err(Refusal::Backslash);
        }
    }
    Ok(())
}

/// `scheme:` at the start of `s` (letters, digits, `+-.`, starting with a letter).
fn scheme_of(s: &str) -> Option<&str> {
    let i = s.find(':')?;
    let sc = &s[..i];
    let mut b = sc.bytes();
    let first = b.next()?;
    (first.is_ascii_alphabetic() && b.all(|c| c.is_ascii_alphanumeric() || b"+-.".contains(&c)))
        .then_some(sc)
}

/// Parses a URL to request (see the module docs).
pub fn request(s: &str) -> Result<Url, Refusal> {
    if s.is_empty() {
        return Err(Refusal::Empty);
    }
    if s.len() > MAX_URL {
        return Err(Refusal::TooLong);
    }
    check_chars(s)?;
    let (scheme, rest) = match s.find("://") {
        Some(i) if scheme_of(s).is_some_and(|sc| sc.len() == i) => {
            let sc = &s[..i];
            if sc.eq_ignore_ascii_case("http") {
                (Scheme::Http, &s[i + 3..])
            } else if sc.eq_ignore_ascii_case("https") {
                (Scheme::Https, &s[i + 3..])
            } else {
                return Err(Refusal::Scheme);
            }
        }
        _ => return Err(Refusal::Scheme),
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (auth, tail) = rest.split_at(end);
    if auth.contains('@') {
        return Err(Refusal::Userinfo);
    }
    if auth.starts_with('[') {
        return Err(Refusal::Ipv6);
    }
    let (host, port) = match auth.rsplit_once(':') {
        Some((h, p)) => {
            if p.is_empty() {
                (h, scheme.default_port())
            } else {
                if p.len() > 5 || !p.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(Refusal::BadPort);
                }
                let v: u32 = p.parse().map_err(|_| Refusal::BadPort)?;
                if v == 0 || v > 65535 {
                    return Err(Refusal::BadPort);
                }
                (h, v as u16)
            }
        }
        None => (auth, scheme.default_port()),
    };
    let host = host_ascii(host)?;
    let tail = tail.split('#').next().unwrap_or("");
    let path = path_of(tail)?;
    Ok(Url {
        scheme,
        host,
        port,
        path,
    })
}

/// The path and query to send for `tail` (from the first `/` or `?`, fragment removed).
fn path_of(tail: &str) -> Result<String, Refusal> {
    let mut p = String::new();
    if !tail.starts_with('/') {
        p.push('/');
    }
    encode_into(tail, &mut p);
    let p = remove_dots(&p);
    if p.len() > MAX_URL {
        return Err(Refusal::TooLong);
    }
    Ok(p)
}

/// Percent-encodes what a browser encodes in a path or query: non-ASCII (as UTF-8) and
/// `"<>\`{}|^` (and spaces, for links). `%` is kept: an existing escape stays as it is.
fn encode_into(s: &str, out: &mut String) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut b = [0u8; 4];
    for c in s.chars() {
        if c.is_ascii() && !matches!(c, '"' | '<' | '>' | '`' | '{' | '}' | '|' | '^' | ' ') {
            out.push(c);
        } else {
            for &x in c.encode_utf8(&mut b).as_bytes() {
                out.push('%');
                out.push(HEX[(x >> 4) as usize] as char);
                out.push(HEX[(x & 15) as usize] as char);
            }
        }
    }
}

/// RFC 3986 dot-segment removal on the path (the query is kept as is).
fn remove_dots(p: &str) -> String {
    let (path, query) = match p.find('?') {
        Some(i) => (&p[..i], &p[i..]),
        None => (p, ""),
    };
    if !path.contains("/.") {
        return String::from(p);
    }
    let mut out: Vec<&str> = Vec::new();
    let segs: Vec<&str> = path.split('/').skip(1).collect();
    let n = segs.len();
    let mut trailing = false;
    for (i, seg) in segs.iter().enumerate() {
        let last = i + 1 == n;
        match *seg {
            "." => trailing = last,
            ".." => {
                out.pop();
                trailing = last;
            }
            s => {
                out.push(s);
                trailing = false;
            }
        }
    }
    let mut s = String::from("/");
    s.push_str(&out.join("/"));
    if trailing && !s.ends_with('/') {
        s.push('/');
    }
    s.push_str(query);
    s
}

fn bad_label_char(c: char) -> bool {
    let u = c as u32;
    c.is_control()
        || c.is_whitespace()
        || (0x80..=0xBF).contains(&u)
        || u == 0xD7
        || u == 0xF7
        || (0x2000..=0x2BFF).contains(&u)
        || (0x3000..=0x303F).contains(&u)
        || (0xE000..=0xF8FF).contains(&u)
        || (0xFE00..=0xFE6F).contains(&u)
        || (0xFF00..=0xFF20).contains(&u)
        || (0xFF3B..=0xFF40).contains(&u)
        || (0xFF5B..=0xFF65).contains(&u)
        || (0xFFF0..=0xFFFF).contains(&u)
}

/// The ASCII form of a host name: lower case, international labels in Punycode. Dotted IPv4
/// addresses stay as they are.
pub fn host_ascii(h: &str) -> Result<String, Refusal> {
    let h: String = h
        .chars()
        .map(|c| match c {
            '\u{3002}' | '\u{FF0E}' | '\u{FF61}' => '.',
            c => c,
        })
        .collect();
    let h = h.trim_end_matches('.');
    if h.is_empty() || h.len() > 253 * 4 {
        return Err(Refusal::BadHost);
    }
    let mut out = String::new();
    for (i, label) in h.split('.').enumerate() {
        if i > 0 {
            out.push('.');
        }
        if label.is_ascii() {
            out.push_str(&label.to_ascii_lowercase());
            continue;
        }
        let mut cps: Vec<u32> = Vec::new();
        for c in label.chars() {
            if bad_label_char(c) {
                return Err(Refusal::BadHost);
            }
            for l in c.to_lowercase() {
                cps.push(l as u32);
            }
        }
        out.push_str("xn--");
        out.push_str(&punycode(&cps).ok_or(Refusal::BadHost)?);
    }
    let ok = out.len() <= 253
        && out.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && l.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        });
    if !ok || (numeric_end(&out) && !dotted_quad(&out)) {
        return Err(Refusal::BadHost);
    }
    Ok(out)
}

/// A host whose last label is a number is an IPv4 address to browsers, which read
/// `2130706433`, `0177.0.0.1`, `0x7f.1` and `127.1` as 127.0.0.1. Such a host is refused
/// unless it is a plain dotted quad, so a host is either an obvious address or a name.
fn numeric_end(h: &str) -> bool {
    let l = h.rsplit('.').next().unwrap_or("");
    let hex = l
        .strip_prefix("0x")
        .is_some_and(|d| d.bytes().all(|b| b.is_ascii_hexdigit()));
    hex || (!l.is_empty() && l.bytes().all(|b| b.is_ascii_digit()))
}

/// Four decimal numbers 0..=255 without leading zeros.
fn dotted_quad(h: &str) -> bool {
    let parts: Vec<&str> = h.split('.').collect();
    parts.len() == 4
        && parts.iter().all(|p| {
            !p.is_empty()
                && p.len() <= 3
                && p.bytes().all(|b| b.is_ascii_digit())
                && (p.len() == 1 || !p.starts_with('0'))
                && p.parse::<u16>().is_ok_and(|n| n <= 255)
        })
}

/// RFC 3492 Punycode encoding of one label (without the `xn--` prefix).
pub fn punycode(input: &[u32]) -> Option<String> {
    const BASE: u32 = 36;
    const TMIN: u32 = 1;
    const TMAX: u32 = 26;
    const SKEW: u32 = 38;
    const DAMP: u32 = 700;
    fn adapt(mut delta: u32, points: u32, first: bool) -> u32 {
        delta /= if first { DAMP } else { 2 };
        delta += delta / points;
        let mut k = 0;
        while delta > ((BASE - TMIN) * TMAX) / 2 {
            delta /= BASE - TMIN;
            k += BASE;
        }
        k + (BASE - TMIN + 1) * delta / (delta + SKEW)
    }
    fn digit(d: u32) -> char {
        (if d < 26 {
            b'a' + d as u8
        } else {
            b'0' + (d - 26) as u8
        }) as char
    }
    if input.len() > 256 {
        return None;
    }
    let mut out: String = input
        .iter()
        .filter(|&&c| c < 0x80)
        .map(|&c| c as u8 as char)
        .collect();
    let b = out.len() as u32;
    if b > 0 {
        out.push('-');
    }
    let (mut n, mut delta, mut bias, mut h) = (0x80u32, 0u32, 72u32, b);
    while (h as usize) < input.len() {
        let m = input.iter().copied().filter(|&c| c >= n).min()?;
        delta = delta.checked_add((m - n).checked_mul(h + 1)?)?;
        n = m;
        for &c in input {
            if c < n {
                delta = delta.checked_add(1)?;
            }
            if c == n {
                let mut q = delta;
                let mut k = BASE;
                loop {
                    let t = if k <= bias {
                        TMIN
                    } else if k >= bias + TMAX {
                        TMAX
                    } else {
                        k - bias
                    };
                    if q < t {
                        break;
                    }
                    out.push(digit(t + (q - t) % (BASE - t)));
                    q = (q - t) / (BASE - t);
                    k += BASE;
                }
                out.push(digit(q));
                bias = adapt(delta, h + 1, h == b);
                delta = 0;
                h += 1;
            }
        }
        delta = delta.checked_add(1)?;
        n = n.checked_add(1)?;
    }
    Some(out)
}

/// The origin of `u`: scheme, host and port (the port only when it is not the scheme's
/// default), as `https://a.test` or `http://a.test:8080`. What the agent's approvals and
/// same-origin redirects are scoped to.
pub fn origin(u: &Url) -> String {
    format!("{}://{}", u.scheme.as_str(), u.host_header())
}

/// Resolves a `Location` value against `base` with the checks of [`request`].
pub fn redirect(base: &Url, loc: &str) -> Result<Url, Refusal> {
    let loc = loc.trim_matches(|c: char| c == ' ' || c == '\t');
    if loc.len() > MAX_URL {
        return Err(Refusal::TooLong);
    }
    check_chars(loc)?;
    if loc.starts_with("//") {
        return request(&format!("{}:{loc}", base.scheme.as_str()));
    }
    if let Some(sc) = scheme_of(loc) {
        if loc[sc.len()..].starts_with("://") {
            return request(loc);
        }
        // `http:path` and other schemes (`ftp:`, `data:`...): not followed.
        if !loc[..sc.len()].contains(['/', '?', '#']) {
            return Err(Refusal::Scheme);
        }
    }
    let loc = loc.split('#').next().unwrap_or("");
    let mut enc = String::new();
    encode_into(loc, &mut enc);
    let j = base.join(&enc).map_err(|_| Refusal::BadHost)?;
    let path = path_of(&j.path)?;
    Ok(Url { path, ..j })
}

/// Resolves a link of a page (see the module docs); `None` for anything that is not an
/// `http(s)` page (another scheme, a fragment of this page, a malformed URL).
pub fn link(base: Option<&Url>, href: &str) -> Option<Url> {
    let t = href.trim_matches(|c: char| c <= ' ');
    if t.is_empty() || t.starts_with('#') || t.len() > MAX_URL {
        return None;
    }
    let mut s = String::with_capacity(t.len());
    for c in t.chars() {
        match c {
            '\t' | '\n' | '\r' => {}
            '\\' => s.push('/'),
            c if c.is_control() => return None,
            c if c.is_whitespace() => s.push_str("%20"),
            c => s.push(c),
        }
    }
    if let Some(sc) = scheme_of(&s)
        && !s[..sc.len()].contains(['/', '?', '#'])
    {
        if !s[sc.len()..].starts_with("://") {
            return None;
        }
        return request(&s).ok();
    }
    let base = base?;
    if s.starts_with("//") {
        return request(&format!("{}:{s}", base.scheme.as_str())).ok();
    }
    redirect(base, &s).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;

    fn show(s: &str) -> Result<String, Refusal> {
        request(s).map(|u| u.to_string())
    }

    #[test]
    fn requests() {
        assert_eq!(
            show("HTTPS://Example.ORG"),
            Ok("https://example.org/".into())
        );
        assert_eq!(
            show("http://a.test:8080/x?q=1#frag"),
            Ok("http://a.test:8080/x?q=1".into())
        );
        assert_eq!(
            show("https://a.test:443/a/./b/../c"),
            Ok("https://a.test/a/c".into())
        );
        assert_eq!(show("http://a.test?x"), Ok("http://a.test/?x".into()));
        assert_eq!(show("http://a.test/é \"x\""), Err(Refusal::Whitespace));
        assert_eq!(
            show("http://a.test/é\"x\""),
            Ok("http://a.test/%C3%A9%22x%22".into())
        );
        assert_eq!(show("http://user:pw@a.test/"), Err(Refusal::Userinfo));
        assert_eq!(show("http://a.test@evil.test/"), Err(Refusal::Userinfo));
        assert_eq!(show("http://a.test\\@evil.test/"), Err(Refusal::Backslash));
        assert_eq!(show("http://a.test/\u{7}"), Err(Refusal::Control));
        assert_eq!(show("http://a.test/x\ny"), Err(Refusal::Control));
        assert_eq!(show(" http://a.test/"), Err(Refusal::Whitespace));
        assert_eq!(show("ftp://a.test/"), Err(Refusal::Scheme));
        assert_eq!(show("a.test/x"), Err(Refusal::Scheme));
        assert_eq!(show("javascript://a.test/"), Err(Refusal::Scheme));
        assert_eq!(show("http://[::1]/"), Err(Refusal::Ipv6));
        assert_eq!(show("http://a.test:0/"), Err(Refusal::BadPort));
        assert_eq!(show("http://a.test:99999/"), Err(Refusal::BadPort));
        assert_eq!(show("http://a..test/"), Err(Refusal::BadHost));
        assert_eq!(show(""), Err(Refusal::Empty));
        assert_eq!(show(&"h".repeat(MAX_URL + 1)), Err(Refusal::TooLong));
        assert_eq!(
            show("http://10.0.2.2:8787/v1"),
            Ok("http://10.0.2.2:8787/v1".into())
        );
    }

    #[test]
    fn origins() {
        for (u, o) in [
            ("https://A.test/x?y", "https://a.test"),
            ("https://a.test:443/", "https://a.test"),
            ("http://a.test:443/", "http://a.test:443"),
            ("http://a.test:80/p", "http://a.test"),
            ("https://a.test:8443", "https://a.test:8443"),
            ("http://10.0.2.2:8080/", "http://10.0.2.2:8080"),
        ] {
            assert_eq!(origin(&request(u).unwrap()), o, "{u}");
        }
    }

    /// Numeric forms a browser reads as an address are refused (the review's list).
    #[test]
    fn numeric_hosts() {
        for h in [
            "2130706433",
            "0177.0.0.1",
            "0x7f.1",
            "127.1",
            "0x7f000001",
            "1.2.3.4.5",
            "10.0.2.02",
            "256.0.0.1",
            "a.b.0x10",
            "x.123",
        ] {
            assert_eq!(
                request(&format!("http://{h}/")),
                Err(Refusal::BadHost),
                "{h}"
            );
        }
        for h in [
            "127.0.0.1",
            "10.0.2.2",
            "0.0.0.0",
            "1x2.test",
            "123.test",
            "0x.test",
            "a.b",
        ] {
            assert!(request(&format!("http://{h}/")).is_ok(), "{h}");
        }
        // A trailing dot is dropped (the same address).
        assert_eq!(request("http://127.0.0.1./").unwrap().host, "127.0.0.1");
    }

    #[test]
    fn idn() {
        assert_eq!(
            show("https://Bücher.example/"),
            Ok("https://xn--bcher-kva.example/".into())
        );
        assert_eq!(
            show("http://münchen.test/"),
            Ok("http://xn--mnchen-3ya.test/".into())
        );
        // A Cyrillic "а" in an otherwise Latin name: the ASCII form shows it is not "paypal".
        let u = show("http://p\u{430}ypal.test/").unwrap();
        assert!(u.starts_with("http://xn--") && !u.contains("paypal"), "{u}");
        assert_eq!(show("http://a\u{3002}test/"), Ok("http://a.test/".into()));
        assert_eq!(show("http://a\u{2215}b.test/"), Err(Refusal::BadHost));
        assert_eq!(show("http://a\u{FF0F}b.test/"), Err(Refusal::BadHost));
        // RFC 3492 sample (L), case kept by the raw encoder.
        let l: Vec<u32> = "3年B組金八先生".chars().map(|c| c as u32).collect();
        assert_eq!(punycode(&l).as_deref(), Some("3B-ww4c5e180e575a65lsy2b"));
        let m: Vec<u32> = "安室奈美恵-with-SUPER-MONKEYS"
            .chars()
            .map(|c| c as u32)
            .collect();
        assert_eq!(
            punycode(&m).as_deref(),
            Some("-with-SUPER-MONKEYS-pc58ag80a8qai00g7n9n")
        );
    }

    #[test]
    fn redirects() {
        let b = request("https://a.test/dir/page?x=1").unwrap();
        let r = |l: &str| redirect(&b, l).map(|u| u.to_string());
        assert_eq!(r("other"), Ok("https://a.test/dir/other".into()));
        assert_eq!(r("../up"), Ok("https://a.test/up".into()));
        assert_eq!(r("/abs?q"), Ok("https://a.test/abs?q".into()));
        assert_eq!(r("?y=2"), Ok("https://a.test/dir/page?y=2".into()));
        assert_eq!(r("//b.test/x"), Ok("https://b.test/x".into()));
        assert_eq!(r("http://c.test:81/"), Ok("http://c.test:81/".into()));
        assert_eq!(r("http://u@c.test/"), Err(Refusal::Userinfo));
        assert_eq!(r("//u@c.test/"), Err(Refusal::Userinfo));
        assert_eq!(r("ftp://c.test/"), Err(Refusal::Scheme));
        assert_eq!(r("data:text/html,x"), Err(Refusal::Scheme));
        assert_eq!(r("/a b"), Err(Refusal::Whitespace));
        assert_eq!(r("/é"), Ok("https://a.test/%C3%A9".into()));
    }

    #[test]
    fn links() {
        let b = request("http://a.test/docs/index.html").unwrap();
        let l = |h: &str| link(Some(&b), h).map(|u| u.to_string());
        assert_eq!(
            l(" guide.html "),
            Some("http://a.test/docs/guide.html".into())
        );
        assert_eq!(l("a b.html"), Some("http://a.test/docs/a%20b.html".into()));
        assert_eq!(l("ja\nvascript:alert(1)"), None);
        assert_eq!(l("mailto:x@a.test"), None);
        assert_eq!(l("#top"), None);
        assert_eq!(l("https:\\\\b.test\\x"), Some("https://b.test/x".into()));
        assert_eq!(l("//c.test"), Some("http://c.test/".into()));
        assert_eq!(l("https://u:p@c.test/"), None);
        assert_eq!(link(None, "rel.html"), None);
        assert_eq!(
            link(None, "https://d.test/").map(|u| u.to_string()),
            Some("https://d.test/".into())
        );
    }
}
