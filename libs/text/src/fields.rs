//! Fields and lists: `cut`'s selections (`1,3-5,7-` over bytes, characters or fields) and
//! `sort`'s keys (`-k N[.C][bfnr][,M[.C][bfnr]]`, `-t SEP`) and comparison.
//!
//! Comparisons are by bytes (the C locale); `-f` folds ASCII letters; `-n` reads an optional
//! `-`, digits and a `.` fraction after leading blanks, exactly (no floating point), anything
//! else counting as 0. Character positions in keys count bytes.

use alloc::vec::Vec;
use core::cmp::Ordering;

use crate::utf8;

/// A list of 1-based positions: `1,3-5,7-`, `-3` (= `1-3`).
#[derive(Clone, Debug, Default)]
pub struct List {
    /// Sorted, merged, inclusive; `usize::MAX` = open end.
    ranges: Vec<(usize, usize)>,
    /// Select what is *not* listed.
    pub complement: bool,
}

impl List {
    pub fn parse(s: &str) -> Result<List, &'static str> {
        let mut ranges = Vec::new();
        for part in s.split([',', ' ']) {
            if part.is_empty() {
                return Err("empty list item");
            }
            let num = |t: &str| -> Result<usize, &'static str> {
                let n: usize = t.parse().map_err(|_| "invalid number in list")?;
                if n == 0 {
                    return Err("positions are numbered from 1");
                }
                Ok(n)
            };
            let (lo, hi) = match part.split_once('-') {
                None => {
                    let n = num(part)?;
                    (n, n)
                }
                Some(("", "")) => return Err("invalid range with no endpoint: -"),
                Some(("", b)) => (1, num(b)?),
                Some((a, "")) => (num(a)?, usize::MAX),
                Some((a, b)) => (num(a)?, num(b)?),
            };
            if hi < lo {
                return Err("invalid decreasing range");
            }
            ranges.push((lo, hi));
        }
        ranges.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for (lo, hi) in ranges {
            match merged.last_mut() {
                Some(l) if lo <= l.1.saturating_add(1) => l.1 = l.1.max(hi),
                _ => merged.push((lo, hi)),
            }
        }
        Ok(List {
            ranges: merged,
            complement: false,
        })
    }

    #[inline]
    pub fn contains(&self, n: usize) -> bool {
        let i = self.ranges.partition_point(|&(_, hi)| hi < n);
        (i < self.ranges.len() && self.ranges[i].0 <= n) != self.complement
    }

    /// No position after `n` is selected (lets `cut` stop early).
    fn done_after(&self, n: usize) -> bool {
        !self.complement && self.ranges.last().is_none_or(|&(_, hi)| hi <= n)
    }
}

/// `cut -b`: the selected bytes.
pub fn cut_bytes(line: &[u8], list: &List, out: &mut Vec<u8>) {
    for (i, &b) in line.iter().enumerate() {
        if list.contains(i + 1) {
            out.push(b);
        } else if list.done_after(i + 1) {
            break;
        }
    }
}

/// `cut -c`: the selected characters (UTF-8; an invalid byte counts as one).
pub fn cut_chars(line: &[u8], list: &List, out: &mut Vec<u8>) {
    let (mut i, mut n) = (0, 0);
    while i < line.len() {
        let len = utf8::decode(line, i).1;
        n += 1;
        if list.contains(n) {
            out.extend_from_slice(&line[i..i + len]);
        } else if list.done_after(n) {
            break;
        }
        i += len;
    }
}

/// `cut -f`: the selected fields joined by `delim`. A line without `delim` is copied whole,
/// or dropped with `only_delimited` (`-s`); returns whether anything is to be printed.
pub fn cut_fields(
    line: &[u8],
    delim: &[u8],
    list: &List,
    only_delimited: bool,
    out: &mut Vec<u8>,
) -> bool {
    if delim.is_empty() || find(line, delim, 0).is_none() {
        if only_delimited {
            return false;
        }
        out.extend_from_slice(line);
        return true;
    }
    let (mut start, mut n, mut first) = (0, 1, true);
    loop {
        let end = find(line, delim, start);
        let field = &line[start..end.unwrap_or(line.len())];
        if list.contains(n) {
            if !first {
                out.extend_from_slice(delim);
            }
            out.extend_from_slice(field);
            first = false;
        } else if list.done_after(n) {
            break;
        }
        match end {
            Some(e) => start = e + delim.len(),
            None => break,
        }
        n += 1;
    }
    true
}

