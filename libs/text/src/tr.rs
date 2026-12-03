//! `tr`: translate, delete and squeeze characters.
//!
//! Sets are read as UTF-8 characters (an invalid byte is a unit of its own, and `\NNN` octal
//! escapes above `\177` name raw bytes). Elements: characters, ranges `a-z`, escapes `\n \t
//! \r \a \b \f \v \\ \NNN`, classes `[:alpha:]` etc. (ASCII members, the C locale, like the
//! byte-oriented classic), `[=c=]`, and in SET2 `[c*]` (repeat to SET1's length) and `[c*n]`.
//! Translation maps SET1's n-th character to SET2's (SET2 padded with its last character);
//! `[:lower:]`/`[:upper:]` pair up. With `-c` every character outside SET1 maps to SET2's
//! last character. The filter streams: input may arrive in any chunks.

use alloc::vec::Vec;

use crate::classes::Named;
use crate::utf8::{self, INVALID};

/// Units in a set are expanded for translation up to this many.
pub const MAX_EXPANDED: usize = 1 << 20;

#[derive(Clone, Debug)]
enum Elem {
    Range(u32, u32),
    Class(Named),
    /// `[c*n]`; n = 0: fill.
    Repeat(u32, usize),
}

fn parse_set(s: &[u8], second: bool) -> Result<Vec<Elem>, &'static str> {
    let mut out = Vec::new();
    let mut i = 0;
    let unit = |i: &mut usize| -> Result<u32, &'static str> {
        if s[*i] == b'\\' {
            let Some(&c) = s.get(*i + 1) else {
                *i += 1;
                return Ok('\\' as u32);
            };
            *i += 2;
            let u = match c {
                b'n' => '\n' as u32,
                b't' => '\t' as u32,
                b'r' => '\r' as u32,
                b'a' => 7,
                b'b' => 8,
                b'f' => 12,
                b'v' => 11,
                b'0'..=b'7' => {
                    let mut v = (c - b'0') as u32;
                    for _ in 0..2 {
                        match s.get(*i) {
                            Some(&d @ b'0'..=b'7') if v * 8 + ((d - b'0') as u32) < 256 => {
                                v = v * 8 + (d - b'0') as u32;
                                *i += 1;
                            }
                            _ => break,
                        }
                    }
                    if v >= 0x80 { INVALID + v } else { v }
                }
                _ => {
                    *i -= 1;
                    let (u, n) = utf8::decode(s, *i);
                    *i += n;
                    u
                }
            };
            return Ok(u);
        }
        let (u, n) = utf8::decode(s, *i);
        *i += n;
        Ok(u)
    };
    while i < s.len() {
        if s[i] == b'[' {
            if let Some(rest) = s.get(i + 1..) {
                if rest.first() == Some(&b':') {
                    if let Some(end) = rest.windows(2).position(|w| w == b":]") {
                        let name = &rest[1..end];
                        let n = Named::parse(name).ok_or("invalid character class")?;
                        out.push(Elem::Class(n));
                        i += end + 3;
                        continue;
                    }
                } else if rest.first() == Some(&b'=') {
                    if let Some(end) = rest.windows(2).position(|w| w == b"=]") {
                        let body = &rest[1..end];
                        if body.is_empty() {
                            return Err("empty [= =]");
                        }
                        let (u, n) = utf8::decode(body, 0);
                        if n != body.len() {
                            return Err("[= =] takes one character");
                        }
                        out.push(Elem::Range(u, u));
                        i += end + 3;
                        continue;
                    }
                } else if second && !rest.is_empty() {
                    // `[c*]` / `[c*n]`
                    let mut j = i + 1;
                    let c = unit(&mut j)?;
                    if s.get(j) == Some(&b'*')
                        && let Some(close) = s[j + 1..].iter().position(|&b| b == b']')
                    {
                        let digits = &s[j + 1..j + 1 + close];
                        let n = if digits.is_empty() {
                            0
                        } else {
                            let txt = core::str::from_utf8(digits).map_err(|_| "bad repeat")?;
                            let radix = if txt.starts_with('0') { 8 } else { 10 };
                            usize::from_str_radix(txt, radix).map_err(|_| "bad repeat count")?
                        };
                        if n > MAX_EXPANDED {
                            return Err("repeat count too large");
                        }
                        out.push(Elem::Repeat(c, n));
                        i = j + 2 + close;
                        continue;
                    }
                }
            }
        }
        let lo = unit(&mut i)?;
        if s.get(i) == Some(&b'-') && i + 1 < s.len() {
            i += 1;
            let hi = unit(&mut i)?;
            if hi < lo {
                return Err("range endpoints are in reverse order");
            }
            out.push(Elem::Range(lo, hi));
        } else {
            out.push(Elem::Range(lo, lo));
        }
    }
    Ok(out)
}

fn member(set: &[Elem], u: u32) -> bool {
    set.iter().any(|e| match *e {
        Elem::Range(lo, hi) => lo <= u && u <= hi,
        Elem::Class(n) => n.matches(u, false),
        Elem::Repeat(c, _) => c == u,
    })
}

