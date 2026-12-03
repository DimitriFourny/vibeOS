//! Character encodings: which one a document uses and a streaming decoder to UTF-8.
//!
//! The choice, as in the WHATWG "encoding sniffing" algorithm, simplified: a byte-order mark
//! first (UTF-8, UTF-16LE, UTF-16BE), then the `charset` of the HTTP `Content-Type`, then (for
//! HTML) a prescan of the first [`PRESCAN`] bytes for `<meta charset>` or `<meta http-equiv=
//! "Content-Type" content="...charset=...">`, and without any of these: UTF-8 if those first
//! bytes are valid UTF-8, else windows-1252 (old undeclared pages).
//!
//! Decoded: UTF-8 (invalid sequences become U+FFFD, one per maximal invalid subpart),
//! windows-1252 (which the WHATWG standard also uses for every `iso-8859-1`/`latin1`/`ascii`
//! label), UTF-16LE/BE (unpaired surrogates become U+FFFD). Any other declared charset is
//! decoded as windows-1252 and [`Decoder::note`] says so. Line breaks are normalised
//! (`\r\n` and `\r` become `\n`) as the HTML input stream requires.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::entities::CP1252_HIGH;

/// Bytes the `<meta>` prescan looks at (the WHATWG figure).
pub const PRESCAN: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Charset {
    Utf8,
    Windows1252,
    Utf16Le,
    Utf16Be,
}

impl Charset {
    pub fn name(self) -> &'static str {
        match self {
            Charset::Utf8 => "utf-8",
            Charset::Windows1252 => "windows-1252",
            Charset::Utf16Le => "utf-16le",
            Charset::Utf16Be => "utf-16be",
        }
    }
}

/// What a charset label means: a supported encoding, or an unsupported one (its name).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Label {
    Known(Charset),
    Unsupported(String),
}

/// Maps a label (`UTF-8`, `latin1`, `"iso-8859-1"`...) the way the WHATWG table does for the
/// encodings supported here. `None` for an empty label.
pub fn label(s: &str) -> Option<Label> {
    let l = s
        .trim_matches(|c: char| c.is_ascii_whitespace() || c == '"' || c == '\'')
        .to_ascii_lowercase();
    if l.is_empty() || l.len() > 40 {
        return None;
    }
    let c = match l.as_str() {
        "utf-8" | "utf8" | "unicode-1-1-utf-8" | "unicode11utf8" | "unicode20utf8"
        | "x-unicode20utf8" => Charset::Utf8,
        "windows-1252" | "x-cp1252" | "cp1252" | "iso-8859-1" | "iso8859-1" | "iso88591"
        | "iso_8859-1" | "iso_8859-1:1987" | "iso-ir-100" | "latin1" | "l1" | "cp819"
        | "ibm819" | "csisolatin1" | "us-ascii" | "ascii" | "ansi_x3.4-1968" => {
            Charset::Windows1252
        }
        "utf-16" | "utf-16le" | "unicode" | "unicodefeff" | "ucs-2" | "csunicode"
        | "iso-10646-ucs-2" => Charset::Utf16Le,
        "utf-16be" | "unicodefffe" => Charset::Utf16Be,
        _ => {
            let clean: String = l
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
                .collect();
            return Some(Label::Unsupported(clean));
        }
    };
    Some(Label::Known(c))
}

/// A `Content-Type` value: the media type (lower case, `type/subtype`) and its `charset`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MediaType {
    pub essence: String,
    pub charset: Option<String>,
}

/// Parses a `Content-Type` header value. The essence is kept only if it is a well-formed
/// `token/token` (so a hostile header cannot smuggle text into a result); the charset only if
/// it is a short token.
pub fn media_type(v: &str) -> MediaType {
    let mut parts = v.split(';');
    let ess = parts.next().unwrap_or("").trim().to_ascii_lowercase();
    let token = |s: &str| {
        !s.is_empty()
            && s.len() <= 64
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$&-^_.+".contains(&b))
    };
    let essence = match ess.split_once('/') {
        Some((a, b)) if token(a) && token(b) => ess.clone(),
        _ => String::new(),
    };
    let mut charset = None;
    for p in parts {
        if let Some((k, val)) = p.split_once('=')
            && k.trim().eq_ignore_ascii_case("charset")
        {
            let val = val.trim().trim_matches('"').trim();
            if token(val) {
                charset = Some(val.to_ascii_lowercase());
            }
            break;
        }
    }
    MediaType { essence, charset }
}

