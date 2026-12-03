//! Streaming DEFLATE encoder (RFC 1951).
//!
//! **Matching**: LZ77 over a 32 KiB history in a 64 KiB sliding buffer. Every position is
//! hashed on its next three bytes (multiplicative hash, 15 bits); `head` holds the latest
//! position per hash and `prev` chains each position to the previous one with the same hash.
//! Matches are searched along the chain (bounded per level), compared eight bytes at a time.
//! Levels 1..=3 take the first good match greedily; levels 4..=9 use lazy matching: a match
//! is held back one byte to see whether the next position starts a longer one. Level 0
//! stores. The per-level limits (chain length, "good", "nice" and lazy lengths) follow the
//! classic zlib tuning, so ratios and speeds compare with `gzip -N`.
//!
//! **Blocks**: up to 16384 symbols per block. For each block the encoder builds optimal
//! Huffman code lengths (two-queue Huffman construction), limits them to 15 bits (7 for the
//! code-length code) with the JPEG Annex K.3 adjustment, run-length codes the lengths, and
//! emits whichever is smallest of a dynamic block, a fixed block or stored blocks (when the
//! block's bytes are still in the buffer). Every code set it writes is complete (at least two
//! codes each), so every conforming inflater accepts the output.
//!
//! **Memory** is fixed when the encoder is made: the 64 KiB buffer, 64 KiB of hash heads and
//! chain links, 64 KiB of symbols and at most one encoded block (about 100 KiB) waiting for
//! the caller.

use alloc::vec;
use alloc::vec::Vec;

use crate::tables::{CL_ORDER, DIST_EXTRA, LEN_BASE, LEN_CODE, LEN_EXTRA, dist_code};
use crate::{Error, Progress};

/// A compression level, 0 (store) ..= 9 (smallest output).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Level(u8);

impl Level {
    /// No compression (stored blocks).
    pub const NONE: Level = Level(0);
    pub const FAST: Level = Level(1);
    pub const DEFAULT: Level = Level(6);
    pub const BEST: Level = Level(9);

    /// `None` above 9.
    pub fn new(n: u32) -> Option<Level> {
        (n <= 9).then_some(Level(n as u8))
    }

    pub fn get(self) -> u32 {
        self.0 as u32
    }
}

impl Default for Level {
    fn default() -> Self {
        Level::DEFAULT
    }
}

#[derive(Clone, Copy)]
struct Config {
    /// Search less once a match this long is held.
    good: usize,
    /// Lazy levels: no search for a longer match after one this long; greedy levels: the
    /// longest match whose positions are all hashed.
    lazy: usize,
    /// Stop searching at a match this long.
    nice: usize,
    /// Chain links followed per search.
    chain: usize,
    greedy: bool,
}

const fn cfg(good: usize, lazy: usize, nice: usize, chain: usize, greedy: bool) -> Config {
    Config {
        good,
        lazy,
        nice,
        chain,
        greedy,
    }
}

const CONFIG: [Config; 10] = [
    cfg(0, 0, 0, 0, true),
    cfg(4, 4, 8, 4, true),
    cfg(4, 5, 16, 8, true),
    cfg(4, 6, 32, 32, true),
    cfg(4, 4, 16, 16, false),
    cfg(8, 16, 32, 32, false),
    cfg(8, 16, 128, 128, false),
    cfg(8, 32, 128, 256, false),
    cfg(32, 128, 258, 1024, false),
    cfg(32, 258, 258, 4096, false),
];

const W: usize = 32768;
const WMASK: usize = W - 1;
const MIN_MATCH: usize = 3;
const MAX_MATCH: usize = 258;
/// Bytes kept ahead of the current position so a match can always be searched in full.
const MIN_LOOKAHEAD: usize = MAX_MATCH + MIN_MATCH + 1;
/// Farthest match: keeps every chained position inside the buffer (see `fill`).
const MAX_DIST: usize = W - MIN_LOOKAHEAD;
const HASH_BITS: u32 = 15;
const HASH_SIZE: usize = 1 << HASH_BITS;
/// Symbols per block.
const SYM_MAX: usize = 16384;
/// A 3-byte match farther than this costs more than its three literals.
const TOO_FAR: usize = 4096;

