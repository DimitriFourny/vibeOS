//! Line diffs: Myers' O(ND) algorithm in linear space (the "middle snake" divide and
//! conquer), and the unified output format.
//!
//! Lines are compared with their newline, so a last line without one differs from the same
//! text with one (shown with `\ No newline at end of file`). Lines are interned to numbers
//! first (one hash table over both files), and the common prefix and suffix are trimmed at
//! every level.
//!
//! **Bounds**: memory is O(lines of A + lines of B) whatever the edit distance. Time is
//! O((N + M) * D) and capped by `max_work` (counted as diagonal steps plus matched lines):
//! once the cap is reached, each region still to examine is reported as a whole replacement
//! (all of A's lines removed, all of B's added, after trimming its common ends). The result is
//! then still a correct diff — applying it turns A into B — just not a minimal one, and
//! [`Diff::approximate`] says so.

use alloc::vec::Vec;
use core::ops::Range;

use crate::lines::{push_u64, split_keep};

/// Default work cap: a few tenths of a second on the target.
pub const MAX_WORK: u64 = 20_000_000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    /// An allocation the inputs need could not be made.
    OutOfMemory,
}

/// A replaced region: `a` lines of A become `b` lines of B (either may be empty).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Change {
    pub a: Range<usize>,
    pub b: Range<usize>,
}

#[derive(Debug, Default)]
pub struct Diff {
    pub changes: Vec<Change>,
    /// The work cap was reached: correct, but maybe not minimal.
    pub approximate: bool,
}

fn vec_try<T: Clone>(n: usize, v: T) -> Result<Vec<T>, Error> {
    let mut out = Vec::new();
    out.try_reserve_exact(n).map_err(|_| Error::OutOfMemory)?;
    out.resize(n, v);
    Ok(out)
}

fn hash(s: &[u8]) -> u64 {
    // FNV-1a: lines are not adversarial for correctness (equal hashes are compared).
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in s {
        h ^= b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

/// Numbers lines so that equal lines get equal numbers.
fn intern(a: &[&[u8]], b: &[&[u8]]) -> Result<(Vec<u32>, Vec<u32>), Error> {
    let total = a.len() + b.len();
    let size = (total * 2 + 16).next_power_of_two();
    // Slot: index + 1 into `uniq` (0 = empty).
    let mut table: Vec<u32> = vec_try(size, 0)?;
    let mut uniq: Vec<(u64, &[u8])> = Vec::new();
    let mut ia = vec_try(a.len(), 0u32)?;
    let mut ib = vec_try(b.len(), 0u32)?;
    for (k, l) in a.iter().chain(b.iter()).enumerate() {
        let h = hash(l);
        let mut i = (h as usize) & (size - 1);
        let id = loop {
            let s = table[i];
            if s == 0 {
                uniq.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
                uniq.push((h, l));
                table[i] = uniq.len() as u32;
                break uniq.len() as u32 - 1;
            }
            let (uh, ul) = uniq[s as usize - 1];
            if uh == h && ul == *l {
                break s - 1;
            }
            i = (i + 1) & (size - 1);
        };
        if k < a.len() {
            ia[k] = id;
        } else {
            ib[k - a.len()] = id;
        }
    }
    Ok((ia, ib))
}

struct Myers<'a> {
    a: &'a [u32],
    b: &'a [u32],
    ca: Vec<bool>,
    cb: Vec<bool>,
    vf: Vec<isize>,
    vb: Vec<isize>,
    work: u64,
    max_work: u64,
    approximate: bool,
}

impl Myers<'_> {
    fn compare(&mut self, mut a0: usize, mut a1: usize, mut b0: usize, mut b1: usize) {
        while a0 < a1 && b0 < b1 && self.a[a0] == self.b[b0] {
            a0 += 1;
            b0 += 1;
        }
        while a1 > a0 && b1 > b0 && self.a[a1 - 1] == self.b[b1 - 1] {
            a1 -= 1;
            b1 -= 1;
        }
        self.work += (a1 - a0 + b1 - b0) as u64 / 64 + 1;
        if a0 == a1 || b0 == b1 || self.work > self.max_work {
            if a0 != a1 && b0 != b1 {
                self.approximate = true;
            }
            self.ca[a0..a1].fill(true);
            self.cb[b0..b1].fill(true);
            return;
        }
        match self.middle(a0, a1, b0, b1) {
            Some((x, y)) => {
                self.compare(a0, x, b0, y);
                self.compare(x, a1, y, b1);
            }
            None => {
                self.approximate = true;
                self.ca[a0..a1].fill(true);
                self.cb[b0..b1].fill(true);
            }
        }
    }

    /// A point on an optimal path through the box, splitting it into two boxes of smaller
    /// edit distance (the start of the middle snake); `None` past the work cap.
    fn middle(&mut self, a0: usize, a1: usize, b0: usize, b1: usize) -> Option<(usize, usize)> {
        let (a, b) = (&self.a[a0..a1], &self.b[b0..b1]);
        let (n, m) = (a.len() as isize, b.len() as isize);
        let delta = n - m;
        let odd = delta & 1 != 0;
        let max_d = (n + m + 1) / 2;
        let off = max_d + 1;
        let (vf, vb) = (&mut self.vf, &mut self.vb);
        vf[(off + 1) as usize] = 0;
        vb[(off + 1) as usize] = 0;
        for d in 0..=max_d {
            let mut k = -d;
            while k <= d {
                let i = (off + k) as usize;
                let mut x = if k == -d || (k != d && vf[i - 1] < vf[i + 1]) {
                    vf[i + 1]
                } else {
                    vf[i - 1] + 1
                };
                let mut y = x - k;
                let (x0, y0) = (x, y);
                while x < n && y < m && a[x as usize] == b[y as usize] {
                    x += 1;
                    y += 1;
                }
                self.work += (x - x0) as u64 + 1;
                vf[i] = x;
                let c = delta - k;
                if odd && c > -d && c < d && x + vb[(off + c) as usize] >= n {
                    return Some((a0 + x0 as usize, b0 + y0 as usize));
                }
                k += 2;
            }
            let mut c = -d;
            while c <= d {
                let i = (off + c) as usize;
                let mut x = if c == -d || (c != d && vb[i - 1] < vb[i + 1]) {
                    vb[i + 1]
                } else {
                    vb[i - 1] + 1
                };
                let mut y = x - c;
                let x0 = x;
                while x < n && y < m && a[(n - x - 1) as usize] == b[(m - y - 1) as usize] {
                    x += 1;
                    y += 1;
                }
                self.work += (x - x0) as u64 + 1;
                vb[i] = x;
                let k = delta - c;
                if !odd && k >= -d && k <= d && x + vf[(off + k) as usize] >= n {
                    return Some((a0 + (n - x) as usize, b0 + (m - y) as usize));
                }
                c += 2;
            }
            if self.work > self.max_work {
                return None;
            }
        }
        None
    }
}

