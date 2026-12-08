//! Fixed-capacity byte ring (socket buffers) and the out-of-order segment [`Assembler`].
//!
//! The ring's capacity is fixed when it is made (memory per socket is known in advance), but
//! its storage is page-sized pieces taken as bytes are written and given back once nothing
//! queued or received out of order lies in them: an idle connection holds a few dozen bytes
//! of page table, a busy one what its data occupies. No allocation is ever larger than a
//! page (fragmented memory cannot keep a connection from working), and every one is
//! fallible: a page that cannot be had makes a write store less ([`Ring::push`]) or nothing
//! ([`Ring::write_at`]), never leaves the ring half-written.

use alloc::boxed::Box;
use alloc::vec::Vec;

/// Size of a storage piece.
pub const PAGE: usize = 4096;

type Page = Box<[u8; PAGE]>;

/// A page of zeroes, or `None` if the allocator has none.
fn new_page() -> Option<Page> {
    let mut v: Vec<u8> = Vec::new();
    v.try_reserve_exact(PAGE).ok()?;
    v.resize(PAGE, 0);
    // Capacity is exactly `PAGE`: no reallocation here.
    v.into_boxed_slice().try_into().ok()
}

pub struct Ring {
    /// One slot per `PAGE` of capacity (the last may be partly beyond it); present while it
    /// holds queued or out-of-order bytes. Empty until [`alloc`](Self::alloc).
    pages: Vec<Option<Page>>,
    cap: usize,
    head: usize,
    len: usize,
    /// Bytes past the queued data that may hold out-of-order data ([`write_at`]
    /// (Self::write_at)), counted from the tail; their pages stay.
    ahead: usize,
    /// Storage enabled ([`alloc`](Self::alloc)): the capacity is usable.
    enabled: bool,
    /// Pages present.
    resident: usize,
    /// Pages that may be present at once (tests make allocation fail with it).
    page_limit: usize,
}

impl Ring {
    /// A ring of `cap` bytes; [`Ring::alloc`] makes it usable.
    pub const fn new(cap: usize) -> Self {
        Self {
            pages: Vec::new(),
            cap,
            head: 0,
            len: 0,
            ahead: 0,
            enabled: false,
            resident: 0,
            page_limit: usize::MAX,
        }
    }

    /// Makes the capacity usable (the page table: 8 bytes per page of capacity; pages come
    /// as data does). `false` if memory ran out.
    pub fn alloc(&mut self) -> bool {
        if self.enabled {
            return true;
        }
        let n = self.cap.div_ceil(PAGE);
        let mut v = Vec::new();
        if v.try_reserve_exact(n).is_err() {
            return false;
        }
        v.resize_with(n, || None);
        self.pages = v;
        self.enabled = true;
        true
    }

    /// Releases the storage (and any data).
    pub fn free_storage(&mut self) {
        self.pages = Vec::new();
        self.enabled = false;
        self.resident = 0;
        self.head = 0;
        self.len = 0;
        self.ahead = 0;
    }

    pub fn is_allocated(&self) -> bool {
        self.enabled || self.cap == 0
    }

    /// The capacity once usable, 0 before: what the ring may come to hold (buffer budgets
    /// count this, not the pages present now).
    pub fn allocated_bytes(&self) -> usize {
        if self.enabled { self.cap } else { 0 }
    }

    /// Memory held now: the pages present.
    pub fn resident_bytes(&self) -> usize {
        self.resident * PAGE
    }