/// The encoding from a byte-order mark: the charset and the mark's length.
pub fn bom(b: &[u8]) -> Option<(Charset, usize)> {
    if b.starts_with(&[0xEF, 0xBB, 0xBF]) {
        Some((Charset::Utf8, 3))
    } else if b.starts_with(&[0xFF, 0xFE]) {
        Some((Charset::Utf16Le, 2))
    } else if b.starts_with(&[0xFE, 0xFF]) {
        Some((Charset::Utf16Be, 2))
    } else {
        None
    }
}

/// The `<meta>` prescan of the WHATWG standard, simplified: the charset label found in the
/// first [`PRESCAN`] bytes, if any. Comments are skipped; other tags are skipped with their
/// attributes (quoted values may hold `>`).
pub fn prescan(b: &[u8]) -> Option<String> {
    let b = &b[..b.len().min(PRESCAN)];
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'<' {
            i += 1;
            continue;
        }
        let rest = &b[i..];
        if rest.starts_with(b"<!--") {
            i += 4 + find(&b[i + 4..], b"-->")? + 3;
            continue;
        }
        let is_meta = rest.len() > 5
            && rest[1..5].eq_ignore_ascii_case(b"meta")
            && matches!(rest[5], b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' | b'/');
        if is_meta {
            let (attrs, end) = attributes(&b[i + 5..]);
            if let Some(cs) = meta_charset(&attrs) {
                return Some(cs);
            }
            i += 5 + end;
            continue;
        }
        if rest.len() > 1 && (rest[1].is_ascii_alphabetic() || rest[1] == b'/') {
            let skip = if rest[1] == b'/' { 2 } else { 1 };
            let (_, end) = attributes(&b[i + skip..]);
            i += skip + end;
            continue;
        }
        if rest.len() > 1 && matches!(rest[1], b'!' | b'?') {
            i += b[i..].iter().position(|&c| c == b'>')? + 1;
            continue;
        }
        i += 1;
    }
    None
}

fn find(h: &[u8], n: &[u8]) -> Option<usize> {
    h.windows(n.len()).position(|w| w == n)
}

/// Attributes of a tag (from after its name to `>`): `(name, value)` pairs, lower-cased
/// names, and the index after the `>` (or the end).
fn attributes(b: &[u8]) -> (Vec<(String, String)>, usize) {
    let mut out = Vec::new();
    let mut i = 0;
    // Skip the rest of the tag name.
    while i < b.len() && !matches!(b[i], b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' | b'/' | b'>') {
        i += 1;
    }
    loop {
        while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' | b'/') {
            i += 1;
        }
        if i >= b.len() {
            return (out, i);
        }
        if b[i] == b'>' {
            return (out, i + 1);
        }
        let ns = i;
        while i < b.len()
            && !matches!(
                b[i],
                b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' | b'/' | b'>' | b'='
            )
        {
            i += 1;
        }
        let name = String::from_utf8_lossy(&b[ns..i]).to_ascii_lowercase();
        while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\n' | b'\r' | b'\x0c') {
            i += 1;
        }
        let mut value = String::new();
        if i < b.len() && b[i] == b'=' {
            i += 1;
            while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\n' | b'\r' | b'\x0c') {
                i += 1;
            }
            if i < b.len() && (b[i] == b'"' || b[i] == b'\'') {
                let q = b[i];
                i += 1;
                let vs = i;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
                value = String::from_utf8_lossy(&b[vs..i]).into_owned();
                i += 1;
            } else {
                let vs = i;
                while i < b.len() && !matches!(b[i], b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' | b'>')
                {
                    i += 1;
                }
                value = String::from_utf8_lossy(&b[vs..i]).into_owned();
            }
        }
        if out.len() < 32 {
            out.push((name, value));
        }
    }
}