/// A streaming raw DEFLATE encoder. See the module documentation.
pub struct Deflater {
    cfg: Config,
    store: bool,
    win: Vec<u8>,
    head: Vec<u16>,
    prev: Vec<u16>,
    strstart: usize,
    lookahead: usize,
    /// Buffer position where the current block's data starts (negative: slid out).
    block_start: isize,
    /// Buffer position after the last symbol recorded.
    sym_end: isize,
    match_available: bool,
    match_length: usize,
    match_start: usize,
    prev_length: usize,
    prev_match: usize,
    /// `dist << 8 | (len - 3)` for a match, the byte for a literal (dist 0).
    syms: Vec<u32>,
    lit_freq: [u32; 286],
    dist_freq: [u32; 30],
    out: Vec<u8>,
    out_pos: usize,
    acc: u64,
    nbits: u32,
    done: bool,
    total_in: u64,
}

impl Deflater {
    pub fn new(level: Level) -> Deflater {
        Deflater {
            cfg: CONFIG[level.0 as usize],
            store: level.0 == 0,
            win: vec![0; 2 * W],
            head: vec![0; HASH_SIZE],
            prev: vec![0; W],
            strstart: 0,
            lookahead: 0,
            block_start: 0,
            sym_end: 0,
            match_available: false,
            match_length: MIN_MATCH - 1,
            match_start: 0,
            prev_length: MIN_MATCH - 1,
            prev_match: 0,
            syms: Vec::with_capacity(SYM_MAX + 1),
            lit_freq: [0; 286],
            dist_freq: [0; 30],
            out: Vec::new(),
            out_pos: 0,
            acc: 0,
            nbits: 0,
            done: false,
            total_in: 0,
        }
    }

    /// Starts a new stream, keeping the allocations (and the level).
    pub fn reset(&mut self) {
        self.head.fill(0);
        self.prev.fill(0);
        self.strstart = 0;
        self.lookahead = 0;
        self.block_start = 0;
        self.sym_end = 0;
        self.match_available = false;
        self.match_length = MIN_MATCH - 1;
        self.prev_length = MIN_MATCH - 1;
        self.syms.clear();
        self.lit_freq = [0; 286];
        self.dist_freq = [0; 30];
        self.out.clear();
        self.out_pos = 0;
        self.acc = 0;
        self.nbits = 0;
        self.done = false;
        self.total_in = 0;
    }

    /// Uncompressed bytes taken so far.
    pub fn total_in(&self) -> u64 {
        self.total_in
    }

    /// Compresses `input` into `output`. `finish`: no input follows this call's; the stream
    /// is completed once all of `input` has been taken ([`Progress::done`] when its last
    /// bytes are delivered: keep calling with an empty input until then). Never fails; the
    /// `Result` keeps the shape of the other coders.
    pub fn deflate(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        finish: bool,
    ) -> Result<Progress, Error> {
        let mut ip = 0;
        let mut op = 0;
        loop {
            op += self.drain(&mut output[op..]);
            if self.out_pos < self.out.len() || self.done {
                break;
            }
            ip += self.fill(&input[ip..]);
            let flush = finish && ip == input.len();
            if self.lookahead < MIN_LOOKAHEAD && !flush {
                break;
            }
            if self.compress(flush) {
                self.flush_block(false);
                continue;
            }
            if flush {
                if self.match_available {
                    self.tally_lit(self.strstart - 1);
                    self.match_available = false;
                }
                self.flush_block(true);
                if self.nbits > 0 {
                    let n = self.nbits.div_ceil(8) as usize;
                    self.out.extend_from_slice(&self.acc.to_le_bytes()[..n]);
                    self.acc = 0;
                    self.nbits = 0;
                }
                self.done = true;
            }
        }
        self.total_in += ip as u64;
        Ok(Progress {
            consumed: ip,
            produced: op,
            done: self.done && self.out_pos == self.out.len(),
        })
    }