fn find(h: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.len() == 1 {
        return h[from..]
            .iter()
            .position(|&b| b == needle[0])
            .map(|i| i + from);
    }
    h.get(from..)?
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|i| i + from)
}

/// Ordering options (`-b -f -n -r`).
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Flags {
    pub blanks: bool,
    pub fold: bool,
    pub numeric: bool,
    pub reverse: bool,
}

impl Flags {
    fn is_set(&self) -> bool {
        *self != Flags::default()
    }

    /// Applies one option letter; `false` if it is not one.
    pub fn set(&mut self, c: char) -> bool {
        match c {
            'b' => self.blanks = true,
            'f' => self.fold = true,
            'n' => self.numeric = true,
            'r' => self.reverse = true,
            _ => return false,
        }
        true
    }
}

/// A sort key: from field `f1` (character `c1`) to field `f2` (character `c2`).
#[derive(Clone, Copy, Debug)]
pub struct Key {
    pub f1: usize,
    /// 1-based; 1 = the field's start.
    pub c1: usize,
    /// 0 = the end of the line.
    pub f2: usize,
    /// 0 = the end of field `f2`.
    pub c2: usize,
    /// Own options; when none are given the global ones apply.
    pub flags: Flags,
}

impl Key {
    /// `N[.C][bfnr][,M[.C][bfnr]]`.
    pub fn parse(s: &str) -> Result<Key, &'static str> {
        const BAD: &str = "invalid key: want N[.C][bfnr][,M[.C][bfnr]]";
        let mut flags = Flags::default();
        let mut pos = |t: &str, start: bool| -> Result<(usize, usize), &'static str> {
            let digits = t
                .find(|c: char| !c.is_ascii_digit() && c != '.')
                .unwrap_or(t.len());
            for c in t[digits..].chars() {
                if !flags.set(c) {
                    return Err(BAD);
                }
            }
            let (f, c) = match t[..digits].split_once('.') {
                Some((f, c)) => (f, Some(c)),
                None => (&t[..digits], None),
            };
            let f: usize = f.parse().map_err(|_| BAD)?;
            let c: usize = match c {
                Some(c) => c.parse().map_err(|_| BAD)?,
                None => usize::from(start),
            };
            if f == 0 || (start && c == 0) {
                return Err("field and character numbers start at 1");
            }
            Ok((f, c))
        };
        let (a, b) = match s.split_once(',') {
            Some((a, b)) => (a, Some(b)),
            None => (s, None),
        };
        let (f1, c1) = pos(a, true)?;
        let (f2, c2) = match b {
            Some(b) => pos(b, false)?,
            None => (0, 0),
        };
        Ok(Key {
            f1,
            c1,
            f2,
            c2,
            flags,
        })
    }
}

/// How `sort` orders lines.
#[derive(Clone, Debug, Default)]
pub struct SortSpec {
    pub keys: Vec<Key>,
    /// Field separator (`-t`); fields are separated by blank runs without one.
    pub sep: Option<Vec<u8>>,
    pub global: Flags,
}

fn is_blank(b: u8) -> bool {
    b == b' ' || b == b'\t'
}

impl SortSpec {
    /// Start of field `f` (1-based): without a separator, a field includes the blanks
    /// before it (POSIX).
    fn field_start(&self, l: &[u8], f: usize) -> usize {
        let mut p = 0;
        for _ in 1..f {
            p = self.field_end(l, p);
            if let Some(sep) = &self.sep {
                if p >= l.len() {
                    return l.len();
                }
                p += sep.len();
            }
        }
        p.min(l.len())
    }

    /// End of the field starting at `p`.
    fn field_end(&self, l: &[u8], p: usize) -> usize {
        match &self.sep {
            Some(sep) => find(l, sep, p.min(l.len())).unwrap_or(l.len()),
            None => {
                let mut q = p;
                while q < l.len() && is_blank(l[q]) {
                    q += 1;
                }
                while q < l.len() && !is_blank(l[q]) {
                    q += 1;
                }
                q
            }
        }
    }

