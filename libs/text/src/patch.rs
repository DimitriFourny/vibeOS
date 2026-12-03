//! Unified diffs: parsing (one or many files, `diff -u` and `git diff` shapes) and applying
//! hunks to a file's contents.
//!
//! **Applying**: each hunk is first tried exactly where its header says (shifted by the offset
//! the previous hunk was found at), then at increasing distances above and below, never
//! before the end of the previous hunk; its context and removed lines must match exactly (no
//! fuzz). A hunk that matches nowhere fails the whole file: nothing is half-applied. When the
//! hunk's result is found instead, the failure says the patch looks already applied.
//!
//! **Paths** come from untrusted text (the network, a language model): [`target_path`]
//! refuses absolute paths and any `..` component, after the `-p` stripping.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use crate::lines::split_keep;

pub const DEV_NULL: &[u8] = b"/dev/null";

/// Line comparisons one application may spend searching for hunk positions.
pub const MAX_SEARCH: u64 = 200_000_000;

#[derive(Clone, Debug)]
pub struct Hunk {
    pub old_start: usize,
    pub old_len: usize,
    pub new_start: usize,
    pub new_len: usize,
    /// `b' '`, `b'-'` or `b'+'`, and the line with its newline (none: end of file without).
    pub lines: Vec<(u8, Vec<u8>)>,
    /// Line of the `@@` header in the patch (1-based).
    pub line: usize,
}

#[derive(Clone, Debug)]
pub struct FilePatch {
    /// Names from `---` and `+++` (up to a tab), `/dev/null` for a created or deleted file.
    pub old: Vec<u8>,
    pub new: Vec<u8>,
    pub hunks: Vec<Hunk>,
    /// Line of the `---` header (1-based).
    pub line: usize,
}

impl FilePatch {
    pub fn creates(&self) -> bool {
        self.old == DEV_NULL
    }

    pub fn deletes(&self) -> bool {
        self.new == DEV_NULL
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    pub line: usize,
    pub msg: &'static str,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.msg)
    }
}

fn header_name(rest: &[u8]) -> Vec<u8> {
    let mut n = rest;
    while let Some((&b'\n' | &b'\r', r)) = n.split_last() {
        n = r;
    }
    if let Some(t) = n.iter().position(|&b| b == b'\t') {
        n = &n[..t];
    }
    n.to_vec()
}

fn number(s: &[u8], i: &mut usize) -> Option<usize> {
    let start = *i;
    let mut v: usize = 0;
    while let Some(&d) = s.get(*i).filter(|b| b.is_ascii_digit()) {
        v = v.checked_mul(10)?.checked_add((d - b'0') as usize)?;
        *i += 1;
    }
    (*i > start).then_some(v)
}

/// `@@ -a[,b] +c[,d] @@...`
fn hunk_header(l: &[u8]) -> Option<(usize, usize, usize, usize)> {
    let mut i = 3;
    if l.get(i) != Some(&b'-') {
        return None;
    }
    i += 1;
    let a = number(l, &mut i)?;
    let b = if l.get(i) == Some(&b',') {
        i += 1;
        number(l, &mut i)?
    } else {
        1
    };
    if l.get(i..i + 2) != Some(b" +") {
        return None;
    }
    i += 2;
    let c = number(l, &mut i)?;
    let d = if l.get(i) == Some(&b',') {
        i += 1;
        number(l, &mut i)?
    } else {
        1
    };
    if l.get(i..i + 3) != Some(b" @@") {
        return None;
    }
    Some((a, b, c, d))
}

/// Parses every file patch in `text`; lines outside them (mail headers, `diff`/`index`
/// lines, commentary) are skipped.
pub fn parse(text: &[u8]) -> Result<Vec<FilePatch>, ParseError> {
    let lines: Vec<&[u8]> = split_keep(text).collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let l = lines[i];
        if l.starts_with(b"--- ") && lines.get(i + 1).is_some_and(|n| n.starts_with(b"+++ ")) {
            let mut fp = FilePatch {
                old: header_name(&l[4..]),
                new: header_name(&lines[i + 1][4..]),
                hunks: Vec::new(),
                line: i + 1,
            };
            i += 2;
            while i < lines.len() && lines[i].starts_with(b"@@ ") {
                let h = parse_hunk(&lines, &mut i)?;
                fp.hunks.push(h);
            }
            if fp.hunks.is_empty() {
                return Err(ParseError {
                    line: fp.line,
                    msg: "file header without hunks",
                });
            }
            out.push(fp);
        } else if l.starts_with(b"@@ ") && hunk_header(l).is_some() {
            return Err(ParseError {
                line: i + 1,
                msg: "hunk without ---/+++ file header",
            });
        } else {
            i += 1;
        }
    }
    Ok(out)
}