    fn drain(&mut self, output: &mut [u8]) -> usize {
        let n = (self.out.len() - self.out_pos).min(output.len());
        output[..n].copy_from_slice(&self.out[self.out_pos..self.out_pos + n]);
        self.out_pos += n;
        if self.out_pos == self.out.len() {
            self.out.clear();
            self.out_pos = 0;
        }
        n
    }

    /// Moves input into the buffer, sliding it down by 32 KiB first when the current
    /// position has passed `W + MAX_DIST` (so the buffer never fills with fewer than
    /// `MIN_LOOKAHEAD` bytes ahead).
    fn fill(&mut self, input: &[u8]) -> usize {
        if self.strstart >= W + MAX_DIST {
            self.win.copy_within(W..2 * W, 0);
            self.strstart -= W;
            self.match_start = self.match_start.wrapping_sub(W);
            self.block_start -= W as isize;
            self.sym_end -= W as isize;
            for v in self.head.iter_mut().chain(self.prev.iter_mut()) {
                *v = if *v as usize >= W { *v - W as u16 } else { 0 };
            }
        }
        let end = self.strstart + self.lookahead;
        let n = (2 * W - end).min(input.len());
        self.win[end..end + n].copy_from_slice(&input[..n]);
        self.lookahead += n;
        n
    }

    #[inline(always)]
    fn hash(&self, p: usize) -> usize {
        let v = self.win[p] as u32 | (self.win[p + 1] as u32) << 8 | (self.win[p + 2] as u32) << 16;
        (v.wrapping_mul(0x9e37_79b1) >> (32 - HASH_BITS)) as usize
    }

    /// Hashes position `p` (needs 3 bytes ahead); returns the previous position with the
    /// same hash (0 = none).
    #[inline(always)]
    fn insert(&mut self, p: usize) -> usize {
        let h = self.hash(p);
        let cand = self.head[h];
        self.prev[p & WMASK] = cand;
        self.head[h] = p as u16;
        cand as usize
    }

    /// The longest match at `strstart` longer than `best`, searching the chain from `cur`.
    fn longest_match(&self, mut cur: usize, mut best: usize) -> Option<(usize, usize)> {
        let maxlen = MAX_MATCH.min(self.lookahead);
        if best >= maxlen {
            return None;
        }
        let mut chain = self.cfg.chain;
        if best >= self.cfg.good {
            chain >>= 2;
        }
        let nice = self.cfg.nice.min(maxlen);
        let limit = self.strstart.saturating_sub(MAX_DIST);
        let scan = self.strstart;
        let w = &self.win[..];
        let mut found = None;
        loop {
            if w[cur + best] == w[scan + best] && w[cur] == w[scan] && w[cur + 1] == w[scan + 1] {
                let len = common(w, cur, scan, maxlen);
                if len > best {
                    best = len;
                    found = Some((len, cur));
                    if len >= nice {
                        break;
                    }
                }
            }
            cur = self.prev[cur & WMASK] as usize;
            chain -= 1;
            if cur <= limit || chain == 0 {
                break;
            }
        }
        found
    }

    #[inline(always)]
    fn tally_lit(&mut self, p: usize) {
        let b = self.win[p];
        self.syms.push(b as u32);
        self.lit_freq[b as usize] += 1;
        self.sym_end = p as isize + 1;
    }

    #[inline(always)]
    fn tally_match(&mut self, p: usize, dist: usize, len: usize) {
        self.syms
            .push(((dist as u32) << 8) | (len - MIN_MATCH) as u32);
        self.lit_freq[257 + LEN_CODE[len - MIN_MATCH] as usize] += 1;
        self.dist_freq[dist_code(dist)] += 1;
        self.sym_end = (p + len) as isize;
    }