fn class_units(n: Named) -> impl Iterator<Item = u32> {
    (0u32..0x80).filter(move |&b| n.matches(b, false))
}

/// Expands a set to its units in order (for translation).
fn expand(set: &[Elem], fill_to: usize) -> Result<Vec<u32>, &'static str> {
    let fixed: usize = set
        .iter()
        .map(|e| match *e {
            Elem::Range(lo, hi) => (hi - lo) as usize + 1,
            Elem::Class(n) => class_units(n).count(),
            Elem::Repeat(_, n) => n,
        })
        .sum();
    if fixed > MAX_EXPANDED {
        return Err("set too large to translate");
    }
    let mut out = Vec::with_capacity(fixed.max(fill_to));
    for e in set {
        match *e {
            Elem::Range(lo, hi) => out.extend(lo..=hi),
            Elem::Class(n) => out.extend(class_units(n)),
            Elem::Repeat(c, 0) => {
                let k = fill_to.saturating_sub(fixed);
                out.extend(core::iter::repeat_n(c, k));
            }
            Elem::Repeat(c, n) => out.extend(core::iter::repeat_n(c, n)),
        }
    }
    Ok(out)
}

pub struct Options {
    pub complement: bool,
    pub delete: bool,
    pub squeeze: bool,
}

/// The configured filter.
pub struct Tr {
    set1: Vec<Elem>,
    complement: bool,
    delete: bool,
    /// Sorted (from, to) pairs for translation (last mapping of a unit wins).
    map: Vec<(u32, u32)>,
    ascii: [u32; 128],
    /// `-c` translation: everything outside SET1 becomes this.
    other: Option<u32>,
    squeeze: Option<(Vec<Elem>, bool)>,
    last: u32,
    /// Bytes of a character split across input chunks.
    pending: Vec<u8>,
}