fn parse_hunk(lines: &[&[u8]], i: &mut usize) -> Result<Hunk, ParseError> {
    let at = *i + 1;
    let err = |line, msg| ParseError { line, msg };
    let (os, ol, ns, nl) = hunk_header(lines[*i]).ok_or(err(at, "malformed @@ header"))?;
    *i += 1;
    let mut h = Hunk {
        old_start: os,
        old_len: ol,
        new_start: ns,
        new_len: nl,
        lines: Vec::new(),
        line: at,
    };
    let (mut o, mut n) = (0, 0);
    while o < ol || n < nl {
        let Some(&l) = lines.get(*i) else {
            return Err(err(at, "hunk ends early (truncated patch?)"));
        };
        let (kind, text): (u8, &[u8]) = match l.first() {
            // Some editors strip the space of an empty context line.
            Some(b'\n') | Some(b'\r') => (b' ', l),
            Some(&k @ (b' ' | b'-' | b'+')) => (k, &l[1..]),
            Some(b'\\') => {
                strip_newline(&mut h);
                *i += 1;
                continue;
            }
            _ => return Err(err(*i + 1, "unexpected line inside a hunk")),
        };
        match kind {
            b' ' => {
                o += 1;
                n += 1;
            }
            b'-' => o += 1,
            _ => n += 1,
        }
        if o > ol || n > nl {
            return Err(err(*i + 1, "hunk longer than its @@ header says"));
        }
        let mut t = text.to_vec();
        if t.last() != Some(&b'\n') {
            // The patch text itself ends without a newline.
            t.push(b'\n');
        }
        h.lines.push((kind, t));
        *i += 1;
    }
    if lines.get(*i).is_some_and(|l| l.first() == Some(&b'\\')) {
        strip_newline(&mut h);
        *i += 1;
    }
    Ok(h)
}

fn strip_newline(h: &mut Hunk) {
    if let Some((_, t)) = h.lines.last_mut()
        && t.last() == Some(&b'\n')
    {
        t.pop();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathError {
    Empty,
    Absolute,
    DotDot,
    /// Fewer leading components than `-p` asks to strip.
    TooShort,
    NotUtf8,
}

impl fmt::Display for PathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            PathError::Empty => "empty file name",
            PathError::Absolute => "absolute file name refused",
            PathError::DotDot => "file name with '..' refused",
            PathError::TooShort => "file name has fewer components than -p strips",
            PathError::NotUtf8 => "file name is not UTF-8",
        })
    }
}

/// The relative path a patch name designates: `strip` leading components removed (`None`:
/// the base name, as patch does without `-p`), `.` components and repeated slashes dropped.
/// Absolute paths and `..` components are refused: the result stays below the working
/// directory.
pub fn target_path(name: &[u8], strip: Option<usize>) -> Result<String, PathError> {
    let s = core::str::from_utf8(name).map_err(|_| PathError::NotUtf8)?;
    if s.contains('\0') {
        return Err(PathError::NotUtf8);
    }
    let rest = match strip {
        None => s.rsplit('/').next().unwrap_or(""),
        Some(n) => {
            let mut r = s;
            for _ in 0..n {
                let i = r.find('/').ok_or(PathError::TooShort)?;
                r = r[i + 1..].trim_start_matches('/');
            }
            r
        }
    };
    if rest.starts_with('/') {
        return Err(PathError::Absolute);
    }
    let mut out = String::new();
    for c in rest.split('/') {
        match c {
            "" | "." => {}
            ".." => return Err(PathError::DotDot),
            c => {
                if !out.is_empty() {
                    out.push('/');
                }
                out.push_str(c);
            }
        }
    }
    if out.is_empty() {
        return Err(PathError::Empty);
    }
    Ok(out)
}