    /// Runs the matcher until fewer than `MIN_LOOKAHEAD` bytes are ahead (none, when
    /// flushing); true if it stopped because the block is full.
    fn compress(&mut self, flush: bool) -> bool {
        if self.store {
            return self.compress_store(flush);
        }
        if self.cfg.greedy {
            return self.compress_greedy(flush);
        }
        loop {
            if self.lookahead < MIN_LOOKAHEAD && (!flush || self.lookahead == 0) {
                return false;
            }
            let cand = if self.lookahead >= MIN_MATCH {
                self.insert(self.strstart)
            } else {
                0
            };
            self.prev_length = self.match_length;
            self.prev_match = self.match_start;
            self.match_length = MIN_MATCH - 1;
            if cand != 0
                && self.prev_length < self.cfg.lazy
                && self.strstart - cand <= MAX_DIST
                && let Some((len, start)) = self.longest_match(cand, self.prev_length)
                && !(len == MIN_MATCH && self.strstart - start > TOO_FAR)
            {
                self.match_length = len;
                self.match_start = start;
            }
            if self.prev_length >= MIN_MATCH && self.match_length <= self.prev_length {
                let max_insert = self.strstart + self.lookahead - MIN_MATCH;
                let p = self.strstart - 1;
                let dist = p.wrapping_sub(self.prev_match) & 0xffff;
                self.tally_match(p, dist, self.prev_length);
                self.lookahead -= self.prev_length - 1;
                for _ in 0..self.prev_length - 2 {
                    self.strstart += 1;
                    if self.strstart <= max_insert {
                        self.insert(self.strstart);
                    }
                }
                self.match_available = false;
                self.match_length = MIN_MATCH - 1;
                self.strstart += 1;
                if self.syms.len() >= SYM_MAX {
                    return true;
                }
            } else if self.match_available {
                self.tally_lit(self.strstart - 1);
                self.strstart += 1;
                self.lookahead -= 1;
                if self.syms.len() >= SYM_MAX {
                    return true;
                }
            } else {
                self.match_available = true;
                self.strstart += 1;
                self.lookahead -= 1;
            }
        }
    }

    fn compress_greedy(&mut self, flush: bool) -> bool {
        loop {
            if self.lookahead < MIN_LOOKAHEAD && (!flush || self.lookahead == 0) {
                return false;
            }
            let cand = if self.lookahead >= MIN_MATCH {
                self.insert(self.strstart)
            } else {
                0
            };
            let mut m = None;
            if cand != 0 && self.strstart - cand <= MAX_DIST {
                m = self.longest_match(cand, MIN_MATCH - 1);
            }
            match m {
                Some((len, start)) if !(len == MIN_MATCH && self.strstart - start > TOO_FAR) => {
                    self.tally_match(self.strstart, self.strstart - start, len);
                    self.lookahead -= len;
                    if len <= self.cfg.lazy && self.lookahead >= MIN_MATCH {
                        for _ in 1..len {
                            self.strstart += 1;
                            self.insert(self.strstart);
                        }
                        self.strstart += 1;
                    } else {
                        self.strstart += len;
                    }
                }
                _ => {
                    self.tally_lit(self.strstart);
                    self.strstart += 1;
                    self.lookahead -= 1;
                }
            }
            if self.syms.len() >= SYM_MAX {
                return true;
            }
        }
    }

    fn compress_store(&mut self, flush: bool) -> bool {
        loop {
            if self.lookahead < MIN_LOOKAHEAD && (!flush || self.lookahead == 0) {
                return false;
            }
            let room = SYM_MAX - (self.sym_end - self.block_start) as usize;
            let n = self.lookahead.min(room);
            self.strstart += n;
            self.lookahead -= n;
            self.sym_end = self.strstart as isize;
            if (self.sym_end - self.block_start) as usize >= SYM_MAX {
                return true;
            }
        }
    }