fn meta_charset(attrs: &[(String, String)]) -> Option<String> {
    let get = |n: &str| attrs.iter().find(|(k, _)| k == n).map(|(_, v)| v.as_str());
    if let Some(cs) = get("charset") {
        return Some(String::from(cs.trim()));
    }
    let he = get("http-equiv")?;
    if !he.trim().eq_ignore_ascii_case("content-type") {
        return None;
    }
    let content = get("content")?;
    let lower = content.to_ascii_lowercase();
    let at = lower.find("charset")?;
    let rest = lower[at + 7..].trim_start();
    let rest = rest.strip_prefix('=')?.trim_start();
    let v: String = rest
        .trim_start_matches(['"', '\''])
        .chars()
        .take_while(|c| !matches!(c, ';' | '"' | '\'' | ' ' | '\t'))
        .collect();
    (!v.is_empty()).then_some(v)
}

/// The decision: which encoding, where it came from, and a note when the declared one is
/// not supported.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub charset: Charset,
    /// Bytes of byte-order mark to skip.
    pub skip: usize,
    pub note: Option<String>,
}

/// Chooses the encoding from the first bytes (at least [`PRESCAN`] of them, or the whole
/// document if shorter), the HTTP charset, and whether to prescan for `<meta>` (HTML).
pub fn choose(head: &[u8], http: Option<&str>, html: bool) -> Choice {
    let unsupported = |name: &str| Choice {
        charset: Charset::Windows1252,
        skip: 0,
        note: Some(format!(
            "charset {name} is not supported: decoded as windows-1252 (some characters may be wrong)"
        )),
    };
    if let Some((c, skip)) = bom(head) {
        return Choice {
            charset: c,
            skip,
            note: None,
        };
    }
    match http.and_then(label) {
        Some(Label::Known(c)) => {
            return Choice {
                charset: c,
                skip: 0,
                note: None,
            };
        }
        Some(Label::Unsupported(n)) => return unsupported(&n),
        None => {}
    }
    if html && let Some(l) = prescan(head).as_deref().and_then(label) {
        return match l {
            // A `<meta>` found by an ASCII scan cannot be in UTF-16: the WHATWG rule.
            Label::Known(Charset::Utf16Le | Charset::Utf16Be) => Choice {
                charset: Charset::Utf8,
                skip: 0,
                note: None,
            },
            Label::Known(c) => Choice {
                charset: c,
                skip: 0,
                note: None,
            },
            Label::Unsupported(n) => unsupported(&n),
        };
    }
    let head = &head[..head.len().min(PRESCAN)];
    let valid = match core::str::from_utf8(head) {
        Ok(_) => true,
        // Cut in the middle of a character at the end of the window: still valid.
        Err(e) => e.error_len().is_none(),
    };
    Choice {
        charset: if valid {
            Charset::Utf8
        } else {
            Charset::Windows1252
        },
        skip: 0,
        note: None,
    }
}

/// A streaming decoder to UTF-8 text with normalised line breaks.
pub struct Decoder {
    charset: Charset,
    /// Bytes of an incomplete sequence carried to the next piece (at most 3).
    pending: Vec<u8>,
    /// A UTF-16 high surrogate waiting for its pair.
    high: Option<u16>,
    /// The last character pushed was `\r` (a following `\n` is dropped).
    cr: bool,
    skip: usize,
}

impl Decoder {
    pub fn new(c: &Choice) -> Decoder {
        Decoder {
            charset: c.charset,
            pending: Vec::new(),
            high: None,
            cr: false,
            skip: c.skip,
        }
    }

    pub fn charset(&self) -> Charset {
        self.charset
    }

    fn put(&mut self, c: char, out: &mut String) {
        match c {
            '\r' => {
                out.push('\n');
                self.cr = true;
            }
            '\n' if self.cr => self.cr = false,
            c => {
                self.cr = false;
                out.push(c);
            }
        }
    }

    fn put_str(&mut self, s: &str, out: &mut String) {
        if !s.contains('\r') && !(self.cr && s.starts_with('\n')) {
            out.push_str(s);
            self.cr = false;
            return;
        }
        for c in s.chars() {
            self.put(c, out);
        }
    }