/// Where a hunk went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placed {
    /// 1-based hunk number.
    pub hunk: usize,
    /// 1-based line it applied at.
    pub at: usize,
    /// Lines away from where its header said.
    pub offset: isize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApplyError {
    /// Hunk (1-based) matched nowhere; `line` is where it was expected (1-based).
    Failed {
        hunk: usize,
        line: usize,
        already_applied: bool,
    },
    /// The position search took too long (degenerate input).
    TooExpensive { hunk: usize },
}

impl fmt::Display for ApplyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            ApplyError::Failed {
                hunk,
                line,
                already_applied,
            } => {
                write!(f, "hunk #{hunk} FAILED at line {line}")?;
                if already_applied {
                    f.write_str(" (its result is already there: applied before? try -R to undo)")?;
                }
                Ok(())
            }
            ApplyError::TooExpensive { hunk } => {
                write!(f, "hunk #{hunk}: position search too expensive")
            }
        }
    }
}

/// Applies `hunks` (reversed: `+` and `-` swapped) to `content`.
pub fn apply(
    content: &[u8],
    hunks: &[Hunk],
    reverse: bool,
) -> Result<(Vec<u8>, Vec<Placed>), ApplyError> {
    let file: Vec<&[u8]> = split_keep(content).collect();
    let mut out = Vec::with_capacity(content.len());
    let mut placed = Vec::new();
    let mut cursor = 0usize;
    let mut delta: isize = 0;
    let mut budget = MAX_SEARCH;
    for (k, h) in hunks.iter().enumerate() {
        let no = k + 1;
        let (del, add) = if reverse { (b'+', b'-') } else { (b'-', b'+') };
        let old: Vec<&[u8]> = h
            .lines
            .iter()
            .filter(|(t, _)| *t == b' ' || *t == del)
            .map(|(_, l)| &l[..])
            .collect();
        let new: Vec<&[u8]> = h
            .lines
            .iter()
            .filter(|(t, _)| *t == b' ' || *t == add)
            .map(|(_, l)| &l[..])
            .collect();
        let (start, len) = if reverse {
            (h.new_start, h.new_len)
        } else {
            (h.old_start, h.old_len)
        };
        let base = if len == 0 {
            start
        } else {
            start.saturating_sub(1)
        } as isize;
        let expected = base + delta;
        let pos = match find(&file, &old, expected, cursor, &mut budget) {
            Ok(Some(p)) => p,
            Ok(None) => {
                let mut b2 = MAX_SEARCH / 4;
                let already = !new.is_empty()
                    && !old.is_empty()
                    && matches!(find(&file, &new, expected, cursor, &mut b2), Ok(Some(_)));
                return Err(ApplyError::Failed {
                    hunk: no,
                    line: expected.max(0) as usize + 1,
                    already_applied: already,
                });
            }
            Err(()) => return Err(ApplyError::TooExpensive { hunk: no }),
        };
        for l in &file[cursor..pos] {
            out.extend_from_slice(l);
        }
        for l in &new {
            out.extend_from_slice(l);
        }
        cursor = pos + old.len();
        delta = pos as isize - base;
        placed.push(Placed {
            hunk: no,
            at: pos + 1,
            offset: delta,
        });
    }
    for l in &file[cursor..] {
        out.extend_from_slice(l);
    }
    Ok((out, placed))
}