    #[inline(always)]
    fn put(&mut self, v: u32, n: u32) {
        self.acc |= (v as u64) << self.nbits;
        self.nbits += n;
        if self.nbits >= 32 {
            self.out.extend_from_slice(&(self.acc as u32).to_le_bytes());
            self.acc >>= 32;
            self.nbits -= 32;
        }
    }

    /// Pads to a byte boundary and moves the whole bytes out of the accumulator.
    fn align(&mut self) {
        let n = self.nbits.div_ceil(8) as usize;
        self.out.extend_from_slice(&self.acc.to_le_bytes()[..n]);
        self.acc = 0;
        self.nbits = 0;
    }

    /// Emits the symbols recorded since the last block (data `block_start..sym_end`) as the
    /// smallest of a dynamic, fixed or stored block.
    fn flush_block(&mut self, last: bool) {
        let len = (self.sym_end - self.block_start) as usize;
        let stored_ok = self.block_start >= 0;
        let chunks = len.div_ceil(65535).max(1);
        let pad0 = (8 - (self.nbits + 3) % 8) % 8;
        let stored_bits = 8 * len + 32 * chunks + 3 + pad0 as usize + (chunks - 1) * 8;
        if self.store {
            self.emit_stored(last);
        } else {
            self.lit_freq[256] = 1;
            let mut ll = [0u8; 286];
            let mut dl = [0u8; 30];
            build_lengths(&self.lit_freq, 15, &mut ll);
            build_lengths(&self.dist_freq, 15, &mut dl);
            let mut extra_bits = 0usize;
            for c in 0..29 {
                extra_bits += self.lit_freq[257 + c] as usize * LEN_EXTRA[c] as usize;
            }
            for c in 0..30 {
                extra_bits += self.dist_freq[c] as usize * DIST_EXTRA[c] as usize;
            }
            let fixed_l = fixed_lit_len();
            let mut fixed_bits = 3 + extra_bits;
            let mut dyn_bits = 3 + extra_bits;
            for (s, &f) in self.lit_freq.iter().enumerate() {
                fixed_bits += f as usize * fixed_l[s] as usize;
                dyn_bits += f as usize * ll[s] as usize;
            }
            for (s, &f) in self.dist_freq.iter().enumerate() {
                fixed_bits += f as usize * 5;
                dyn_bits += f as usize * dl[s] as usize;
            }
            let header = DynHeader::new(&ll, &dl);
            dyn_bits += header.bits;
            if stored_ok && stored_bits <= dyn_bits.min(fixed_bits) {
                self.emit_stored(last);
            } else if fixed_bits <= dyn_bits {
                self.put(2 | last as u32, 3);
                // All 288 lengths: the two unused 8-bit codes still shift the 9-bit ones.
                let fl = crate::tables::fixed_lit_lengths();
                let lc = canonical_codes(&fl);
                let dl5 = [5u8; 30];
                let dc = canonical_codes(&dl5);
                self.emit_symbols(&fl, &lc, &dl5, &dc);
            } else {
                self.put(4 | last as u32, 3);
                self.emit_header(&header);
                let lc = canonical_codes(&ll);
                let dc = canonical_codes(&dl);
                self.emit_symbols(&ll, &lc, &dl, &dc);
            }
        }
        self.syms.clear();
        self.lit_freq = [0; 286];
        self.dist_freq = [0; 30];
        self.block_start = self.sym_end;
    }

    fn emit_stored(&mut self, last: bool) {
        let start = self.block_start as usize;
        let end = self.sym_end as usize;
        let mut p = start;
        loop {
            let n = (end - p).min(65535);
            let final_chunk = p + n == end;
            self.put((last && final_chunk) as u32, 3);
            self.align();
            self.out.extend_from_slice(&(n as u16).to_le_bytes());
            self.out.extend_from_slice(&(!(n as u16)).to_le_bytes());
            self.out.extend_from_slice(&self.win[p..p + n]);
            p += n;
            if final_chunk {
                return;
            }
        }
    }