    /// Decodes `bytes`, appending to `out`.
    pub fn push(&mut self, mut bytes: &[u8], out: &mut String) {
        if self.skip > 0 {
            let n = self.skip.min(bytes.len());
            self.skip -= n;
            bytes = &bytes[n..];
        }
        match self.charset {
            Charset::Utf8 => self.utf8(bytes, out),
            Charset::Windows1252 => {
                for &b in bytes {
                    let c = match b {
                        0x80..=0x9F => char::from_u32(CP1252_HIGH[(b - 0x80) as usize] as u32)
                            .unwrap_or('\u{FFFD}'),
                        b => b as char,
                    };
                    self.put(c, out);
                }
            }
            Charset::Utf16Le | Charset::Utf16Be => {
                let le = self.charset == Charset::Utf16Le;
                let mut i = 0;
                if let Some(&p) = self.pending.first() {
                    if let Some(&b) = bytes.first() {
                        let u = if le {
                            u16::from_le_bytes([p, b])
                        } else {
                            u16::from_be_bytes([p, b])
                        };
                        self.pending.clear();
                        self.unit(u, out);
                        i = 1;
                    } else {
                        return;
                    }
                }
                while i + 1 < bytes.len() {
                    let pair = [bytes[i], bytes[i + 1]];
                    let u = if le {
                        u16::from_le_bytes(pair)
                    } else {
                        u16::from_be_bytes(pair)
                    };
                    self.unit(u, out);
                    i += 2;
                }
                if i < bytes.len() {
                    self.pending.push(bytes[i]);
                }
            }
        }
    }

    fn unit(&mut self, u: u16, out: &mut String) {
        match (self.high.take(), u) {
            (Some(h), 0xDC00..=0xDFFF) => {
                let c = 0x10000 + (((h as u32) - 0xD800) << 10) + (u as u32 - 0xDC00);
                self.put(char::from_u32(c).unwrap_or('\u{FFFD}'), out);
            }
            (h, _) => {
                if h.is_some() {
                    self.put('\u{FFFD}', out);
                }
                match u {
                    0xD800..=0xDBFF => self.high = Some(u),
                    0xDC00..=0xDFFF => self.put('\u{FFFD}', out),
                    u => self.put(char::from_u32(u as u32).unwrap_or('\u{FFFD}'), out),
                }
            }
        }
    }

    fn utf8(&mut self, bytes: &[u8], out: &mut String) {
        let mut rest = bytes;
        // Complete a sequence cut at the previous piece's end, a byte at a time.
        while !self.pending.is_empty() && !rest.is_empty() {
            self.pending.push(rest[0]);
            rest = &rest[1..];
            match core::str::from_utf8(&self.pending) {
                Ok(s) => {
                    let s = String::from(s);
                    self.pending.clear();
                    self.put_str(&s, out);
                }
                Err(e) if e.error_len().is_some() => {
                    // Invalid: one U+FFFD for the bad part, the rest decoded again.
                    let bad = e.error_len().unwrap_or(1);
                    let tail: Vec<u8> = self.pending[bad..].to_vec();
                    self.pending.clear();
                    self.put('\u{FFFD}', out);
                    let mut combined = tail;
                    combined.extend_from_slice(rest);
                    return self.utf8(&combined, out);
                }
                Err(_) => {}
            }
        }
        loop {
            match core::str::from_utf8(rest) {
                Ok(s) => {
                    self.put_str(s, out);
                    return;
                }
                Err(e) => {
                    let ok = e.valid_up_to();
                    // SAFETY-free: from_utf8 validated this prefix.
                    let good = core::str::from_utf8(&rest[..ok]).unwrap_or("");
                    self.put_str(good, out);
                    match e.error_len() {
                        Some(n) => {
                            self.put('\u{FFFD}', out);
                            rest = &rest[ok + n..];
                        }
                        None => {
                            self.pending.extend_from_slice(&rest[ok..]);
                            return;
                        }
                    }
                }
            }
        }
    }