    /// Tests: at most `pages` pages present at once; taking one more fails like an
    /// allocator that has none.
    #[doc(hidden)]
    pub fn set_page_limit(&mut self, pages: usize) {
        self.page_limit = pages;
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

    /// Room left (0 while the storage is not enabled). Pages for it may still have to be
    /// taken: a write can store less (see [`push`](Self::push)).
    pub fn free(&self) -> usize {
        if self.enabled { self.cap - self.len } else { 0 }
    }

    fn page_len(&self, p: usize) -> usize {
        PAGE.min(self.cap - p * PAGE)
    }

    /// Page `p` is present (taken now if needed).
    fn take_page(&mut self, p: usize) -> bool {
        if self.pages[p].is_some() {
            return true;
        }
        if self.resident >= self.page_limit {
            return false;
        }
        match new_page() {
            Some(pg) => {
                self.pages[p] = Some(pg);
                self.resident += 1;
                true
            }
            None => false,
        }
    }

    /// Page `p` holds queued or out-of-order bytes: it meets `[head, head + len + ahead)`.
    fn needed(&self, p: usize) -> bool {
        let span = self.len + self.ahead;
        if span == 0 {
            return false;
        }
        if span >= self.cap {
            return true;
        }
        // Two arcs of a circle meet iff one starts inside the other (pages never wrap).
        let (a, plen) = (p * PAGE, self.page_len(p));
        (a + self.cap - self.head) % self.cap < span || (self.head + self.cap - a) % self.cap < plen
    }

    /// Gives back the pages over `n` bytes from ring position `pos` that hold nothing any
    /// more (work bounded by `n / PAGE + 2`).
    fn release(&mut self, mut pos: usize, n: usize) {
        let mut left = n.min(self.cap);
        while left > 0 {
            let p = pos / PAGE;
            let k = left.min(self.page_len(p) - pos % PAGE);
            if self.pages[p].is_some() && !self.needed(p) {
                self.pages[p] = None;
                self.resident -= 1;
            }
            left -= k;
            pos = (pos + k) % self.cap;
        }
    }

    /// Copies `data` into the ring from position `pos` (its pages present).
    fn copy_in(&mut self, mut pos: usize, mut data: &[u8]) {
        while !data.is_empty() {
            let (p, o) = (pos / PAGE, pos % PAGE);
            let k = data.len().min(self.page_len(p) - o);
            if let Some(pg) = &mut self.pages[p] {
                pg[o..o + k].copy_from_slice(&data[..k]);
            } else {
                debug_assert!(false, "ring page {p} missing");
            }
            data = &data[k..];
            pos = (pos + k) % self.cap;
        }
    }

    fn tail(&self) -> usize {
        (self.head + self.len) % self.cap.max(1)
    }

    /// Appends as much of `data` as fits; returns how much. Stops early (possibly at 0
    /// with room left) when a page cannot be had.
    pub fn push(&mut self, data: &[u8]) -> usize {
        let n = data.len().min(self.free());
        let mut pos = self.tail();
        let mut done = 0;
        while done < n {
            let (p, o) = (pos / PAGE, pos % PAGE);
            if !self.take_page(p) {
                break;
            }
            let k = (n - done).min(self.page_len(p) - o);
            self.copy_in(pos, &data[done..done + k]);
            done += k;
            pos = (pos + k) % self.cap;
        }
        self.len += done;
        self.ahead = self.ahead.saturating_sub(done);
        done
    }

    /// Writes `data` at `off` bytes past the end of the queued data, without queueing it
    /// (out-of-order reception). Must fit: `off + data.len() <= free()`. All or nothing:
    /// `false` (nothing written, no page kept for it) when a page cannot be had.
    pub fn write_at(&mut self, off: usize, data: &[u8]) -> bool {
        debug_assert!(off + data.len() <= self.free());
        if data.is_empty() || self.cap == 0 {
            return true;
        }
        let start = (self.tail() + off) % self.cap;
        let (mut pos, mut left) = (start, data.len());
        while left > 0 {
            let p = pos / PAGE;
            if !self.take_page(p) {
                self.release(start, data.len());
                return false;
            }
            let k = left.min(self.page_len(p) - pos % PAGE);
            left -= k;
            pos = (pos + k) % self.cap;
        }
        self.copy_in(start, data);
        self.ahead = self.ahead.max(off + data.len());
        true
    }

    /// Queues `n` bytes previously written with [`write_at`](Self::write_at) at offset 0.
    pub fn commit(&mut self, n: usize) {
        debug_assert!(n <= self.free());
        let n = n.min(self.free());
        self.len += n;
        self.ahead = self.ahead.saturating_sub(n);
    }

    /// Forgets the out-of-order bytes (their pages go).
    pub fn discard_ahead(&mut self) {
        if self.ahead > 0 {
            let (tail, n) = (self.tail(), self.ahead);
            self.ahead = 0;
            self.release(tail, n);
        }
    }

    /// Copies queued bytes starting `off` bytes from the front into `out`; returns how many.
    pub fn peek_at(&self, off: usize, out: &mut [u8]) -> usize {
        if off >= self.len {
            return 0;
        }
        let n = out.len().min(self.len - off);
        let mut pos = (self.head + off) % self.cap;
        let mut done = 0;
        while done < n {
            let (p, o) = (pos / PAGE, pos % PAGE);
            let k = (n - done).min(self.page_len(p) - o);
            match &self.pages[p] {
                Some(pg) => out[done..done + k].copy_from_slice(&pg[o..o + k]),
                None => {
                    debug_assert!(false, "ring page {p} missing");
                    out[done..done + k].fill(0);
                }
            }
            done += k;
            pos = (pos + k) % self.cap;
        }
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
        let old = self.head;
        self.head = (self.head + n) % self.cap;
        self.len -= n;
        self.release(old, n);
    }

    /// Dequeues into `out`; returns how many bytes.
    pub fn pop(&mut self, out: &mut [u8]) -> usize {
        let n = self.peek_at(0, out);
        self.consume(n);
        n
    }

    /// Tests: the page bookkeeping holds: present pages are counted, each holds queued or
    /// out-of-order bytes, and every page holding queued bytes is present.
    #[doc(hidden)]
    pub fn pages_consistent(&self) -> bool {
        let present = self.pages.iter().filter(|p| p.is_some()).count();
        present == self.resident
            && (0..self.pages.len()).all(|p| match self.pages[p] {
                Some(_) => self.needed(p),
                None => !self.holds_queued(p),
            })
    }

    /// Page `p` meets the queued bytes `[head, head + len)`.
    fn holds_queued(&self, p: usize) -> bool {
        if self.len == 0 {
            return false;
        }
        if self.len >= self.cap {
            return true;
        }
        let (a, plen) = (p * PAGE, self.page_len(p));
        (a + self.cap - self.head) % self.cap < self.len
            || (self.head + self.cap - a) % self.cap < plen
    }
}

/// Byte ranges received beyond the next expected sequence number, as offsets from it.
/// Bounded: at most [`Assembler::MAX_RANGES`] disjoint ranges are remembered (no allocation);
/// a segment that would need more is refused (the peer retransmits it).
#[derive(Clone, Default)]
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

    /// Advances the contiguous front by at least `len` bytes, coalescing any leading out-of-order
    /// ranges that touch or overlap `[0, end)` and rebasing the remaining ranges. Unlike
    /// `add(0, len)` + `take_front()`, this cannot fail when `MAX_RANGES` out-of-order ranges
    /// are already buffered.
    pub fn advance_front(&mut self, len: u32) -> u32 {
        let mut end = len;
        let mut drop_n = 0;
        while drop_n < self.n && self.ranges[drop_n].0 <= end {
            end = end.max(self.ranges[drop_n].1);
            drop_n += 1;
        }
        for i in drop_n..self.n {
            self.ranges[i - drop_n] = (self.ranges[i].0 - end, self.ranges[i].1 - end);
        }
        self.n -= drop_n;
        end
    }
}