    fn emit_header(&mut self, h: &DynHeader) {
        self.put(h.hlit as u32 - 257, 5);
        self.put(h.hdist as u32 - 1, 5);
        self.put(h.hclen as u32 - 4, 4);
        for &s in &CL_ORDER[..h.hclen] {
            self.put(h.cl_len[s] as u32, 3);
        }
        let codes = canonical_codes(&h.cl_len);
        for &(sym, extra) in &h.rle[..h.nrle] {
            let s = sym as usize;
            self.put(codes[s] as u32, h.cl_len[s] as u32);
            match sym {
                16 => self.put(extra as u32, 2),
                17 => self.put(extra as u32, 3),
                18 => self.put(extra as u32, 7),
                _ => {}
            }
        }
    }

    fn emit_symbols(&mut self, ll: &[u8], lc: &[u16], dl: &[u8], dc: &[u16]) {
        let syms = core::mem::take(&mut self.syms);
        for &s in &syms {
            let dist = (s >> 8) as usize;
            if dist == 0 {
                let b = s as usize;
                self.put(lc[b] as u32, ll[b] as u32);
            } else {
                let len = (s & 0xff) as usize;
                let c = LEN_CODE[len] as usize;
                let x = LEN_EXTRA[c] as u32;
                let v = lc[257 + c] as u32
                    | ((len + MIN_MATCH - LEN_BASE[c] as usize) as u32) << ll[257 + c];
                self.put(v, ll[257 + c] as u32 + x);
                let d = dist_code(dist);
                let dx = DIST_EXTRA[d] as u32;
                let base = crate::tables::DIST_BASE[d] as usize;
                let v = dc[d] as u32 | ((dist - base) as u32) << dl[d];
                self.put(v, dl[d] as u32 + dx);
            }
        }
        // End of block.
        self.put(lc[256] as u32, ll[256] as u32);
        self.syms = syms;
    }
}

#[inline(always)]
fn common(w: &[u8], a: usize, b: usize, maxlen: usize) -> usize {
    let mut i = 0;
    while i + 8 <= maxlen {
        let x = u64::from_le_bytes(w[a + i..a + i + 8].try_into().unwrap())
            ^ u64::from_le_bytes(w[b + i..b + i + 8].try_into().unwrap());
        if x != 0 {
            return i + (x.trailing_zeros() / 8) as usize;
        }
        i += 8;
    }
    while i < maxlen && w[a + i] == w[b + i] {
        i += 1;
    }
    i
}

fn fixed_lit_len() -> [u8; 286] {
    let l = crate::tables::fixed_lit_lengths();
    let mut out = [0u8; 286];
    out.copy_from_slice(&l[..286]);
    out
}

/// Bit-reversed canonical codes (RFC 1951 3.2.2) for `lens`, ready to be sent LSB first.
fn canonical_codes<const N: usize>(lens: &[u8; N]) -> [u16; N] {
    let mut count = [0u16; 16];
    for &l in lens.iter() {
        count[l as usize] += 1;
    }
    count[0] = 0;
    let mut next = [0u16; 16];
    let mut code = 0u16;
    for len in 1..16 {
        code = (code + count[len - 1]) << 1;
        next[len] = code;
    }
    let mut out = [0u16; N];
    for (s, &l) in lens.iter().enumerate() {
        if l != 0 {
            let c = next[l as usize];
            next[l as usize] += 1;
            out[s] = c.reverse_bits() >> (16 - l);
        }
    }
    out
}