    fn key<'a>(&self, l: &'a [u8], k: &Key, fl: Flags) -> &'a [u8] {
        let mut s = self.field_start(l, k.f1);
        if fl.blanks {
            while s < l.len() && is_blank(l[s]) {
                s += 1;
            }
        }
        s = (s + k.c1 - 1).min(l.len());
        let e = if k.f2 == 0 {
            l.len()
        } else {
            let fs = self.field_start(l, k.f2);
            if k.c2 == 0 {
                self.field_end(l, fs)
            } else {
                let mut fs = fs;
                if fl.blanks {
                    while fs < l.len() && is_blank(l[fs]) {
                        fs += 1;
                    }
                }
                (fs + k.c2).min(l.len())
            }
        };
        if e <= s { &l[s..s] } else { &l[s..e] }
    }

    /// Compares two lines; equal keys compare equal (the sort is stable).
    pub fn compare(&self, a: &[u8], b: &[u8]) -> Ordering {
        if self.keys.is_empty() {
            return cmp_with(a, b, self.global);
        }
        for k in &self.keys {
            let fl = if k.flags.is_set() {
                k.flags
            } else {
                self.global
            };
            let o = cmp_with(self.key(a, k, fl), self.key(b, k, fl), fl);
            if o != Ordering::Equal {
                return o;
            }
        }
        Ordering::Equal
    }
}

fn cmp_with(a: &[u8], b: &[u8], fl: Flags) -> Ordering {
    let o = if fl.numeric {
        numeric(a, b)
    } else if fl.fold {
        a.iter()
            .map(u8::to_ascii_uppercase)
            .cmp(b.iter().map(u8::to_ascii_uppercase))
    } else {
        a.cmp(b)
    };
    if fl.reverse { o.reverse() } else { o }
}

/// Sign, integer digits (no leading zeros), fraction digits (no trailing zeros).
fn number(s: &[u8]) -> (bool, &[u8], &[u8]) {
    let mut i = 0;
    while i < s.len() && (is_blank(s[i]) || s[i] == b'\n') {
        i += 1;
    }
    let neg = s.get(i) == Some(&b'-');
    if neg {
        i += 1;
    }
    let is = i;
    while i < s.len() && s[i].is_ascii_digit() {
        i += 1;
    }
    let mut int = &s[is..i];
    while int.first() == Some(&b'0') {
        int = &int[1..];
    }
    let mut frac: &[u8] = &[];
    if s.get(i) == Some(&b'.') {
        let fs = i + 1;
        let mut j = fs;
        while j < s.len() && s[j].is_ascii_digit() {
            j += 1;
        }
        frac = &s[fs..j];
        while frac.last() == Some(&b'0') {
            frac = &frac[..frac.len() - 1];
        }
    }
    let zero = int.is_empty() && frac.is_empty();
    (neg && !zero, int, frac)
}

