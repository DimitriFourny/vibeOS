//! Free-space bitmap (one bit per block, kept entirely in RAM: 32 KiB per GiB) and the
//! allocator.
//!
//! Copy-on-write rule: a block that the last committed tree still references must not be
//! reused before the next commit is durable. Such frees are *deferred*: the bit stays set and
//! the extent is queued in `pending`; [`Space::release_pending`] clears them at commit time.
//! Blocks allocated by the open transaction are freed immediately.
//!
//! The bitmap is persisted at commit into one of two fixed regions (ping-pong by commit
//! parity). `dirty_cur`/`dirty_prev` track which bitmap blocks changed in the last two
//! transactions: those are exactly the blocks in which the target region (last written two
//! commits ago) differs from the new state.

use alloc::vec;
use alloc::vec::Vec;

use crate::layout::{BM_BITS, put64};
use crate::{BS, Error, Result};

const WORDS_PER_BM: usize = (BM_BITS / 64) as usize;

pub(crate) struct Space {
    words: Vec<u64>,
    pub total: u64,
    pub used: u64,
    pub pending: Vec<(u64, u64)>,
    pub pending_n: u64,
    nbm: u64,
    dirty_cur: Vec<u64>,
    dirty_prev: Vec<u64>,
    /// Write every bitmap block at the next commit (first commit after mount: the other
    /// region's contents are unknown, e.g. a commit was interrupted).
    pub all_dirty: bool,
    first: u64,
    meta_hint: u64,
    data_hint: u64,
}

impl Space {
    /// An empty bitmap; blocks `0..first` (superblocks, bitmap regions) are marked used.
    pub fn new(total: u64, first: u64) -> Space {
        let nbm = total.div_ceil(BM_BITS);
        let mut s = Space {
            words: vec![0; nbm as usize * WORDS_PER_BM],
            total,
            used: 0,
            pending: Vec::new(),
            pending_n: 0,
            nbm,
            dirty_cur: vec![0; (nbm as usize).div_ceil(64)],
            dirty_prev: vec![0; (nbm as usize).div_ceil(64)],
            all_dirty: true,
            first,
            meta_hint: first,
            data_hint: first + (total - first) / 32,
        };
        s.set_range(0, first, true);
        s
    }

    pub fn free(&self) -> u64 {
        self.total - self.used
    }

    pub fn is_used(&self, b: u64) -> bool {
        self.words[(b / 64) as usize] & (1 << (b % 64)) != 0
    }

    pub(crate) fn words(&self) -> &[u64] {
        &self.words
    }

    fn mark_dirty(&mut self, b: u64) {
        let g = (b / BM_BITS) as usize;
        self.dirty_cur[g / 64] |= 1 << (g % 64);
    }

    /// Sets or clears `start..start+len`. Every bit must currently have the opposite value
    /// (double allocation or double free means corrupt metadata).
    fn set_range(&mut self, start: u64, len: u64, used: bool) -> bool {
        let end = start + len;
        if end > self.total {
            return false;
        }
        // Validate first so a failure leaves the map unchanged.
        let mut b = start;
        while b < end {
            let w = (b / 64) as usize;
            let lo = b % 64;
            let n = (64 - lo).min(end - b);
            let mask = if n == 64 { !0 } else { ((1u64 << n) - 1) << lo };
            let cur = self.words[w] & mask;
            if (used && cur != 0) || (!used && cur != mask) {
                return false;
            }
            b += n;
        }
        let mut b = start;
        while b < end {
            let w = (b / 64) as usize;
            let lo = b % 64;
            let n = (64 - lo).min(end - b);
            let mask = if n == 64 { !0 } else { ((1u64 << n) - 1) << lo };
            if used { self.words[w] |= mask } else { self.words[w] &= !mask }
            b += n;
        }
        let mut g = start / BM_BITS;
        while g * BM_BITS < end {
            self.mark_dirty(g * BM_BITS);
            g += 1;
        }
        if used { self.used += len } else { self.used -= len }
        true
    }

    /// First free block in `from..to`.
    fn next_free(&self, from: u64, to: u64) -> Option<u64> {
        let mut b = from;
        while b < to {
            let w = self.words[(b / 64) as usize] | ((1u64 << (b % 64)) - 1);
            if w != !0 {
                let r = (b & !63) + (!w).trailing_zeros() as u64;
                return (r < to).then_some(r);
            }
            b = (b & !63) + 64;
        }
        None
    }

    /// Length of the free run at `b` (which is free), capped at `max`.
    fn run_len(&self, b: u64, max: u64) -> u64 {
        let end = self.total.min(b + max);
        let mut x = b;
        while x < end {
            let w = self.words[(x / 64) as usize] & !((1u64 << (x % 64)) - 1);
            if w != 0 {
                let r = (x & !63) + w.trailing_zeros() as u64;
                return r.min(end) - b;
            }
            x = (x & !63) + 64;
        }
        end - b
    }

