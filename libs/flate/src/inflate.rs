//! Streaming DEFLATE decoder (RFC 1951).
//!
//! **Memory** is fixed when the decoder is made: a 64 KiB ring (the 32 KiB history the format
//! allows plus up to 32 KiB of decoded bytes waiting for the caller) and three code tables
//! (about 6 KiB). Nothing grows with the input or the output.
//!
//! **Decoding** is a state machine (no recursion). Huffman codes are looked up in a table
//! indexed by the next 10 bits (8 for distances, 7 for code-length codes); the rare longer
//! codes are finished bit by bit from the canonical counts. A symbol is decoded only when all
//! of its bits (with a length, the distance too: at most 48 bits) are in the bit buffer, so a
//! stream may stop anywhere and resume with the next piece of input. While at least 8 input
//! bytes and room for a whole match remain, a fast loop refills 64 bits at a time.
//!
//! **Strictness**: over-subscribed code sets, incomplete ones (except the one case RFC 1951
//! allows: a single distance or literal/length code of one bit — and no distance code at
//! all), code-length repeats with nothing to repeat or past the end, a literal/length code
//! without end-of-block, symbols 286/287 and distance codes 30/31, a distance beyond the
//! output so far, a stored length whose complement does not match, block type 3: all are
//! [`Error::Invalid`].
//!
//! **Input** is taken whole (bits wait in a 64-bit buffer) unless the output fills up or the
//! stream ends. At the end, whole bytes read ahead are given back: [`Progress::consumed`] ends
//! exactly after the final block, except for bytes an earlier call had already taken, which
//! [`Inflater::surplus`] returns (the start of a gzip or zlib trailer).

use alloc::vec;
use alloc::vec::Vec;

use crate::tables::{CL_ORDER, DIST_BASE, DIST_EXTRA, LEN_BASE, LEN_EXTRA, fixed_lit_lengths};
use crate::{Error, Progress};

const WSIZE: usize = 1 << 16;
const WMASK: usize = WSIZE - 1;
/// Largest distance the format allows.
const MAX_DIST: u64 = 32768;
/// Decode a symbol only while the ring has room for the longest match plus the 8-byte
/// over-write of the fast match copy.
const ROOM: usize = 258 + 16;

// Table entry: bits 0..4 code length, 4..8 kind, 8..16 extra bits, 16..32 value.
const K_LIT: u32 = 0;
const K_LEN: u32 = 1; // also a distance
const K_EOB: u32 = 2;
const K_LONG: u32 = 3;
const K_BAD: u32 = 4;

#[inline(always)]
fn entry(kind: u32, n: u32, extra: u32, value: u32) -> u32 {
    n | (kind << 4) | (extra << 8) | (value << 16)
}
#[inline(always)]
fn e_len(e: u32) -> u32 {
    e & 15
}
#[inline(always)]
fn e_kind(e: u32) -> u32 {
    (e >> 4) & 15
}
#[inline(always)]
fn e_extra(e: u32) -> u32 {
    (e >> 8) & 0xff
}
#[inline(always)]
fn e_value(e: u32) -> u32 {
    e >> 16
}

/// What a symbol means (without its code length).
fn lit_meaning(sym: usize) -> u32 {
    match sym {
        0..=255 => entry(K_LIT, 0, 0, sym as u32),
        256 => entry(K_EOB, 0, 0, 0),
        257..=285 => entry(
            K_LEN,
            0,
            LEN_EXTRA[sym - 257] as u32,
            LEN_BASE[sym - 257] as u32,
        ),
        _ => entry(K_BAD, 0, 0, 0),
    }
}

fn dist_meaning(sym: usize) -> u32 {
    if sym < 30 {
        entry(K_LEN, 0, DIST_EXTRA[sym] as u32, DIST_BASE[sym] as u32)
    } else {
        entry(K_BAD, 0, 0, 0)
    }
}

fn cl_meaning(sym: usize) -> u32 {
    entry(K_LIT, 0, 0, sym as u32)
}

/// A canonical Huffman decoding table with a `SIZE`-entry (power of two) first level.
#[derive(Clone)]
struct Huffman<const SIZE: usize> {
    fast: [u32; SIZE],
    count: [u16; 16],
    /// Symbols ordered by code.
    symbol: [u16; 288],
    meaning: fn(usize) -> u32,
}