/// The changes turning lines `a` into lines `b`.
pub fn diff_lines(a: &[&[u8]], b: &[&[u8]], max_work: u64) -> Result<Diff, Error> {
    let (ia, ib) = intern(a, b)?;
    let max_d = (a.len() + b.len()).div_ceil(2) + 1;
    let mut my = Myers {
        a: &ia,
        b: &ib,
        ca: vec_try(a.len(), false)?,
        cb: vec_try(b.len(), false)?,
        vf: vec_try(2 * max_d + 3, 0isize)?,
        vb: vec_try(2 * max_d + 3, 0isize)?,
        work: 0,
        max_work,
        approximate: false,
    };
    my.compare(0, a.len(), 0, b.len());
    let (n, m) = (a.len(), b.len());
    let mut changes = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n || j < m {
        if i < n && j < m && !my.ca[i] && !my.cb[j] {
            i += 1;
            j += 1;
            continue;
        }
        let (si, sj) = (i, j);
        while i < n && my.ca[i] {
            i += 1;
        }
        while j < m && my.cb[j] {
            j += 1;
        }
        changes.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
        changes.push(Change { a: si..i, b: sj..j });
    }
    Ok(Diff {
        changes,
        approximate: my.approximate,
    })
}

/// Splits a text into lines with their newlines.
pub fn lines_of(text: &[u8]) -> Result<Vec<&[u8]>, Error> {
    let n = text.iter().filter(|&&b| b == b'\n').count() + 1;
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|_| Error::OutOfMemory)?;
    v.extend(split_keep(text));
    Ok(v)
}

fn push_range(out: &mut Vec<u8>, start: usize, len: usize) {
    push_u64(out, if len == 0 { start } else { start + 1 } as u64);
    if len != 1 {
        out.push(b',');
        push_u64(out, len as u64);
    }
}

fn push_line(out: &mut Vec<u8>, prefix: u8, l: &[u8]) {
    out.push(prefix);
    out.extend_from_slice(l);
    if l.last() != Some(&b'\n') {
        out.extend_from_slice(b"\n\\ No newline at end of file\n");
    }
}

/// The unified diff of two texts (`---`/`+++` headers naming them, `@@` hunks with
/// `context` lines around changes), appended to `out`. Returns the diff (no changes: nothing
/// is written).
pub fn unified(
    a_name: &[u8],
    b_name: &[u8],
    a_text: &[u8],
    b_text: &[u8],
    context: usize,
    max_work: u64,
    out: &mut Vec<u8>,
) -> Result<Diff, Error> {
    if a_text == b_text {
        return Ok(Diff::default());
    }
    let a = lines_of(a_text)?;
    let b = lines_of(b_text)?;
    let d = diff_lines(&a, &b, max_work)?;
    write_unified(a_name, b_name, &a, &b, &d.changes, context, out);
    Ok(d)
}