/// Exact decimal comparison (`-n`).
pub fn numeric(a: &[u8], b: &[u8]) -> Ordering {
    let (na, ia, fa) = number(a);
    let (nb, ib, fb) = number(b);
    if na != nb {
        return if na {
            Ordering::Less
        } else {
            Ordering::Greater
        };
    }
    let mag = ia
        .len()
        .cmp(&ib.len())
        .then_with(|| ia.cmp(ib))
        .then_with(|| fa.cmp(fb));
    if na { mag.reverse() } else { mag }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn cut(f: impl Fn(&[u8], &List, &mut Vec<u8>), line: &str, list: &str) -> Vec<u8> {
        let mut out = Vec::new();
        f(line.as_bytes(), &List::parse(list).unwrap(), &mut out);
        out
    }

    #[test]
    fn lists() {
        let l = List::parse("1,3-5,7-").unwrap();
        let got: Vec<usize> = (1..10).filter(|&n| l.contains(n)).collect();
        assert_eq!(got, [1, 3, 4, 5, 7, 8, 9]);
        let l = List::parse("-2,2-3").unwrap();
        assert_eq!(l.ranges, [(1, 3)]);
        for bad in ["", "0", "3-1", "a", "1,,2", "-"] {
            assert!(List::parse(bad).is_err(), "{bad}");
        }
        assert_eq!(cut(cut_bytes, "abcdef", "2,4-"), b"bdef");
        assert_eq!(cut(cut_chars, "héllo", "2-3"), "él".as_bytes());
        assert_eq!(cut(cut_bytes, "héllo", "2"), b"\xC3");
        let mut out = Vec::new();
        cut_chars(b"a\xFFb", &List::parse("2-").unwrap(), &mut out);
        assert_eq!(out, b"\xFFb");
        let mut c = List::parse("2").unwrap();
        c.complement = true;
        let mut out = Vec::new();
        cut_chars(b"abc", &c, &mut out);
        assert_eq!(out, b"ac");
    }

    #[test]
    fn fields() {
        let f = |line: &str, d: &str, l: &str, s: bool| -> Option<std::string::String> {
            let mut out = Vec::new();
            cut_fields(
                line.as_bytes(),
                d.as_bytes(),
                &List::parse(l).unwrap(),
                s,
                &mut out,
            )
            .then(|| std::string::String::from_utf8(out).unwrap())
        };
        assert_eq!(f("a:b:c:d", ":", "1,3", false).as_deref(), Some("a:c"));
        assert_eq!(f("a:b:c:d", ":", "3-", false).as_deref(), Some("c:d"));
        assert_eq!(f("a:b", ":", "5", false).as_deref(), Some(""));
        assert_eq!(f("abc", ":", "2", false).as_deref(), Some("abc"));
        assert_eq!(f("abc", ":", "2", true), None);
        assert_eq!(f("a::b", ":", "2,3", false).as_deref(), Some(":b"));
        assert_eq!(f("aéb", "é", "2", false).as_deref(), Some("b"));
    }

    fn sorted(spec: &SortSpec, lines: &[&str]) -> Vec<std::string::String> {
        let mut v: Vec<&str> = lines.to_vec();
        v.sort_by(|a, b| spec.compare(a.as_bytes(), b.as_bytes()));
        v.into_iter().map(std::string::String::from).collect()
    }

    #[test]
    fn keys_and_order() {
        let mut s = SortSpec::default();
        assert_eq!(sorted(&s, &["b", "a", "B"]), ["B", "a", "b"]);
        s.global.fold = true;
        // Stable: "a" before "A" stays as given.
        assert_eq!(sorted(&s, &["b", "a", "A"]), ["a", "A", "b"]);
        let mut s = SortSpec::default();
        s.global.numeric = true;
        assert_eq!(
            sorted(
                &s,
                &["10", "9", "-1", "x", "1.5", "-2.5", "0010", " 3", "-0"]
            ),
            ["-2.5", "-1", "x", "-0", "1.5", " 3", "9", "10", "0010"]
        );
        s.global.reverse = true;
        assert_eq!(sorted(&s, &["1", "3", "2"]), ["3", "2", "1"]);
        let s = SortSpec {
            keys: vec![Key::parse("2,2n").unwrap()],
            sep: Some(b",".to_vec()),
            global: Flags::default(),
        };
        assert_eq!(sorted(&s, &["a,10", "b,9", "c,x"]), ["c,x", "b,9", "a,10"]);
        // Without -t: fields include their leading blanks; -b skips them.
        let s = SortSpec {
            keys: vec![Key::parse("2").unwrap()],
            ..SortSpec::default()
        };
        assert_eq!(sorted(&s, &["x  b", "y a"]), ["x  b", "y a"]);
        let s = SortSpec {
            keys: vec![Key::parse("2b").unwrap()],
            ..SortSpec::default()
        };
        assert_eq!(sorted(&s, &["x  b", "y a"]), ["y a", "x  b"]);
        // Character positions and multiple keys.
        let s = SortSpec {
            keys: vec![Key::parse("1.2,1.2").unwrap(), Key::parse("1r").unwrap()],
            ..SortSpec::default()
        };
        assert_eq!(
            sorted(&s, &["ab", "ba", "cb", "da"]),
            ["da", "ba", "cb", "ab"]
        );
        for bad in ["0", "1.0", "x", "1,2q", ""] {
            assert!(Key::parse(bad).is_err(), "{bad}");
        }
        let k = Key::parse("3.2nr,4.5b").unwrap();
        assert_eq!((k.f1, k.c1, k.f2, k.c2), (3, 2, 4, 5));
        assert!(k.flags.numeric && k.flags.reverse && k.flags.blanks);
    }
}