/// Which incomplete code sets are acceptable.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Incomplete {
    Never,
    /// A single code of one bit (RFC 1951 3.2.7), or none at all.
    SingleOrNone,
    /// A single code of one bit.
    Single,
}

impl<const SIZE: usize> Huffman<SIZE> {
    const ROOT: u32 = SIZE.trailing_zeros();

    fn new(meaning: fn(usize) -> u32) -> Self {
        Huffman {
            fast: [entry(K_BAD, 1, 0, 0); SIZE],
            count: [0; 16],
            symbol: [0; 288],
            meaning,
        }
    }

    fn build(&mut self, lens: &[u8], allow: Incomplete) -> Result<(), Error> {
        self.count = [0; 16];
        for &l in lens {
            self.count[l as usize] += 1;
        }
        self.count[0] = 0;
        let total: u32 = self.count.iter().map(|&c| c as u32).sum();
        let mut left: i32 = 1;
        for &c in &self.count[1..] {
            left <<= 1;
            left -= c as i32;
            if left < 0 {
                return Err(Error::Invalid("over-subscribed code lengths"));
            }
        }
        if left > 0 {
            let ok = match allow {
                Incomplete::Never => false,
                Incomplete::Single => total == 1 && self.count[1] == 1,
                Incomplete::SingleOrNone => total == 0 || (total == 1 && self.count[1] == 1),
            };
            if !ok {
                return Err(Error::Invalid("incomplete code lengths"));
            }
        }
        let mut offs = [0u16; 16];
        for len in 1..15 {
            offs[len + 1] = offs[len] + self.count[len];
        }
        for (sym, &l) in lens.iter().enumerate() {
            if l != 0 {
                self.symbol[offs[l as usize] as usize] = sym as u16;
                offs[l as usize] += 1;
            }
        }
        self.fast.fill(entry(K_BAD, 1, 0, 0));
        let root = Self::ROOT;
        let mut code: u32 = 0;
        let mut idx = 0usize;
        for len in 1..16u32 {
            for _ in 0..self.count[len as usize] {
                let sym = self.symbol[idx] as usize;
                idx += 1;
                if len <= root {
                    let rev = (code.reverse_bits() >> (32 - len)) as usize;
                    let e = (self.meaning)(sym) | len;
                    let mut i = rev;
                    while i < SIZE {
                        self.fast[i] = e;
                        i += 1 << len;
                    }
                } else {
                    let prefix = code >> (len - root);
                    let rev = (prefix.reverse_bits() >> (32 - root)) as usize;
                    self.fast[rev] = entry(K_LONG, 0, 0, 0);
                }
                code += 1;
            }
            code <<= 1;
        }
        Ok(())
    }

    /// Decodes the next symbol from the low bits of `bits` (`nbits` of them valid): its
    /// entry, with the code length in the low bits; `None` if more bits are needed.
    #[inline(always)]
    fn peek(&self, bits: u64, nbits: u32) -> Result<Option<u32>, Error> {
        let e = self.fast[(bits as usize) & (SIZE - 1)];
        if e_kind(e) != K_LONG {
            if e_len(e) > nbits {
                return Ok(None);
            }
            if e_kind(e) == K_BAD {
                return Err(Error::Invalid("invalid Huffman code"));
            }
            return Ok(Some(e));
        }
        self.slow(bits, nbits)
    }

