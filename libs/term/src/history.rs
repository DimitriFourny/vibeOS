//! Scrollback: a bounded ring of lines stored in a compact byte encoding.
//!
//! A screen row costs 12 bytes per cell; a scrolled-out line is encoded instead as UTF-8 text
//! with style changes as short opcodes and trailing blanks dropped, so a typical 80-column
//! line of shell output takes 20–60 bytes. Lines live in chunks of [`CHUNK_LINES`] lines (one
//! byte buffer + an end-offset table each), so pushing a line never allocates in steady state
//! and dropping the oldest line is O(1).
//!
//! Line encoding: `[flags][len: u16 LE]` then items:
//! - a UTF-8 character (always `>= 0x20`): one cell (two for a wide character, whose spacer
//!   is implied);
//! - `0x01 fg:u32` / `0x02 bg:u32` / `0x03 attrs:u16`: style of the following cells;
//! - `0x04 n:u8`: `n` empty cells;
//! - `0x05 char`: combining mark on the previous cell;
//! - `0x06`: the padding cell left when a wide character wrapped early.

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use crate::cell::*;
use crate::width::char_width;

/// Lines per storage chunk.
pub(crate) const CHUNK_LINES: usize = 256;

const OP_FG: u8 = 1;
const OP_BG: u8 = 2;
const OP_ATTR: u8 = 3;
const OP_EMPTY: u8 = 4;
const OP_MARK: u8 = 5;
const OP_LEAD: u8 = 6;
const FLAG_WRAPPED: u8 = 1;

struct Chunk {
    data: Vec<u8>,
    /// End offset of each line in `data`.
    ends: Vec<u32>,
}

impl Chunk {
    fn new() -> Chunk {
        Chunk {
            data: Vec::new(),
            ends: Vec::with_capacity(CHUNK_LINES),
        }
    }
    fn line(&self, i: usize) -> &[u8] {
        let start = if i == 0 { 0 } else { self.ends[i - 1] as usize };
        &self.data[start..self.ends[i] as usize]
    }
}

/// The scrollback ring.
pub(crate) struct History {
    chunks: VecDeque<Chunk>,
    /// Dropped (dead) lines at the start of the first chunk.
    skip: usize,
    len: usize,
    max: usize,
    /// Lines ever pushed (monotonic; gives every line a stable id).
    pub pushed: u64,
    spare: Option<Chunk>,
}