/// Huffman code lengths for `freq`, at most `limit` bits, written to `lens`. At least two
/// symbols get a code (zlib does the same: some inflaters reject a lone code), so the code is
/// always complete.
fn build_lengths(freq: &[u32], limit: usize, lens: &mut [u8]) {
    let n = freq.len();
    lens.fill(0);
    let mut leaves = [(0u32, 0u16); 286];
    let mut cnt = 0;
    for (s, &f) in freq.iter().enumerate() {
        if f > 0 {
            leaves[cnt] = (f, s as u16);
            cnt += 1;
        }
    }
    if cnt < 2 {
        let a = if cnt == 1 { leaves[0].1 as usize } else { 0 };
        let b = if a == 0 { 1 } else { 0 };
        lens[a] = 1;
        lens[b.min(n - 1)] = 1;
        return;
    }
    let leaves = &mut leaves[..cnt];
    leaves.sort_unstable();
    // Two-queue Huffman construction: internal nodes are made in nondecreasing weight order.
    let mut wint = [0u64; 286];
    let mut parent_leaf = [0u16; 286];
    let mut parent_int = [0u16; 286];
    let (mut li, mut ii, mut ni) = (0usize, 0usize, 0usize);
    while (cnt - li) + (ni - ii) > 1 {
        let mut w = 0u64;
        for _ in 0..2 {
            if li < cnt && (ii >= ni || leaves[li].0 as u64 <= wint[ii]) {
                w += leaves[li].0 as u64;
                parent_leaf[li] = ni as u16;
                li += 1;
            } else {
                w += wint[ii];
                parent_int[ii] = ni as u16;
                ii += 1;
            }
        }
        wint[ni] = w;
        ni += 1;
    }
    let mut depth = [0u16; 286];
    let root = ni - 1;
    for k in (0..root).rev() {
        depth[k] = depth[parent_int[k] as usize] + 1;
    }
    let mut bl_count = [0u16; 288];
    let mut maxd = 0;
    for i in 0..cnt {
        let d = depth[parent_leaf[i] as usize] as usize + 1;
        bl_count[d] += 1;
        maxd = maxd.max(d);
    }
    // Limit the depth: take a pair of leaves from the deepest level, put one in their
    // parent's place and hang the other, with a leaf from a shallower level, under that
    // leaf's place. The Kraft sum stays exactly 1.
    let mut i = maxd;
    while i > limit {
        while bl_count[i] > 0 {
            let mut j = i - 2;
            while j > 0 && bl_count[j] == 0 {
                j -= 1;
            }
            bl_count[i] -= 2;
            bl_count[i - 1] += 1;
            bl_count[j + 1] += 2;
            bl_count[j] -= 1;
        }
        i -= 1;
    }
    // Shortest codes to the most frequent symbols (leaves are sorted by frequency).
    let mut k = 0;
    for len in (1..=limit).rev() {
        for _ in 0..bl_count[len] {
            lens[leaves[k].1 as usize] = len as u8;
            k += 1;
        }
    }
}

/// The code-length part of a dynamic block header.
struct DynHeader {
    hlit: usize,
    hdist: usize,
    hclen: usize,
    cl_len: [u8; 19],
    rle: [(u8, u8); 320],
    nrle: usize,
    /// Header size in bits (after the 3 block-type bits).
    bits: usize,
}