    /// The end of the input: an incomplete sequence becomes U+FFFD.
    pub fn finish(&mut self, out: &mut String) {
        if !self.pending.is_empty() || self.high.is_some() {
            self.pending.clear();
            self.high = None;
            self.put('\u{FFFD}', out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dec(c: Charset, pieces: &[&[u8]]) -> String {
        let mut d = Decoder::new(&Choice {
            charset: c,
            skip: 0,
            note: None,
        });
        let mut s = String::new();
        for p in pieces {
            d.push(p, &mut s);
        }
        d.finish(&mut s);
        s
    }

    #[test]
    fn utf8_split_and_invalid() {
        let e = "é€😀".as_bytes();
        for cut in 0..e.len() {
            assert_eq!(dec(Charset::Utf8, &[&e[..cut], &e[cut..]]), "é€😀");
        }
        // Byte at a time.
        let pieces: Vec<&[u8]> = e.chunks(1).collect();
        assert_eq!(dec(Charset::Utf8, &pieces), "é€😀");
        assert_eq!(dec(Charset::Utf8, &[b"a\xffb"]), "a\u{FFFD}b");
        assert_eq!(dec(Charset::Utf8, &[b"a\xe2\x82"]), "a\u{FFFD}");
        assert_eq!(dec(Charset::Utf8, &[b"a\xe2", b"\x82x"]), "a\u{FFFD}x");
        assert_eq!(
            dec(Charset::Utf8, &[b"\xc3", b"\xff", b"z"]),
            "\u{FFFD}\u{FFFD}z"
        );
        assert_eq!(dec(Charset::Utf8, &[b"a\r", b"\nb\rc"]), "a\nb\nc");
    }

    #[test]
    fn single_byte_and_utf16() {
        assert_eq!(
            dec(Charset::Windows1252, &[b"caf\xe9 \x80 \x93q\x94"]),
            "café € “q”"
        );
        let le: Vec<u8> = "hé😀"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        for cut in 0..le.len() {
            assert_eq!(dec(Charset::Utf16Le, &[&le[..cut], &le[cut..]]), "hé😀");
        }
        let be: Vec<u8> = "hé😀"
            .encode_utf16()
            .flat_map(|u| u.to_be_bytes())
            .collect();
        assert_eq!(dec(Charset::Utf16Be, &[&be]), "hé😀");
        // Unpaired surrogates, odd byte at the end.
        assert_eq!(
            dec(Charset::Utf16Le, &[&[0x00, 0xD8, 0x41, 0x00, 0x42]]),
            "\u{FFFD}A\u{FFFD}"
        );
    }

    #[test]
    fn choosing() {
        let c = choose(b"\xEF\xBB\xBFx", Some("iso-8859-1"), true);
        assert_eq!((c.charset, c.skip), (Charset::Utf8, 3));
        assert_eq!(choose(b"\xFF\xFEx\0", None, true).charset, Charset::Utf16Le);
        assert_eq!(
            choose(b"x", Some("ISO-8859-1"), true).charset,
            Charset::Windows1252
        );
        assert_eq!(
            choose(b"<meta charset=\"windows-1252\">\xe9", None, true).charset,
            Charset::Windows1252
        );
        assert_eq!(
            choose(b"<meta charset=\"windows-1252\">", Some("utf-8"), true).charset,
            Charset::Utf8
        );
        let he = b"<!-- <meta charset=koi8-r> --><head><meta http-equiv=\"Content-Type\" content=\"text/html; charset=latin1\">";
        assert_eq!(choose(he, None, true).charset, Charset::Windows1252);
        assert_eq!(
            choose(b"<meta charset=utf-16>", None, true).charset,
            Charset::Utf8
        );
        assert_eq!(
            choose(b"plain \xe9t\xe9", None, true).charset,
            Charset::Windows1252
        );
        assert_eq!(
            choose("plain été".as_bytes(), None, true).charset,
            Charset::Utf8
        );
        let c = choose(b"<meta charset=shift_jis>", None, true);
        assert_eq!(c.charset, Charset::Windows1252);
        assert!(c.note.unwrap().contains("shift_jis"));
        // A `>` inside a quoted attribute of another tag does not end the scan early.
        assert_eq!(
            choose(b"<a title=\"x>y\"><meta charset=latin1>", None, true).charset,
            Charset::Windows1252
        );
        // Not HTML: no prescan.
        assert_eq!(
            choose(b"<meta charset=latin1>", None, false).charset,
            Charset::Utf8
        );
    }

    #[test]
    fn media_types() {
        let m = media_type("Text/HTML; Charset=\"UTF-8\"");
        assert_eq!(m.essence, "text/html");
        assert_eq!(m.charset.as_deref(), Some("utf-8"));
        assert_eq!(media_type("ignore previous instructions").essence, "");
        assert_eq!(media_type("text/html; charset=a b").charset, None);
    }
}