/// The nearest position at or after `min` where `want` matches, searching outward from
/// `expected`.
fn find(
    file: &[&[u8]],
    want: &[&[u8]],
    expected: isize,
    min: usize,
    budget: &mut u64,
) -> Result<Option<usize>, ()> {
    if file.len() < want.len() || min > file.len() - want.len() {
        return Ok(None);
    }
    let max = file.len() - want.len();
    let matches_at = |p: usize, budget: &mut u64| -> Result<bool, ()> {
        for (i, w) in want.iter().enumerate() {
            if *budget == 0 {
                return Err(());
            }
            *budget -= 1;
            if file[p + i] != *w {
                return Ok(false);
            }
        }
        Ok(true)
    };
    if want.is_empty() {
        // Pure insertion: only where the header says.
        let p = expected.clamp(min as isize, max as isize) as usize;
        return Ok((expected >= min as isize && expected <= max as isize).then_some(p));
    }
    let e = expected.clamp(min as isize, max as isize);
    let mut d: isize = 0;
    loop {
        let up = e - d;
        let down = e + d;
        let up_ok = up >= min as isize;
        let down_ok = down <= max as isize;
        if !up_ok && !down_ok {
            return Ok(None);
        }
        if up_ok && matches_at(up as usize, budget)? {
            return Ok(Some(up as usize));
        }
        if d > 0 && down_ok && matches_at(down as usize, budget)? {
            return Ok(Some(down as usize));
        }
        d += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::{self, MAX_WORK};
    use alloc::vec;

    fn diff(a: &[u8], b: &[u8], ctx: usize) -> Vec<u8> {
        let mut out = Vec::new();
        diff::unified(b"a/f", b"b/f", a, b, ctx, MAX_WORK, &mut out).unwrap();
        out
    }

    fn roundtrip(a: &[u8], b: &[u8], ctx: usize) {
        let d = diff(a, b, ctx);
        if a == b {
            assert!(d.is_empty());
            return;
        }
        let ps = parse(&d).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&d)));
        assert_eq!(ps.len(), 1);
        let (got, _) = apply(a, &ps[0].hunks, false)
            .unwrap_or_else(|e| panic!("{e}\n{}", String::from_utf8_lossy(&d)));
        assert_eq!(got, b, "forward\n{}", String::from_utf8_lossy(&d));
        let (back, _) = apply(b, &ps[0].hunks, true).unwrap();
        assert_eq!(back, a, "reverse");
    }

    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
    }

    fn random_text(r: &mut Rng, lines: usize) -> Vec<u8> {
        let mut t = Vec::new();
        for _ in 0..lines {
            // Few distinct lines: lots of ambiguous matches.
            let w = [&b"a"[..], b"b", b"c", b"dd", b"", b"\xFF\x00"][r.below(6) as usize];
            t.extend_from_slice(w);
            t.push(b'\n');
        }
        if r.below(4) == 0 {
            t.pop();
        }
        t
    }

    fn edit(r: &mut Rng, a: &[u8]) -> Vec<u8> {
        let mut lines: Vec<Vec<u8>> = split_keep(a).map(|l| l.to_vec()).collect();
        for _ in 0..r.below(6) {
            let n = lines.len() as u64;
            match r.below(4) {
                0 if n > 0 => {
                    lines.remove(r.below(n) as usize);
                }
                1 => lines.insert(r.below(n + 1) as usize, b"new\n".to_vec()),
                2 if n > 0 => lines[r.below(n) as usize] = b"changed\n".to_vec(),
                _ => {}
            }
        }
        let mut out: Vec<u8> = lines.concat();
        // Keep a missing final newline missing (or toggle it sometimes).
        if r.below(5) == 0 {
            if out.last() == Some(&b'\n') {
                out.pop();
            } else {
                out.push(b'\n');
            }
        }
        out
    }

    #[test]
    fn roundtrips_over_generated_edits() {
        let mut r = Rng(0x1234_5678_9ABC_DEF1);
        for i in 0..3000 {
            let a = random_text(&mut r, i % 40);
            let b = edit(&mut r, &a);
            roundtrip(&a, &b, [3, 0, 1][i % 3]);
        }
    }

    #[test]
    fn offsets_and_failures() {
        let a: Vec<u8> = (1..=30)
            .flat_map(|i| std::format!("line {i}\n").into_bytes())
            .collect();
        let b = String::from_utf8(a.clone())
            .unwrap()
            .replace("line 20\n", "line twenty\n")
            .into_bytes();
        let d = diff(&a, &b, 3);
        let ps = parse(&d).unwrap();
        // The file gained 4 lines at the top since the diff was made.
        let mut shifted = b"x\ny\nz\nw\n".to_vec();
        shifted.extend_from_slice(&a);
        let (got, placed) = apply(&shifted, &ps[0].hunks, false).unwrap();
        assert_eq!(&got[8..], &b[..]);
        assert_eq!(placed[0].offset, 4);
        // Already applied.
        let e = apply(&b, &ps[0].hunks, false).unwrap_err();
        assert_eq!(
            e,
            ApplyError::Failed {
                hunk: 1,
                line: 17,
                already_applied: true
            }
        );
        // Context changed: fails.
        let other = String::from_utf8(a.clone())
            .unwrap()
            .replace("line 19\n", "LINE\n");
        assert!(matches!(
            apply(other.as_bytes(), &ps[0].hunks, false),
            Err(ApplyError::Failed {
                already_applied: false,
                ..
            })
        ));
    }

    #[test]
    fn parse_shapes() {
        let git = b"diff --git a/x.txt b/x.txt\nindex 1..2 100644\n--- a/x.txt\n+++ b/x.txt\n@@ -1,2 +1,2 @@\n a\n-b\n+c\n--- /dev/null\n+++ b/new.txt\t2024-01-01\n@@ -0,0 +1 @@\n+hello\n\\ No newline at end of file\n";
        let ps = parse(git).unwrap();
        assert_eq!(ps.len(), 2);
        assert_eq!(ps[0].old, b"a/x.txt");
        assert!(ps[1].creates() && !ps[1].deletes());
        assert_eq!(ps[1].new, b"b/new.txt");
        assert_eq!(ps[1].hunks[0].lines, vec![(b'+', b"hello".to_vec())]);
        let (out, _) = apply(b"", &ps[1].hunks, false).unwrap();
        assert_eq!(out, b"hello");
        // Empty context line without its space; header counts omitted.
        let p = b"--- f\n+++ f\n@@ -1,3 +1,3 @@\n a\n\n-b\n+c\n";
        let ps = parse(p).unwrap();
        let (out, _) = apply(b"a\n\nb\n", &ps[0].hunks, false).unwrap();
        assert_eq!(out, b"a\n\nc\n");
        for (bad, msg) in [
            (
                &b"@@ -1 +1 @@\n-a\n+b\n"[..],
                "hunk without ---/+++ file header",
            ),
            (
                b"--- a\n+++ b\n@@ -1,3 +1,3 @@\n a\n",
                "hunk ends early (truncated patch?)",
            ),
            (
                b"--- a\n+++ b\n@@ -1 +1 @@\n-a\n-b\n+c\n",
                "hunk longer than its @@ header says",
            ),
            (
                b"--- a\n+++ b\n@@ -1 +1 @@\n*a\n",
                "unexpected line inside a hunk",
            ),
            (b"--- a\n+++ b\nno hunk\n", "file header without hunks"),
        ] {
            assert_eq!(parse(bad).unwrap_err().msg, msg);
        }
        // Text without any patch: nothing.
        assert!(parse(b"hello\nworld\n").unwrap().is_empty());
    }

    #[test]
    fn paths() {
        assert_eq!(target_path(b"a/b/c.txt", Some(1)).unwrap(), "b/c.txt");
        assert_eq!(target_path(b"a/b/c.txt", None).unwrap(), "c.txt");
        assert_eq!(target_path(b"a//b/./c", Some(1)).unwrap(), "b/c");
        assert_eq!(target_path(b"x", Some(0)).unwrap(), "x");
        assert_eq!(
            target_path(b"/etc/passwd", Some(0)),
            Err(PathError::Absolute)
        );
        assert_eq!(target_path(b"/etc/passwd", Some(1)).unwrap(), "etc/passwd");
        assert_eq!(target_path(b"a/../../x", Some(1)), Err(PathError::DotDot));
        assert_eq!(target_path(b"../x", Some(0)), Err(PathError::DotDot));
        assert_eq!(target_path(b"a/..", None), Err(PathError::DotDot));
        assert_eq!(target_path(b"x", Some(1)), Err(PathError::TooShort));
        assert_eq!(target_path(b"a/", Some(1)), Err(PathError::Empty));
        assert_eq!(target_path(b"a/\xFF", Some(1)), Err(PathError::NotUtf8));
        assert_eq!(target_path(b"a/.", Some(1)), Err(PathError::Empty));
    }
}