    /// Bit-by-bit canonical decoding for codes longer than the table.
    #[cold]
    fn slow(&self, bits: u64, nbits: u32) -> Result<Option<u32>, Error> {
        let (mut code, mut first, mut index) = (0i32, 0i32, 0i32);
        for len in 1..16u32 {
            if len > nbits {
                return Ok(None);
            }
            code |= ((bits >> (len - 1)) & 1) as i32;
            let count = self.count[len as usize] as i32;
            if code - first < count {
                let sym = self.symbol[(index + code - first) as usize] as usize;
                let e = (self.meaning)(sym) | len;
                if e_kind(e) == K_BAD {
                    return Err(Error::Invalid("invalid Huffman code"));
                }
                return Ok(Some(e));
            }
            index += count;
            first += count;
            first <<= 1;
            code <<= 1;
        }
        Err(Error::Invalid("invalid Huffman code"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Header,
    StoredLen,
    Stored(u32),
    DynCounts,
    DynCl(usize),
    DynLens(usize),
    Codes,
    Done,
}

/// Why a decoding step stopped.
enum Stop {
    NeedInput,
    WindowFull,
    Done,
}

/// A streaming raw DEFLATE decoder. See the module documentation.
pub struct Inflater {
    bits: u64,
    nbits: u32,
    state: State,
    last: bool,
    win: Vec<u8>,
    head: usize,
    pending: usize,
    total_out: u64,
    total_in: u64,
    lit: Huffman<1024>,
    dist: Huffman<256>,
    cl: Huffman<128>,
    fixed: bool,
    hlit: usize,
    hdist: usize,
    hclen: usize,
    lens: [u8; 320],
    held: [u8; 8],
    held_len: u8,
    error: Option<Error>,
}

impl Default for Inflater {
    fn default() -> Self {
        Self::new()
    }
}

impl Inflater {
    pub fn new() -> Inflater {
        Inflater {
            bits: 0,
            nbits: 0,
            state: State::Header,
            last: false,
            win: vec![0; WSIZE],
            head: 0,
            pending: 0,
            total_out: 0,
            total_in: 0,
            lit: Huffman::new(lit_meaning),
            dist: Huffman::new(dist_meaning),
            cl: Huffman::new(cl_meaning),
            fixed: false,
            hlit: 0,
            hdist: 0,
            hclen: 0,
            lens: [0; 320],
            held: [0; 8],
            held_len: 0,
            error: None,
        }
    }

    /// Starts a new stream, keeping the allocations.
    pub fn reset(&mut self) {
        self.bits = 0;
        self.nbits = 0;
        self.state = State::Header;
        self.last = false;
        self.head = 0;
        self.pending = 0;
        self.total_out = 0;
        self.total_in = 0;
        self.held_len = 0;
        self.error = None;
    }

    /// The final block has ended and all output was delivered.
    pub fn is_done(&self) -> bool {
        self.state == State::Done && self.pending == 0
    }

    /// Decoded bytes delivered so far plus those waiting in the window.
    pub fn total_out(&self) -> u64 {
        self.total_out
    }

    /// Compressed bytes consumed so far.
    pub fn total_in(&self) -> u64 {
        self.total_in
    }

    /// `Truncated` unless the stream is complete (call when the input has ended).
    pub fn finish(&self) -> Result<(), Error> {
        if let Some(e) = self.error {
            return Err(e);
        }
        if self.is_done() {
            Ok(())
        } else {
            Err(Error::Truncated)
        }
    }

    /// Decodes from `input` into `output`. See the crate documentation for the contract:
    /// input is taken whole unless the output fills up or the stream ends.
    pub fn inflate(&mut self, input: &[u8], output: &mut [u8]) -> Result<Progress, Error> {
        if let Some(e) = self.error {
            // Output decoded before the error is still delivered.
            let n = self.drain(output);
            return if n > 0 {
                Ok(Progress {
                    consumed: 0,
                    produced: n,
                    done: false,
                })
            } else {
                Err(e)
            };
        }
        let mut ip = 0;
        let mut op = 0;
        let r = loop {
            op += self.drain(&mut output[op..]);
            if self.state == State::Done {
                break Ok(());
            }
            match self.step(input, &mut ip) {
                Ok(Stop::NeedInput) => {
                    op += self.drain(&mut output[op..]);
                    break Ok(());
                }
                Ok(Stop::WindowFull) => {
                    if op == output.len() {
                        break Ok(());
                    }
                }
                Ok(Stop::Done) => {}
                Err(e) => {
                    op += self.drain(&mut output[op..]);
                    break Err(e);
                }
            }
        };
        if self.state == State::Done && self.nbits > 0 {
            // Whole bytes read past the end (the fast loop reads ahead): the newest go back
            // to this call's input; any older ones (taken by an earlier call) are kept as
            // the surplus.
            let k = (self.nbits / 8) as usize;
            let back = k.min(ip);
            let keep = k - back;
            for i in 0..keep {
                self.held[i] = (self.bits >> (8 * i)) as u8;
            }
            self.held_len = keep as u8;
            ip -= back;
            self.bits = 0;
            self.nbits = 0;
        }
        self.total_in += ip as u64;
        let done = self.is_done();
        match r {
            Ok(()) => Ok(Progress {
                consumed: ip,
                produced: op,
                done,
            }),
            Err(e) => {
                self.error = Some(e);
                if op > 0 {
                    // The output before the error first; the error on the next call.
                    Ok(Progress {
                        consumed: ip,
                        produced: op,
                        done: false,
                    })
                } else {
                    Err(e)
                }
            }
        }
    }

    /// Bytes after the end of the stream that an earlier call had already taken (at most 7,
    /// usually none): the start of whatever follows the stream (a gzip or zlib trailer).
    pub fn surplus(&self) -> &[u8] {
        &self.held[..self.held_len as usize]
    }

    /// Copies decoded bytes waiting in the ring to `out`.
    fn drain(&mut self, out: &mut [u8]) -> usize {
        let mut done = 0;
        while self.pending > 0 && done < out.len() {
            let start = self.head.wrapping_sub(self.pending) & WMASK;
            let n = self.pending.min(WSIZE - start).min(out.len() - done);
            out[done..done + n].copy_from_slice(&self.win[start..start + n]);
            done += n;
            self.pending -= n;
        }
        done
    }

    /// Makes at least `n` (<= 57) bits available; false if the input ran out.
    #[inline(always)]
    fn need(&mut self, n: u32, input: &[u8], ip: &mut usize) -> bool {
        while self.nbits < n {
            let Some(&b) = input.get(*ip) else {
                return false;
            };
            *ip += 1;
            self.bits |= (b as u64) << self.nbits;
            self.nbits += 8;
        }
        true
    }

    #[inline(always)]
    fn take(&mut self, n: u32) -> u32 {
        let v = (self.bits & ((1u64 << n) - 1)) as u32;
        self.bits >>= n;
        self.nbits -= n;
        v
    }

    fn end_block(&mut self) {
        if self.last {
            // The stream ends at the end of this byte.
            let r = self.nbits % 8;
            self.bits >>= r;
            self.nbits -= r;
            self.state = State::Done;
        } else {
            self.state = State::Header;
        }
    }

    fn step(&mut self, input: &[u8], ip: &mut usize) -> Result<Stop, Error> {
        loop {
            match self.state {
                State::Done => return Ok(Stop::Done),
                State::Header => {
                    if !self.need(3, input, ip) {
                        return Ok(Stop::NeedInput);
                    }
                    let h = self.take(3);
                    self.last = h & 1 != 0;
                    match h >> 1 {
                        0 => {
                            let r = self.nbits % 8;
                            self.take(r);
                            self.state = State::StoredLen;
                        }
                        1 => {
                            if !self.fixed {
                                let l = fixed_lit_lengths();
                                self.lit.build(&l, Incomplete::Never)?;
                                self.dist.build(&[5u8; 32], Incomplete::Never)?;
                                self.fixed = true;
                            }
                            self.state = State::Codes;
                        }
                        2 => self.state = State::DynCounts,
                        _ => return Err(Error::Invalid("invalid block type")),
                    }
                }
                State::StoredLen => {
                    if !self.need(32, input, ip) {
                        return Ok(Stop::NeedInput);
                    }
                    let len = self.take(16);
                    let nlen = self.take(16);
                    if len != !nlen & 0xffff {
                        return Err(Error::Invalid("stored block length check failed"));
                    }
                    self.state = State::Stored(len);
                }
                State::Stored(mut left) => {
                    // Aligned: the bit buffer holds whole bytes, which come first.
                    while left > 0 && self.nbits >= 8 && self.pending < WSIZE {
                        let b = self.take(8) as u8;
                        self.put(b);
                        left -= 1;
                    }
                    while left > 0 && self.pending < WSIZE && *ip < input.len() {
                        let n = (left as usize)
                            .min(WSIZE - self.pending)
                            .min(WSIZE - self.head)
                            .min(input.len() - *ip);
                        self.win[self.head..self.head + n].copy_from_slice(&input[*ip..*ip + n]);
                        *ip += n;
                        self.head = (self.head + n) & WMASK;
                        self.pending += n;
                        self.total_out += n as u64;
                        left -= n as u32;
                    }
                    self.state = State::Stored(left);
                    if left == 0 {
                        self.end_block();
                    } else if self.pending == WSIZE {
                        return Ok(Stop::WindowFull);
                    } else {
                        return Ok(Stop::NeedInput);
                    }
                }
                State::DynCounts => {
                    if !self.need(14, input, ip) {
                        return Ok(Stop::NeedInput);
                    }
                    self.hlit = self.take(5) as usize + 257;
                    self.hdist = self.take(5) as usize + 1;
                    self.hclen = self.take(4) as usize + 4;
                    if self.hlit > 286 || self.hdist > 30 {
                        return Err(Error::Invalid("too many length or distance codes"));
                    }
                    self.lens[..19].fill(0);
                    self.state = State::DynCl(0);
                }
                State::DynCl(mut i) => {
                    while i < self.hclen {
                        if !self.need(3, input, ip) {
                            self.state = State::DynCl(i);
                            return Ok(Stop::NeedInput);
                        }
                        self.lens[CL_ORDER[i]] = self.take(3) as u8;
                        i += 1;
                    }
                    let mut cl = [0u8; 19];
                    cl.copy_from_slice(&self.lens[..19]);
                    self.cl.build(&cl, Incomplete::Never)?;
                    self.lens.fill(0);
                    self.state = State::DynLens(0);
                }
                State::DynLens(mut i) => {
                    let total = self.hlit + self.hdist;
                    while i < total {
                        let e = loop {
                            if let Some(e) = self.cl.peek(self.bits, self.nbits)? {
                                let extra = match e_value(e) {
                                    16 => 2,
                                    17 => 3,
                                    18 => 7,
                                    _ => 0,
                                };
                                if e_len(e) + extra <= self.nbits {
                                    break e;
                                }
                            }
                            if *ip >= input.len() {
                                self.state = State::DynLens(i);
                                return Ok(Stop::NeedInput);
                            }
                            self.bits |= (input[*ip] as u64) << self.nbits;
                            *ip += 1;
                            self.nbits += 8;
                        };
                        self.take(e_len(e));
                        let sym = e_value(e);
                        let (value, rep) = match sym {
                            0..=15 => (sym as u8, 1),
                            16 => {
                                if i == 0 {
                                    return Err(Error::Invalid("repeat with no first length"));
                                }
                                (self.lens[i - 1], 3 + self.take(2) as usize)
                            }
                            17 => (0, 3 + self.take(3) as usize),
                            _ => (0, 11 + self.take(7) as usize),
                        };
                        if i + rep > total {
                            return Err(Error::Invalid("too many code lengths"));
                        }
                        self.lens[i..i + rep].fill(value);
                        i += rep;
                    }
                    if self.lens[256] == 0 {
                        return Err(Error::Invalid("missing end-of-block code"));
                    }
                    let (hlit, hdist) = (self.hlit, self.hdist);
                    let mut l = [0u8; 288];
                    l[..hlit].copy_from_slice(&self.lens[..hlit]);
                    self.fixed = false;
                    self.lit.build(&l[..hlit], Incomplete::Single)?;
                    let mut d = [0u8; 32];
                    d[..hdist].copy_from_slice(&self.lens[hlit..hlit + hdist]);
                    self.dist.build(&d[..hdist], Incomplete::SingleOrNone)?;
                    self.state = State::Codes;
                }
                State::Codes => match self.codes(input, ip)? {
                    Some(stop) => return Ok(stop),
                    None => self.end_block(),
                },
            }
        }
    }

    #[inline(always)]
    fn put(&mut self, b: u8) {
        self.win[self.head] = b;
        self.head = (self.head + 1) & WMASK;
        self.pending += 1;
        self.total_out += 1;
    }

    /// Decodes literal/length symbols; `None` at the end of the block.
    fn codes(&mut self, input: &[u8], ip: &mut usize) -> Result<Option<Stop>, Error> {
        // Fast loop: whole 64-bit refills while 8 input bytes remain.
        while *ip + 8 <= input.len() && self.pending <= WSIZE - ROOM {
            let v = u64::from_le_bytes(input[*ip..*ip + 8].try_into().unwrap());
            self.bits |= v << self.nbits;
            *ip += ((63 - self.nbits) >> 3) as usize;
            self.nbits |= 56;
            let e = self.lit.fast[(self.bits & 1023) as usize];
            if e_kind(e) == K_LIT {
                let n = e_len(e);
                self.bits >>= n;
                self.nbits -= n;
                self.put(e_value(e) as u8);
                let e2 = self.lit.fast[(self.bits & 1023) as usize];
                if e_kind(e2) == K_LIT {
                    let n = e_len(e2);
                    self.bits >>= n;
                    self.nbits -= n;
                    self.put(e_value(e2) as u8);
                }
                continue;
            }
            match self.symbol()? {
                Some(true) => {}
                Some(false) => {
                    self.bits &= (1u64 << self.nbits) - 1;
                    return Ok(None);
                }
                // At least 56 bits are held, more than any symbol needs (48).
                None => return Err(Error::Invalid("symbol longer than 48 bits")),
            }
        }
        // Bits above `nbits` may hold read-ahead bytes; the slow path ORs bytes in.
        self.bits &= (1u64 << self.nbits) - 1;
        loop {
            if self.pending > WSIZE - ROOM {
                return Ok(Some(Stop::WindowFull));
            }
            match self.symbol()? {
                Some(true) => {}
                Some(false) => return Ok(None),
                None => {
                    if *ip >= input.len() {
                        return Ok(Some(Stop::NeedInput));
                    }
                    self.bits |= (input[*ip] as u64) << self.nbits;
                    *ip += 1;
                    self.nbits += 8;
                }
            }
        }
    }

    /// Decodes one symbol if all its bits are held: `Some(true)` literal or match done,
    /// `Some(false)` end of block, `None` more bits needed (nothing consumed).
    #[inline(always)]
    fn symbol(&mut self) -> Result<Option<bool>, Error> {
        let Some(e) = self.lit.peek(self.bits, self.nbits)? else {
            return Ok(None);
        };
        let n = e_len(e);
        match e_kind(e) {
            K_LIT => {
                self.take(n);
                self.put(e_value(e) as u8);
                Ok(Some(true))
            }
            K_EOB => {
                self.take(n);
                Ok(Some(false))
            }
            _ => {
                let lx = e_extra(e);
                let mut used = n + lx;
                if used > self.nbits {
                    return Ok(None);
                }
                let len = e_value(e) as usize + ((self.bits >> n) & ((1u64 << lx) - 1)) as usize;
                let rest = self.bits >> used;
                let Some(d) = self.dist.peek(rest, self.nbits - used)? else {
                    if self.dist.count.iter().all(|&c| c == 0) {
                        return Err(Error::Invalid("distance code in a block without any"));
                    }
                    return Ok(None);
                };
                let dn = e_len(d);
                let dx = e_extra(d);
                if used + dn + dx > self.nbits {
                    return Ok(None);
                }
                let dist = e_value(d) as usize + ((rest >> dn) & ((1u64 << dx) - 1)) as usize;
                used += dn + dx;
                if dist as u64 > self.total_out.min(MAX_DIST) {
                    return Err(Error::Invalid("distance too far back"));
                }
                self.bits >>= used;
                self.nbits -= used;
                self.copy_match(dist, len);
                Ok(Some(true))
            }
        }
    }

    #[inline(always)]
    fn copy_match(&mut self, dist: usize, len: usize) {
        let dst = self.head;
        let src = dst.wrapping_sub(dist) & WMASK;
        let w = &mut self.win[..];
        if dist >= 8 && dst + len + 8 <= WSIZE && src + len + 8 <= WSIZE {
            // Eight bytes at a time; may write up to 7 bytes past the match, into ring space
            // that holds neither waiting output nor history (see ROOM).
            let mut i = 0;
            while i < len {
                let v: [u8; 8] = w[src + i..src + i + 8].try_into().unwrap();
                w[dst + i..dst + i + 8].copy_from_slice(&v);
                i += 8;
            }
        } else if dist == 1 && dst + len <= WSIZE {
            let b = w[src];
            w[dst..dst + len].fill(b);
        } else {
            for i in 0..len {
                w[(dst + i) & WMASK] = w[(src + i) & WMASK];
            }
        }
        self.head = (dst + len) & WMASK;
        self.pending += len;
        self.total_out += len as u64;
    }
}

/// Decodes a whole raw DEFLATE stream into a vector of at most `limit` bytes; returns it and
/// the number of input bytes the stream took.
pub fn inflate_to_vec(data: &[u8], limit: usize) -> Result<(Vec<u8>, usize), Error> {
    let mut d = Inflater::new();
    crate::decode_to_vec(data, limit, |i, o| d.inflate(i, o))
}