impl Tr {
    pub fn new(set1: &[u8], set2: Option<&[u8]>, o: Options) -> Result<Tr, &'static str> {
        let s1 = parse_set(set1, false)?;
        let s2 = match set2 {
            Some(s) => Some(parse_set(s, true)?),
            None => None,
        };
        let translate = !o.delete && s2.is_some();
        if !o.delete && !o.squeeze && s2.is_none() {
            return Err("missing SET2 (or use -d / -s)");
        }
        if o.delete && !o.squeeze && s2.is_some() {
            return Err("extra SET2 with -d (only -ds takes two sets)");
        }
        let mut t = Tr {
            set1: s1,
            complement: o.complement,
            delete: o.delete,
            map: Vec::new(),
            ascii: core::array::from_fn(|i| i as u32),
            other: None,
            squeeze: None,
            last: u32::MAX,
            pending: Vec::new(),
        };
        if translate {
            let s2v = s2.as_deref().unwrap_or(&[]);
            if o.complement {
                let to = expand(s2v, 1)?;
                t.other = Some(*to.last().ok_or("SET2 is empty")?);
            } else {
                let from = expand(&t.set1, 0)?;
                let mut to = expand(s2v, from.len())?;
                let Some(&pad) = to.last() else {
                    return Err("SET2 is empty");
                };
                while to.len() < from.len() {
                    to.push(pad);
                }
                let mut pairs: Vec<(usize, u32, u32)> = from
                    .iter()
                    .zip(&to)
                    .enumerate()
                    .map(|(i, (&f, &t))| (i, f, t))
                    .collect();
                // Sort by unit, the later position last, then keep the last of each unit.
                pairs.sort_unstable_by_key(|&(i, f, _)| (f, i));
                for (_, f, to) in pairs {
                    match t.map.last_mut() {
                        Some(last) if last.0 == f => last.1 = to,
                        _ => t.map.push((f, to)),
                    }
                }
                for &(f, to) in &t.map {
                    if f < 128 {
                        t.ascii[f as usize] = to;
                    }
                }
            }
        }
        if o.squeeze {
            t.squeeze = Some(match (s2, translate || o.delete) {
                (Some(s2), _) => (s2, false),
                (None, _) => (t.set1.clone(), o.complement),
            });
        }
        Ok(t)
    }

    #[inline]
    fn in_set1(&self, u: u32) -> bool {
        member(&self.set1, u) != self.complement
    }

    fn unit(&mut self, u: u32, out: &mut Vec<u8>) {
        if self.delete && self.in_set1(u) {
            return;
        }
        let mut v = u;
        if let Some(o) = self.other {
            if !member(&self.set1, u) {
                v = o;
            }
        } else if !self.map.is_empty() {
            v = if u < 128 {
                self.ascii[u as usize]
            } else {
                match self.map.binary_search_by_key(&u, |p| p.0) {
                    Ok(i) => self.map[i].1,
                    Err(_) => u,
                }
            };
        }
        if let Some((sq, neg)) = &self.squeeze
            && v == self.last
            && member(sq, v) != *neg
        {
            return;
        }
        self.last = v;
        utf8::push(out, v);
    }

    /// Filters a chunk of input.
    pub fn feed(&mut self, data: &[u8], out: &mut Vec<u8>) {
        let mut data = data;
        let joined;
        if !self.pending.is_empty() {
            let mut v = core::mem::take(&mut self.pending);
            v.extend_from_slice(data);
            joined = v;
            data = &joined;
        }
        let mut i = 0;
        while i < data.len() {
            // A character possibly cut by the chunk's end waits for the next chunk.
            if data.len() - i < 4 && data[i] >= 0xC2 {
                let need = match data[i] {
                    0xC2..=0xDF => 2,
                    0xE0..=0xEF => 3,
                    _ => 4,
                };
                if data.len() - i < need
                    && data[i + 1..].iter().all(|&b| b & 0xC0 == 0x80)
                {
                    self.pending.extend_from_slice(&data[i..]);
                    return;
                }
            }
            let (u, n) = utf8::decode(data, i);
            self.unit(u, out);
            i += n;
        }
    }

    /// Ends the input (flushes a partial character as raw bytes).
    pub fn finish(&mut self, out: &mut Vec<u8>) {
        let p = core::mem::take(&mut self.pending);
        let mut i = 0;
        while i < p.len() {
            let (u, n) = utf8::decode(&p, i);
            self.unit(u, out);
            i += n;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(s1: &str, s2: Option<&str>, c: bool, d: bool, s: bool, input: &[u8]) -> Vec<u8> {
        let mut t = Tr::new(
            s1.as_bytes(),
            s2.map(str::as_bytes),
            Options {
                complement: c,
                delete: d,
                squeeze: s,
            },
        )
        .unwrap();
        let mut out = Vec::new();
        for chunk in input.chunks(1) {
            t.feed(chunk, &mut out);
        }
        t.finish(&mut out);
        // Same result in one chunk.
        let mut t2 = Tr::new(
            s1.as_bytes(),
            s2.map(str::as_bytes),
            Options {
                complement: c,
                delete: d,
                squeeze: s,
            },
        )
        .unwrap();
        let mut out2 = Vec::new();
        t2.feed(input, &mut out2);
        t2.finish(&mut out2);
        assert_eq!(out, out2);
        out
    }

    #[test]
    fn translate() {
        assert_eq!(run("a-z", Some("A-Z"), false, false, false, b"hello, World"), b"HELLO, WORLD");
        assert_eq!(run("[:lower:]", Some("[:upper:]"), false, false, false, b"abc1"), b"ABC1");
        assert_eq!(run("abc", Some("x"), false, false, false, b"aabbcd"), b"xxxxxd");
        assert_eq!(run("abc", Some("xy"), false, false, false, b"abc"), b"xyy");
        assert_eq!(run("aa", Some("xy"), false, false, false, b"a"), b"y");
        assert_eq!(run("é", Some("e"), false, false, false, "café".as_bytes()), b"cafe");
        assert_eq!(run("a-c", Some("[x*]"), false, false, false, b"abcd"), b"xxxd");
        assert_eq!(run("a-d", Some("[x*2]y"), false, false, false, b"abcd"), b"xxyy");
        assert_eq!(run("\\n", Some(" "), false, false, false, b"a\nb\n"), b"a b ");
        assert_eq!(run("\\101", Some("b"), false, false, false, b"AB"), b"bB");
    }

    #[test]
    fn delete_squeeze_complement() {
        assert_eq!(run("0-9", None, false, true, false, b"a1b22c"), b"abc");
        assert_eq!(run("[:digit:]", None, true, true, false, b"a1b22c\n"), b"122");
        assert_eq!(run(" ", None, false, false, true, b"a   b  c"), b"a b c");
        assert_eq!(
            run("[:alpha:]", Some("\\n"), true, false, true, b"one, two;  three"),
            b"one\ntwo\nthree"
        );
        assert_eq!(run("a", Some("b"), false, true, true, b"abbbcbb"), b"bcb");
        assert_eq!(run("\\200-\\377", None, false, true, false, b"a\xFFb\x80"), b"ab");
        // Valid UTF-8 is untouched by raw-byte sets; invalid bytes pass through.
        assert_eq!(run("x", Some("y"), false, false, false, b"\xC3\xA9\xFFx"), b"\xC3\xA9\xFFy");
        assert_eq!(run("x", Some("y"), false, false, false, b"\xC3"), b"\xC3");
    }

    #[test]
    fn errors() {
        let o = || Options {
            complement: false,
            delete: false,
            squeeze: false,
        };
        assert!(Tr::new(b"a", None, o()).is_err());
        assert!(Tr::new(b"z-a", Some(b"x"), o()).is_err());
        assert!(Tr::new(b"[:nope:]", Some(b"x"), o()).is_err());
        assert!(Tr::new(b"a", Some(b""), o()).is_err());
        assert!(Tr::new(b"\\0-\\U", Some(b"x"), o()).is_ok());
        let big = "\u{0}-\u{10FFFF}";
        assert!(Tr::new(big.as_bytes(), Some(b"x"), o()).is_err());
    }
}