/// Writes changes between line lists as a unified diff.
pub fn write_unified(
    a_name: &[u8],
    b_name: &[u8],
    a: &[&[u8]],
    b: &[&[u8]],
    changes: &[Change],
    context: usize,
    out: &mut Vec<u8>,
) {
    if changes.is_empty() {
        return;
    }
    out.extend_from_slice(b"--- ");
    out.extend_from_slice(a_name);
    out.extend_from_slice(b"\n+++ ");
    out.extend_from_slice(b_name);
    out.push(b'\n');
    let mut i = 0;
    while i < changes.len() {
        let mut j = i;
        while j + 1 < changes.len() && changes[j + 1].a.start - changes[j].a.end <= 2 * context {
            j += 1;
        }
        let (first, last) = (&changes[i], &changes[j]);
        let a_lo = first.a.start.saturating_sub(context);
        let a_hi = (last.a.end + context).min(a.len());
        let b_lo = first.b.start - (first.a.start - a_lo);
        let b_hi = last.b.end + (a_hi - last.a.end);
        out.extend_from_slice(b"@@ -");
        push_range(out, a_lo, a_hi - a_lo);
        out.extend_from_slice(b" +");
        push_range(out, b_lo, b_hi - b_lo);
        out.extend_from_slice(b" @@\n");
        let mut pos = a_lo;
        for c in &changes[i..=j] {
            for l in &a[pos..c.a.start] {
                push_line(out, b' ', l);
            }
            for l in &a[c.a.clone()] {
                push_line(out, b'-', l);
            }
            for l in &b[c.b.clone()] {
                push_line(out, b'+', l);
            }
            pos = c.a.end;
        }
        for l in &a[pos..a_hi] {
            push_line(out, b' ', l);
        }
        i = j + 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::String;

    fn ud(a: &str, b: &str) -> String {
        let mut out = Vec::new();
        unified(
            b"a",
            b"b",
            a.as_bytes(),
            b.as_bytes(),
            3,
            MAX_WORK,
            &mut out,
        )
        .unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn unified_shape() {
        assert_eq!(ud("x\n", "x\n"), "");
        assert_eq!(
            ud("a\nb\nc\n", "a\nB\nc\n"),
            "--- a\n+++ b\n@@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n"
        );
        assert_eq!(ud("", "new\n"), "--- a\n+++ b\n@@ -0,0 +1 @@\n+new\n");
        assert_eq!(ud("old\n", ""), "--- a\n+++ b\n@@ -1 +0,0 @@\n-old\n");
        assert_eq!(
            ud("a\nb", "a\nb\n"),
            "--- a\n+++ b\n@@ -1,2 +1,2 @@\n a\n-b\n\\ No newline at end of file\n+b\n"
        );
        // Two hunks when changes are more than 6 lines apart; one when 6.
        let a: String = (1..=20).map(|i| std::format!("{i}\n")).collect();
        let b = a
            .replacen("\n2\n", "\ntwo\n", 1)
            .replace("\n18\n", "\neighteen\n");
        let d = ud(&a, &b);
        assert_eq!(d.matches("@@ -").count(), 2, "{d}");
        assert!(
            d.contains("@@ -1,5 +1,5 @@\n 1\n-2\n+two\n 3\n 4\n 5\n"),
            "{d}"
        );
        assert!(d.contains("@@ -15,6 +15,6 @@\n"), "{d}");
        let b = a.replace("\n2\n", "\ntwo\n").replace("\n9\n", "\nnine\n");
        assert_eq!(ud(&a, &b).matches("@@ -").count(), 1);
    }

    #[test]
    fn minimal_and_bounded() {
        let a: Vec<&[u8]> = [&b"a"[..], b"b", b"c", b"a", b"b", b"b", b"a"].to_vec();
        let b: Vec<&[u8]> = [&b"c"[..], b"b", b"a", b"b", b"a", b"c"].to_vec();
        let d = diff_lines(&a, &b, MAX_WORK).unwrap();
        let cost: usize = d.changes.iter().map(|c| c.a.len() + c.b.len()).sum();
        assert_eq!(cost, 5); // the paper's example: D = 5
        assert!(!d.approximate);
        // Completely different big inputs with a tiny cap: whole replacement, flagged.
        let x: Vec<std::vec::Vec<u8>> = (0..1000)
            .map(|i| std::format!("x{i}\n").into_bytes())
            .collect();
        let y: Vec<std::vec::Vec<u8>> = (0..1000)
            .map(|i| std::format!("y{i}\n").into_bytes())
            .collect();
        let mut xa: Vec<&[u8]> = x.iter().map(|v| &v[..]).collect();
        let mut ya: Vec<&[u8]> = y.iter().map(|v| &v[..]).collect();
        xa.insert(500, b"same\n");
        ya.insert(500, b"same\n");
        let d = diff_lines(&xa, &ya, 10_000).unwrap();
        assert!(d.approximate);
        let d2 = diff_lines(&xa, &ya, MAX_WORK).unwrap();
        assert!(!d2.approximate);
        assert_eq!(d2.changes.len(), 2);
    }
}