impl DynHeader {
    fn new(ll: &[u8; 286], dl: &[u8; 30]) -> DynHeader {
        let hlit = 257.max(ll.iter().rposition(|&l| l != 0).map_or(0, |p| p + 1));
        let hdist = 1.max(dl.iter().rposition(|&l| l != 0).map_or(0, |p| p + 1));
        let mut seq = [0u8; 316];
        seq[..hlit].copy_from_slice(&ll[..hlit]);
        seq[hlit..hlit + hdist].copy_from_slice(&dl[..hdist]);
        let seq = &seq[..hlit + hdist];
        let mut h = DynHeader {
            hlit,
            hdist,
            hclen: 4,
            cl_len: [0; 19],
            rle: [(0, 0); 320],
            nrle: 0,
            bits: 14,
        };
        let push = |h: &mut DynHeader, s: u8, x: u8| {
            h.rle[h.nrle] = (s, x);
            h.nrle += 1;
        };
        let mut i = 0;
        while i < seq.len() {
            let v = seq[i];
            let mut run = 1;
            while i + run < seq.len() && seq[i + run] == v {
                run += 1;
            }
            if v == 0 {
                let mut r = run;
                while r >= 11 {
                    let k = r.min(138);
                    push(&mut h, 18, (k - 11) as u8);
                    r -= k;
                }
                if r >= 3 {
                    push(&mut h, 17, (r - 3) as u8);
                    r = 0;
                }
                for _ in 0..r {
                    push(&mut h, 0, 0);
                }
            } else {
                push(&mut h, v, 0);
                let mut r = run - 1;
                while r >= 3 {
                    let k = r.min(6);
                    push(&mut h, 16, (k - 3) as u8);
                    r -= k;
                }
                for _ in 0..r {
                    push(&mut h, v, 0);
                }
            }
            i += run;
        }
        let mut cl_freq = [0u32; 19];
        for &(s, _) in &h.rle[..h.nrle] {
            cl_freq[s as usize] += 1;
        }
        build_lengths(&cl_freq, 7, &mut h.cl_len);
        h.hclen = 4.max(
            CL_ORDER
                .iter()
                .rposition(|&s| h.cl_len[s] != 0)
                .map_or(0, |p| p + 1),
        );
        h.bits += 3 * h.hclen;
        for &(s, _) in &h.rle[..h.nrle] {
            h.bits += h.cl_len[s as usize] as usize
                + match s {
                    16 => 2,
                    17 => 3,
                    18 => 7,
                    _ => 0,
                };
        }
        h
    }
}

/// Compresses `data` into a raw DEFLATE stream.
pub fn deflate_to_vec(data: &[u8], level: Level) -> Vec<u8> {
    let mut d = Deflater::new(level);
    crate::encode_to_vec(data, |i, o| d.deflate(i, o, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kraft(lens: &[u8]) -> f64 {
        lens.iter()
            .filter(|&&l| l > 0)
            .map(|&l| 1.0 / (1u64 << l) as f64)
            .sum()
    }

    #[test]
    fn lengths_are_complete_and_limited() {
        // Fibonacci frequencies make the deepest unlimited trees.
        let mut f = [0u32; 286];
        let (mut a, mut b) = (1u32, 1u32);
        for x in f.iter_mut().take(30) {
            *x = a;
            let c = a.saturating_add(b);
            a = b;
            b = c;
        }
        let mut l = [0u8; 286];
        build_lengths(&f, 15, &mut l);
        assert!(l.iter().all(|&x| x <= 15));
        assert_eq!(kraft(&l), 1.0);
        let mut c = [0u32; 19];
        for (i, x) in c.iter_mut().enumerate() {
            *x = 1 << i.min(20);
        }
        let mut cl = [0u8; 19];
        build_lengths(&c, 7, &mut cl);
        assert!(cl.iter().all(|&x| (1..=7).contains(&x)));
        assert_eq!(kraft(&cl), 1.0);
        // One and zero used symbols still get two codes.
        let mut one = [0u32; 30];
        one[7] = 5;
        let mut l1 = [0u8; 30];
        build_lengths(&one, 15, &mut l1);
        assert_eq!((l1[7], l1[0]), (1, 1));
        build_lengths(&[0u32; 30], 15, &mut l1);
        assert_eq!((l1[0], l1[1]), (1, 1));
        // Equal frequencies: a balanced code.
        let mut l2 = [0u8; 286];
        build_lengths(&[1u32; 256], 15, &mut l2[..256]);
        assert!(l2[..256].iter().all(|&x| x == 8));
    }
}
