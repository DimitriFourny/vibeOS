//! [`RowIndex`]: the visual rows of a text area (wrapped lines, or one row per line without
//! wrap) with their logical line numbers, kept up to date by local edits.
//!
//! Rows tile the text: `rows[k].next == rows[k + 1].start` and the last row's `next` is the
//! text length. Lookups by byte offset or line number are binary searches (O(log n)).
//!
//! An edit replaces the rows of the paragraphs it touched and shifts every later row by the
//! byte and line delta. That shift is **lazy**: the rows from `from` onwards are stored
//! without the pending `(d_off, d_line)` and corrected on read, so typing at one place costs
//! O(1) instead of touching all following rows; moving the edit point settles only the rows
//! in between (a gap buffer for the index).

use alloc::vec::Vec;

/// One visual row: bytes `start..end` are drawn, `next` is where the following row starts
/// (after the newline or the spaces it was broken at), `line` is the 0-based logical line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Row {
    pub start: u32,
    pub end: u32,
    pub next: u32,
    pub line: u32,
}

impl Row {
    fn shifted(self, d_off: i64, d_line: i64) -> Row {
        Row {
            start: (self.start as i64 + d_off) as u32,
            end: (self.end as i64 + d_off) as u32,
            next: (self.next as i64 + d_off) as u32,
            line: (self.line as i64 + d_line) as u32,
        }
    }
}

#[derive(Default)]
pub(crate) struct RowIndex {
    rows: Vec<Row>,
    /// Rows at `from..` are stored without the pending shift.
    from: usize,
    d_off: i64,
    d_line: i64,
}

impl RowIndex {
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Replaces everything (rows in final coordinates).
    pub fn set(&mut self, rows: &mut Vec<Row>) {
        core::mem::swap(&mut self.rows, rows);
        rows.clear();
        self.from = self.rows.len();
        self.d_off = 0;
        self.d_line = 0;
    }

    #[inline]
    pub fn get(&self, k: usize) -> Row {
        let r = self.rows[k];
        if k >= self.from {
            r.shifted(self.d_off, self.d_line)
        } else {
            r
        }
    }

    pub fn last(&self) -> Row {
        self.get(self.rows.len() - 1)
    }

    /// Number of logical lines.
    pub fn lines(&self) -> usize {
        if self.rows.is_empty() {
            1
        } else {
            self.last().line as usize + 1
        }
    }

    /// The row holding byte `pos`: the last row starting at or before it.
    pub fn row_of_offset(&self, pos: usize) -> usize {
        // Stored values may sit below their shift (wrapped): undo it with the same u32 math.
        let (from, d) = (self.from, self.d_off);
        let k = self.part(|k, r| ((r.start as i64 + if k >= from { d } else { 0 }) as u32 as usize) <= pos);
        k.saturating_sub(1)
    }

    /// The first row of logical line `line` (clamped to the last row).
    pub fn row_of_line(&self, line: usize) -> usize {
        let (from, d) = (self.from, self.d_line);
        let k = self.part(|k, r| ((r.line as i64 + if k >= from { d } else { 0 }) as u32 as usize) < line);
        k.min(self.rows.len().saturating_sub(1))
    }

