//! Fixed-capacity byte ring (socket buffers) and the out-of-order segment [`Assembler`].
//!
//! The ring's storage is allocated once, lazily (a socket that never transfers data costs
//! nothing), and never grows: memory per socket is known in advance.

use alloc::vec::Vec;

pub struct Ring {
    buf: Vec<u8>,
    cap: usize,
    head: usize,
    len: usize,
}

impl Ring {
    /// A ring of `cap` bytes; the storage is allocated by [`Ring::alloc`].
    pub const fn new(cap: usize) -> Self {
        Self {
            buf: Vec::new(),
            cap,
            head: 0,
            len: 0,
        }
    }

    /// Allocates the storage. `false` if the allocation failed.
    pub fn alloc(&mut self) -> bool {
        if self.buf.len() == self.cap {
            return true;
        }
        let mut v = Vec::new();
        if v.try_reserve_exact(self.cap).is_err() {
            return false;
        }
        v.resize(self.cap, 0);
        self.buf = v;
        true
    }

    /// Releases the storage (and any data).
    pub fn free_storage(&mut self) {
        self.buf = Vec::new();
        self.head = 0;
        self.len = 0;
    }

    pub fn is_allocated(&self) -> bool {
        !self.buf.is_empty() || self.cap == 0
    }

    pub fn allocated_bytes(&self) -> usize {
        self.buf.len()
    }

    pub fn capacity(&self) -> usize {
        self.cap
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Room left (0 while the storage is not allocated).
    pub fn free(&self) -> usize {
        self.buf.len() - self.len
    }

    /// Appends as much of `data` as fits; returns how much.
    pub fn push(&mut self, data: &[u8]) -> usize {
        let n = data.len().min(self.free());
        self.write_at(0, &data[..n]);
        self.len += n;
        n
    }

    /// Writes `data` at `off` bytes past the end of the queued data, without queueing it
    /// (out-of-order reception). Must fit: `off + data.len() <= free()`.
    pub fn write_at(&mut self, off: usize, data: &[u8]) {
        debug_assert!(off + data.len() <= self.free());
        let cap = self.buf.len();
        if cap == 0 || data.is_empty() {
            return;
        }
        let start = (self.head + self.len + off) % cap;
        let first = data.len().min(cap - start);
        self.buf[start..start + first].copy_from_slice(&data[..first]);
        let rest = data.len() - first;
        self.buf[..rest].copy_from_slice(&data[first..]);
    }

    /// Queues `n` bytes previously written with [`write_at`](Self::write_at) at offset 0.
    pub fn commit(&mut self, n: usize) {
        debug_assert!(n <= self.free());
        self.len += n.min(self.free());
    }

    /// Copies queued bytes starting `off` bytes from the front into `out`; returns how many.
    pub fn peek_at(&self, off: usize, out: &mut [u8]) -> usize {
        if off >= self.len {
            return 0;
        }
        let n = out.len().min(self.len - off);
        let cap = self.buf.len();
        let start = (self.head + off) % cap;
        let first = n.min(cap - start);
        out[..first].copy_from_slice(&self.buf[start..start + first]);
        out[first..n].copy_from_slice(&self.buf[..n - first]);
        n
    }

    /// Drops `n` bytes from the front.
    pub fn consume(&mut self, n: usize) {
        let n = n.min(self.len);
        if n == 0 {
            return;
        }
        // (`head` must not be reset when the ring empties: out-of-order data may sit
        // beyond the tail, at positions relative to it.)
        self.head = (self.head + n) % self.buf.len();
        self.len -= n;
    }

    /// Dequeues into `out`; returns how many bytes.
    pub fn pop(&mut self, out: &mut [u8]) -> usize {
        let n = self.peek_at(0, out);
        self.consume(n);
        n
    }
}

/// Byte ranges received beyond the next expected sequence number, as offsets from it.
/// Bounded: at most [`Assembler::MAX_RANGES`] disjoint ranges are remembered (no allocation);
/// a segment that would need more is refused (the peer retransmits it).
#[derive(Default)]
pub struct Assembler {
    /// Sorted, disjoint, non-adjacent `(start, end)` offsets; `n` of them are valid.
    ranges: [(u32, u32); Assembler::MAX_RANGES],
    n: usize,
}

impl Assembler {
    pub const MAX_RANGES: usize = 8;

    pub const fn new() -> Self {
        Self {
            ranges: [(0, 0); Self::MAX_RANGES],
            n: 0,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.n == 0
    }

    pub fn clear(&mut self) {
        self.n = 0;
    }

    pub fn ranges(&self) -> &[(u32, u32)] {
        &self.ranges[..self.n]
    }

    /// Records `[start, end)`. `false` (nothing recorded) if it would exceed the range limit.
    pub fn add(&mut self, start: u32, end: u32) -> bool {
        if start >= end {
            return true;
        }
        let (mut s, mut e) = (start, end);
        let mut out = [(0u32, 0u32); Self::MAX_RANGES + 1];
        let mut k = 0;
        let mut placed = false;
        for &(a, b) in &self.ranges[..self.n] {
            if b < s {
                out[k] = (a, b);
                k += 1;
            } else if a > e {
                if !placed {
                    out[k] = (s, e);
                    k += 1;
                    placed = true;
                }
                out[k] = (a, b);
                k += 1;
            } else {
                s = s.min(a);
                e = e.max(b);
            }
        }
        if !placed {
            out[k] = (s, e);
            k += 1;
        }
        if k > Self::MAX_RANGES {
            return false;
        }
        self.ranges[..k].copy_from_slice(&out[..k]);
        self.n = k;
        true
    }

    /// If a range starts at offset 0, removes it, rebases the others onto its end and returns
    /// its length (the bytes now contiguous with what came before); 0 otherwise.
    pub fn take_front(&mut self) -> u32 {
        if self.n == 0 || self.ranges[0].0 != 0 {
            return 0;
        }
        let e = self.ranges[0].1;
        for i in 1..self.n {
            self.ranges[i - 1] = (self.ranges[i].0 - e, self.ranges[i].1 - e);
        }
        self.n -= 1;
        e
    }
}