    /// One block for metadata: first fit from a rotating hint near the start of the volume.
    pub fn alloc_meta(&mut self) -> Option<u64> {
        let b = self
            .next_free(self.meta_hint, self.total)
            .or_else(|| self.next_free(self.first, self.meta_hint))?;
        self.set_range(b, 1, true);
        self.meta_hint = b + 1;
        Some(b)
    }

    /// A run of up to `want` blocks for file data: continues at `goal` when it is free
    /// (appends stay contiguous), else the first run of at least `want` blocks after the data
    /// hint, else the largest run found.
    pub fn alloc_data(&mut self, goal: Option<u64>, want: u64) -> Option<(u64, u64)> {
        let want = want.clamp(1, 1 << 15);
        if let Some(g) = goal.filter(|&g| g >= self.first && g < self.total && !self.is_used(g)) {
            let l = self.run_len(g, want);
            self.set_range(g, l, true);
            self.data_hint = g + l;
            return Some((g, l));
        }
        let mut best = (0, 0);
        for (lo, hi) in [(self.data_hint, self.total), (self.first, self.data_hint)] {
            let mut b = lo;
            while let Some(s) = self.next_free(b, hi) {
                let l = self.run_len(s, want.min(hi - s));
                if l >= want {
                    best = (s, l);
                    break;
                }
                if l > best.1 {
                    best = (s, l);
                }
                b = s + l;
            }
            if best.1 >= want {
                break;
            }
        }
        if best.1 == 0 {
            return None;
        }
        self.set_range(best.0, best.1, true);
        self.data_hint = best.0 + best.1;
        Some(best)
    }

    /// Frees blocks of the open transaction.
    pub fn free_now(&mut self, start: u64, len: u64) -> Result<()> {
        if start < self.first || !self.set_range(start, len, false) {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    /// Frees committed blocks once the next commit is durable.
    pub fn free_deferred(&mut self, start: u64, len: u64) -> Result<()> {
        if start < self.first || start + len > self.total {
            return Err(Error::Corrupt);
        }
        if let Some(last) = self.pending.last_mut()
            && last.0 + last.1 == start
        {
            last.1 += len;
        } else {
            self.pending.push((start, len));
        }
        self.pending_n += len;
        Ok(())
    }

    /// Commit time: deferred frees become real (they are not part of the new tree).
    pub fn release_pending(&mut self) -> Result<()> {
        for (s, l) in core::mem::take(&mut self.pending) {
            if !self.set_range(s, l, false) {
                return Err(Error::Corrupt);
            }
        }
        self.pending_n = 0;
        Ok(())
    }

    /// Marks `start..start+len` used (mount/format bookkeeping and allocation by callers).
    pub fn mark_used(&mut self, start: u64, len: u64) -> Result<()> {
        if self.set_range(start, len, true) { Ok(()) } else { Err(Error::Corrupt) }
    }

    pub fn nbm(&self) -> u64 {
        self.nbm
    }

    /// Bitmap block `g` must be written at this commit.
    pub fn needs_write(&self, g: u64) -> bool {
        let (w, m) = ((g / 64) as usize, 1u64 << (g % 64));
        self.all_dirty || (self.dirty_cur[w] | self.dirty_prev[w]) & m != 0
    }

    /// After a successful commit.
    pub fn committed(&mut self) {
        core::mem::swap(&mut self.dirty_prev, &mut self.dirty_cur);
        self.dirty_cur.fill(0);
        self.all_dirty = false;
        self.meta_hint = self.first;
    }

    /// Serializes bitmap block `g` (without the trailer).
    pub fn encode_block(&self, g: u64, out: &mut [u8]) {
        let w = &self.words[g as usize * WORDS_PER_BM..(g as usize + 1) * WORDS_PER_BM];
        for (i, x) in w.iter().enumerate() {
            put64(out, i * 8, *x);
        }
        out[WORDS_PER_BM * 8..BS].fill(0);
    }

    /// Loads bitmap block `g` from its on-disk payload. Returns false if bits beyond the end
    /// of the volume are set.
    pub fn decode_block(&mut self, g: u64, b: &[u8]) -> bool {
        for i in 0..WORDS_PER_BM {
            let mut x = [0u8; 8];
            x.copy_from_slice(&b[i * 8..i * 8 + 8]);
            let w = u64::from_le_bytes(x);
            let base = (g as usize * WORDS_PER_BM + i) as u64 * 64;
            if base + 64 > self.total {
                let valid = self.total.saturating_sub(base);
                let mask = if valid == 0 { !0 } else { !((1u64 << valid) - 1) };
                if w & mask != 0 {
                    return false;
                }
            }
            self.words[g as usize * WORDS_PER_BM + i] = w;
        }
        true
    }

    /// Recounts `used` from the bits (after loading).
    pub fn recount(&mut self) -> u64 {
        self.used = self.words.iter().map(|w| w.count_ones() as u64).sum();
        self.used
    }
}