impl History {
    pub fn new(max: usize) -> History {
        History {
            chunks: VecDeque::new(),
            skip: 0,
            len: 0,
            max,
            pushed: 0,
            spare: None,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn max(&self) -> usize {
        self.max
    }

    /// Changes the line limit, dropping the oldest lines if needed.
    pub fn set_max(&mut self, max: usize) {
        self.max = max;
        while self.len > self.max {
            self.drop_front();
        }
    }

    /// Removes every line.
    pub fn clear(&mut self) {
        self.chunks.clear();
        self.skip = 0;
        self.len = 0;
        self.spare = None;
    }

    /// Heap bytes in use (capacity of every buffer).
    pub fn heap_bytes(&self) -> usize {
        let chunk = |c: &Chunk| c.data.capacity() + c.ends.capacity() * 4;
        self.chunks.iter().map(chunk).sum::<usize>()
            + self.spare.as_ref().map_or(0, chunk)
            + self.chunks.capacity() * core::mem::size_of::<Chunk>()
    }

    fn drop_front(&mut self) {
        if self.len == 0 {
            return;
        }
        self.len -= 1;
        self.skip += 1;
        if self.skip == CHUNK_LINES || self.len == 0 {
            if let Some(mut c) = self.chunks.pop_front() {
                c.data.clear();
                c.ends.clear();
                if self.spare.is_none() && c.data.capacity() <= 64 * 1024 {
                    self.spare = Some(c);
                }
            }
            self.skip = 0;
        }
    }

    /// Appends one encoded line.
    fn push_encoded(&mut self, f: impl FnOnce(&mut Vec<u8>)) {
        self.pushed += 1;
        if self.max == 0 {
            return;
        }
        let need_new = self
            .chunks
            .back()
            .is_none_or(|c| c.ends.len() == CHUNK_LINES);
        if need_new {
            let c = self.spare.take().unwrap_or_else(Chunk::new);
            self.chunks.push_back(c);
        }
        let Some(c) = self.chunks.back_mut() else {
            return;
        };
        f(&mut c.data);
        c.ends.push(c.data.len() as u32);
        self.len += 1;
        while self.len > self.max {
            self.drop_front();
        }
    }

    /// Appends a screen row.
    pub fn push_row(&mut self, row: &Row) {
        self.push_encoded(|out| encode(row, out));
    }

    /// Appends an already encoded line.
    pub fn push_raw(&mut self, line: &[u8]) {
        self.push_encoded(|out| out.extend_from_slice(line));
    }

    /// Encoded line `i` (0 = oldest).
    pub fn get(&self, i: usize) -> &[u8] {
        let k = self.skip + i;
        self.chunks[k / CHUNK_LINES].line(k % CHUNK_LINES)
    }

    /// Removes and returns the newest line (re-encoded bytes are copied into `out`).
    pub fn pop_into(&mut self, out: &mut Vec<u8>) -> bool {
        if self.len == 0 {
            return false;
        }
        let nchunks = self.chunks.len();
        let skip = self.skip;
        let Some(c) = self.chunks.back_mut() else {
            return false;
        };
        let n = c.ends.len();
        let start = if n >= 2 { c.ends[n - 2] as usize } else { 0 };
        out.clear();
        out.extend_from_slice(&c.data[start..]);
        c.data.truncate(start);
        c.ends.pop();
        self.len -= 1;
        self.pushed = self.pushed.saturating_sub(1);
        if c.ends.is_empty() || (nchunks == 1 && c.ends.len() == skip) {
            self.chunks.pop_back();
            if self.chunks.is_empty() {
                self.skip = 0;
            }
        }
        true
    }

    /// Takes every line out (oldest first), leaving the ring empty.
    pub fn drain(&mut self, mut f: impl FnMut(&[u8])) {
        for i in 0..self.len {
            f(self.get(i));
        }
        self.clear();
    }
}

/// Flags byte of an encoded line: wrapped?
pub(crate) fn line_wrapped(line: &[u8]) -> bool {
    line.first().is_some_and(|f| f & FLAG_WRAPPED != 0)
}

/// Number of cells stored in an encoded line (trailing blanks excluded).
pub(crate) fn line_len(line: &[u8]) -> usize {
    match line {
        [_, a, b, ..] => u16::from_le_bytes([*a, *b]) as usize,
        _ => 0,
    }
}

fn put_utf8(out: &mut Vec<u8>, c: char) {
    let mut buf = [0u8; 4];
    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
}

/// Encodes a row (see the module docs).
pub(crate) fn encode(row: &Row, out: &mut Vec<u8>) {
    let len = row.used_len();
    out.push(if row.wrapped { FLAG_WRAPPED } else { 0 });
    out.extend_from_slice(&(len as u16).to_le_bytes());
    let (mut fg, mut bg, mut attrs) = (0u32, 0u32, 0u32);
    let cells = &row.cells[..len];
    let mut x = 0;
    while x < len {
        let cell = cells[x];
        if cell.c & SPACER != 0 {
            // A spacer after its wide head is implied; one at the margin is a lead spacer.
            if x == 0 || cells[x - 1].c & WIDE == 0 {
                out.push(OP_LEAD);
            }
            x += 1;
            continue;
        }
        if cell.fg != fg {
            fg = cell.fg;
            out.push(OP_FG);
            out.extend_from_slice(&fg.to_le_bytes());
        }
        if cell.bg != bg {
            bg = cell.bg;
            out.push(OP_BG);
            out.extend_from_slice(&bg.to_le_bytes());
        }
        let a = (cell.c & SGR_MASK) >> 21;
        if a != attrs {
            attrs = a;
            out.push(OP_ATTR);
            out.extend_from_slice(&(a as u16).to_le_bytes());
        }
        match cell.ch() {
            None => {
                let mut n = 1;
                while x + n < len && n < 255 && cells[x + n] == cell {
                    n += 1;
                }
                out.push(OP_EMPTY);
                out.push(n as u8);
                x += n;
                continue;
            }
            Some(c) => put_utf8(out, c),
        }
        if cell.c & EXTRA != 0 {
            for m in row.extras_at(x) {
                out.push(OP_MARK);
                put_utf8(out, m);
            }
        }
        x += 1;
    }
}

/// Decodes an encoded line into `row`, which is resized to `cols` cells.
pub(crate) fn decode(line: &[u8], cols: usize, row: &mut Row) {
    row.cells.clear();
    row.extras.clear();
    row.dirty = true;
    row.wrapped = line_wrapped(line);
    let (mut fg, mut bg, mut attrs) = (0u32, 0u32, 0u32);
    let mut i = 3.min(line.len());
    let rd32 = |i: usize| -> u32 {
        line.get(i..i + 4)
            .map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    while i < line.len() && row.cells.len() < cols {
        let b = line[i];
        match b {
            OP_FG => {
                fg = rd32(i + 1);
                i += 5;
            }
            OP_BG => {
                bg = rd32(i + 1);
                i += 5;
            }
            OP_ATTR => {
                attrs = line
                    .get(i + 1..i + 3)
                    .map_or(0, |b| u16::from_le_bytes([b[0], b[1]]) as u32);
                attrs = (attrs << 21) & SGR_MASK;
                i += 3;
            }
            OP_EMPTY => {
                let n = line.get(i + 1).copied().unwrap_or(0) as usize;
                for _ in 0..n.min(cols - row.cells.len()) {
                    row.cells.push(Cell { c: attrs, fg, bg });
                }
                i += 2;
            }
            OP_LEAD => {
                row.cells.push(Cell {
                    c: SPACER,
                    fg: 0,
                    bg,
                });
                i += 1;
            }
            OP_MARK => {
                let (c, n) = next_char(&line[i + 1..]);
                i += 1 + n;
                let x = row.cells.len().wrapping_sub(1);
                if let (Some(c), Some(cell)) = (c, row.cells.last_mut())
                    && row.extras.len() < MAX_EXTRAS_PER_ROW
                {
                    cell.c |= EXTRA;
                    row.extras.push((x as u16, c));
                }
            }
            _ => {
                let (c, n) = next_char(&line[i..]);
                i += n.max(1);
                let Some(c) = c else { continue };
                if char_width(c) == 2 {
                    if row.cells.len() + 2 > cols {
                        break;
                    }
                    row.cells.push(Cell {
                        c: c as u32 | attrs | WIDE,
                        fg,
                        bg,
                    });
                    row.cells.push(Cell {
                        c: attrs | SPACER,
                        fg,
                        bg,
                    });
                } else {
                    row.cells.push(Cell {
                        c: c as u32 | attrs,
                        fg,
                        bg,
                    });
                }
            }
        }
    }
    row.cells.resize(cols, Cell::default());
}

/// Decodes one UTF-8 character; returns it and its byte length (`None` if malformed).
fn next_char(s: &[u8]) -> (Option<char>, usize) {
    let Some(&b0) = s.first() else {
        return (None, 0);
    };
    let n = match b0 {
        0x00..=0x7F => 1,
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF7 => 4,
        _ => return (None, 1),
    };
    match s.get(..n).and_then(|b| core::str::from_utf8(b).ok()) {
        Some(st) => (st.chars().next(), n),
        None => (None, 1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row_of(text: &str, cols: usize) -> Row {
        let mut r = Row::new(cols);
        let mut x = 0;
        for c in text.chars() {
            if char_width(c) == 2 {
                r.cells[x] = Cell {
                    c: c as u32 | WIDE,
                    fg: indexed(2),
                    bg: 0,
                };
                r.cells[x + 1] = Cell {
                    c: SPACER,
                    fg: indexed(2),
                    bg: 0,
                };
                x += 2;
            } else {
                r.cells[x] = Cell {
                    c: c as u32 | BOLD,
                    fg: rgb(1, 2, 3),
                    bg: indexed(4),
                };
                x += 1;
            }
        }
        r
    }

    #[test]
    fn roundtrip() {
        let mut r = row_of("héllo 中文 x", 20);
        r.cells[15] = Cell::blank(indexed(1));
        r.cells[16] = Cell::blank(indexed(1));
        r.cells[19] = Cell {
            c: SPACER,
            fg: 0,
            bg: 0,
        };
        r.cells[1].c |= EXTRA;
        r.extras.push((1, '\u{301}'));
        r.wrapped = true;
        let mut buf = Vec::new();
        encode(&r, &mut buf);
        assert!(buf.len() < 100, "{}", buf.len());
        let mut d = Row::new(0);
        decode(&buf, 20, &mut d);
        assert_eq!(d.cells, r.cells);
        assert_eq!(d.extras, r.extras);
        assert!(d.wrapped);
        assert_eq!(line_len(&buf), 20);
        // Narrower decode cuts cleanly (never half a wide char).
        decode(&buf, 7, &mut d);
        assert_eq!(d.cells.len(), 7);
        assert_eq!(d.cells[6], Cell::default());
    }

    #[test]
    fn ring_limits() {
        let mut h = History::new(1000);
        let r = row_of("line", 80);
        for _ in 0..5000 {
            h.push_row(&r);
        }
        assert_eq!(h.len(), 1000);
        assert_eq!(h.pushed, 5000);
        let bytes = h.heap_bytes();
        for _ in 0..50_000 {
            h.push_row(&r);
        }
        assert_eq!(h.len(), 1000);
        assert!(
            h.heap_bytes() <= bytes + 4096,
            "{} {}",
            h.heap_bytes(),
            bytes
        );
        let mut out = Vec::new();
        assert!(h.pop_into(&mut out));
        assert_eq!(h.len(), 999);
        let mut d = Row::new(0);
        decode(&out, 80, &mut d);
        assert_eq!(d.cells[..4], r.cells[..4]);
        let mut z = History::new(0);
        z.push_row(&r);
        assert_eq!(z.len(), 0);
        // Pop everything, including across chunk boundaries and the skipped prefix.
        while h.pop_into(&mut out) {}
        assert_eq!(h.len(), 0);
        h.push_row(&r);
        assert_eq!(h.len(), 1);
        assert_eq!(h.get(0), {
            let mut b = Vec::new();
            encode(&r, &mut b);
            b
        });
    }

    #[test]
    fn decode_garbage_never_panics() {
        let mut seed = 1u32;
        let mut d = Row::new(0);
        for _ in 0..2000 {
            let len = (seed % 64) as usize;
            let mut v = Vec::new();
            for _ in 0..len {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                v.push(seed as u8 % 12);
                v.push((seed >> 8) as u8);
            }
            decode(&v, 40, &mut d);
            assert_eq!(d.cells.len(), 40);
        }
    }
}