    /// `partition_point` with the row index available to the predicate.
    fn part(&self, pred: impl Fn(usize, &Row) -> bool) -> usize {
        let (mut lo, mut hi) = (0usize, self.rows.len());
        while lo < hi {
            let mid = (lo + hi) / 2;
            if pred(mid, &self.rows[mid]) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// Moves the boundary of the lazy shift to `at`: rows before it become exact, rows from
    /// it on carry the pending shift.
    fn settle(&mut self, at: usize) {
        let (d_off, d_line) = (self.d_off, self.d_line);
        if d_off == 0 && d_line == 0 {
            self.from = at;
            return;
        }
        if self.from < at {
            for r in &mut self.rows[self.from..at] {
                *r = r.shifted(d_off, d_line);
            }
        } else {
            for r in &mut self.rows[at..self.from] {
                *r = r.shifted(-d_off, -d_line);
            }
        }
        self.from = at;
    }

    /// Replaces rows `first..last` with `new` (final coordinates) and shifts every later row
    /// by `d_off` bytes and `d_line` lines.
    pub fn replace(&mut self, first: usize, last: usize, new: &[Row], d_off: i64, d_line: i64) {
        self.settle(last);
        let n = last - first;
        if n == new.len() {
            self.rows[first..last].copy_from_slice(new);
        } else {
            self.rows.splice(first..last, new.iter().copied());
        }
        self.from = first + new.len();
        self.d_off += d_off;
        self.d_line += d_line;
        if self.from >= self.rows.len() {
            self.d_off = 0;
            self.d_line = 0;
        }
    }

    /// Bytes of memory held (for measurements).
    pub fn heap_bytes(&self) -> usize {
        self.rows.capacity() * core::mem::size_of::<Row>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn rows_of(text: &str) -> Vec<Row> {
        let mut v = Vec::new();
        let mut start = 0;
        let mut line = 0;
        loop {
            let e = text[start..].find('\n').map_or(text.len(), |i| start + i);
            let next = if e < text.len() { e + 1 } else { e };
            v.push(Row { start: start as u32, end: e as u32, next: next as u32, line });
            if e >= text.len() {
                break;
            }
            start = next;
            line += 1;
        }
        v
    }

    fn check(ix: &RowIndex, text: &str) {
        let want = rows_of(text);
        assert_eq!(ix.len(), want.len(), "{text:?}");
        for (k, w) in want.iter().enumerate() {
            assert_eq!(ix.get(k), *w, "row {k} of {text:?}");
        }
        for p in 0..=text.len() {
            let k = ix.row_of_offset(p);
            let r = ix.get(k);
            assert!(r.start as usize <= p && (p < r.next as usize || k + 1 == ix.len()), "{p} -> {k}");
        }
        for l in 0..ix.lines() {
            assert_eq!(ix.get(ix.row_of_line(l)).line as usize, l);
        }
    }

    /// Applies `text[a..b] = s` to both a String and the index (by re-splitting the touched
    /// paragraphs, as the text area does).
    fn edit(ix: &mut RowIndex, text: &mut String, a: usize, b: usize, s: &str) {
        let ps = text[..a].rfind('\n').map_or(0, |i| i + 1);
        let old_pe = text[b..].find('\n').map_or(text.len(), |i| b + i);
        let first = ix.row_of_offset(ps);
        let last = ix.row_of_offset(old_pe) + 1;
        let line0 = ix.get(first).line;
        let old_lines = ix.get(last - 1).line - line0;
        text.replace_range(a..b, s);
        let delta = s.len() as i64 - (b - a) as i64;
        let new_pe = (old_pe as i64 + delta) as usize;
        let mut new: Vec<Row> = rows_of(&text[ps..new_pe])
            .into_iter()
            .map(|r| Row { start: r.start + ps as u32, end: r.end + ps as u32, next: r.next + ps as u32, line: r.line + line0 })
            .collect();
        if new_pe < text.len() {
            new.last_mut().unwrap().next += 1;
        }
        let new_lines = new.last().unwrap().line - line0;
        ix.replace(first, last, &new, delta, new_lines as i64 - old_lines as i64);
    }

    #[test]
    fn lookups_and_lazy_shift() {
        let mut text = String::from("ab\ncd\n\nefg");
        let mut ix = RowIndex::default();
        ix.set(&mut rows_of(&text));
        check(&ix, &text);
        edit(&mut ix, &mut text, 1, 1, "XY");
        check(&ix, &text);
        edit(&mut ix, &mut text, 0, 0, "\n");
        check(&ix, &text);
        let n = text.len();
        edit(&mut ix, &mut text, n, n, "\nlast");
        check(&ix, &text);
        edit(&mut ix, &mut text, 2, 9, "");
        check(&ix, &text);
        assert_eq!(ix.lines(), text.matches('\n').count() + 1);
    }

    use alloc::string::String;

    #[test]
    fn fuzz_against_reference() {
        let mut seed = 99u64;
        let mut rnd = move |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((seed >> 33) as usize) % n.max(1)
        };
        let pieces = ["", "a", "\n", "xyz", "\n\n", "é", "q\nr"];
        for _ in 0..40 {
            let mut text = String::from("start\nmiddle\nend");
            let mut ix = RowIndex::default();
            ix.set(&mut rows_of(&text));
            for _ in 0..150 {
                let mut a = rnd(text.len() + 1);
                while !text.is_char_boundary(a) {
                    a -= 1;
                }
                let mut b = (a + rnd(6)).min(text.len());
                while !text.is_char_boundary(b) {
                    b -= 1;
                }
                let s = pieces[rnd(pieces.len())];
                edit(&mut ix, &mut text, a, b, s);
                check(&ix, &text);
            }
        }
        let _ = vec![0];
    }
}
