//! gzip (RFC 1952): members of a header, a DEFLATE stream and a trailer (CRC-32 and size of
//! the uncompressed data, mod 2^32).
//!
//! **Header**: magic `1f 8b`, method 8 (DEFLATE) only, reserved flag bits must be zero. Every
//! field is parsed: `FEXTRA` (skipped, at most 65535 bytes by its 16-bit length), `FNAME` and
//! `FCOMMENT` (zero-terminated: at most [`MAX_FIELD`] bytes or the stream is refused; the first
//! [`KEEP_FIELD`] bytes are kept), `FHCRC` (checked). So a header costs a bounded amount of
//! memory whatever it claims.
//!
//! **Several members** (what `cat a.gz b.gz` makes) decode to the concatenation of their
//! data, each checked on its own. **After the last member**, zero bytes are skipped (padding
//! from tapes and block devices); anything else is [`Error::TrailingData`], reported after
//! every member before it was delivered and verified: the caller decides whether that is
//! fatal (`gzip -d` warns and keeps the output, as GNU gzip does).

use alloc::vec::Vec;

use crate::crc32::Crc32;
use crate::deflate::{Deflater, Level};
use crate::inflate::Inflater;
use crate::{Error, Progress};

/// Longest `FNAME` or `FCOMMENT` accepted.
pub const MAX_FIELD: usize = 64 * 1024;
/// Bytes of `FNAME` and `FCOMMENT` kept in [`Header`].
pub const KEEP_FIELD: usize = 1024;

const FTEXT: u8 = 1;
const FHCRC: u8 = 2;
const FEXTRA: u8 = 4;
const FNAME: u8 = 8;
const FCOMMENT: u8 = 16;

/// Operating system byte: "unknown".
pub const OS_UNKNOWN: u8 = 255;

/// The fields of a member header.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Header {
    /// Modification time of the original file, seconds since the Unix epoch (0 = none).
    pub mtime: u32,
    pub xfl: u8,
    pub os: u8,
    /// The data is probably text (`FTEXT`).
    pub text: bool,
    /// `FEXTRA` was present (its bytes are skipped).
    pub extra: bool,
    /// Original file name (without the terminating zero; at most [`KEEP_FIELD`] bytes kept).
    pub name: Option<Vec<u8>>,
    pub comment: Option<Vec<u8>>,
}

impl Header {
    /// A header naming the original file. A zero byte in `name` ends it.
    pub fn with_name(name: &[u8], mtime: u32) -> Header {
        let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
        Header {
            mtime,
            os: OS_UNKNOWN,
            name: Some(name[..end].to_vec()),
            ..Header::default()
        }
    }

    fn encode(&self, level: Level) -> Vec<u8> {
        let mut h = Vec::with_capacity(16);
        let mut flg = 0;
        if self.text {
            flg |= FTEXT;
        }
        if self.name.is_some() {
            flg |= FNAME;
        }
        if self.comment.is_some() {
            flg |= FCOMMENT;
        }
        let xfl = match level.get() {
            9 => 2,
            1 => 4,
            _ => 0,
        };
        h.extend_from_slice(&[0x1f, 0x8b, 8, flg]);
        h.extend_from_slice(&self.mtime.to_le_bytes());
        h.extend_from_slice(&[xfl, self.os]);
        for f in [&self.name, &self.comment].into_iter().flatten() {
            let end = f.iter().position(|&b| b == 0).unwrap_or(f.len());
            h.extend_from_slice(&f[..end]);
            h.push(0);
        }
        h
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HState {
    Fixed,
    XLen,
    Extra(usize),
    Name,
    Comment,
    Crc,
    Done,
}

/// Parses a member header byte by byte.
struct HeaderParser {
    state: HState,
    buf: [u8; 10],
    n: usize,
    flags: u8,
    crc: Crc32,
    field: usize,
    header: Header,
}

impl HeaderParser {
    fn new() -> Self {
        HeaderParser {
            state: HState::Fixed,
            buf: [0; 10],
            n: 0,
            flags: 0,
            crc: Crc32::new(),
            field: 0,
            header: Header::default(),
        }
    }

    /// Bytes consumed; the header is complete when `state == Done`.
    fn feed(&mut self, input: &[u8]) -> Result<usize, Error> {
        let mut i = 0;
        while i < input.len() && self.state != HState::Done {
            let b = input[i];
            i += 1;
            if self.state != HState::Crc {
                self.crc.update(&[b]);
            }
            match self.state {
                HState::Fixed => {
                    self.buf[self.n] = b;
                    self.n += 1;
                    if self.n == 2 && self.buf[..2] != [0x1f, 0x8b] {
                        return Err(Error::Invalid("not in gzip format"));
                    }
                    if self.n == 3 && b != 8 {
                        return Err(Error::Unsupported(
                            "gzip compression method other than deflate",
                        ));
                    }
                    if self.n == 4 && b & 0xe0 != 0 {
                        return Err(Error::Invalid("reserved gzip header flags set"));
                    }
                    if self.n == 10 {
                        let h = &self.buf;
                        self.flags = h[3];
                        self.header.mtime = u32::from_le_bytes([h[4], h[5], h[6], h[7]]);
                        self.header.xfl = h[8];
                        self.header.os = h[9];
                        self.header.text = self.flags & FTEXT != 0;
                        self.header.extra = self.flags & FEXTRA != 0;
                        self.n = 0;
                        self.next_after(HState::Fixed);
                    }
                }
                HState::XLen => {
                    self.buf[self.n] = b;
                    self.n += 1;
                    if self.n == 2 {
                        let len = u16::from_le_bytes([self.buf[0], self.buf[1]]) as usize;
                        self.n = 0;
                        if len == 0 {
                            self.next_after(HState::Extra(0));
                        } else {
                            self.state = HState::Extra(len);
                        }
                    }
                }
                HState::Extra(left) => {
                    if left == 1 {
                        self.next_after(HState::Extra(0));
                    } else {
                        self.state = HState::Extra(left - 1);
                    }
                }
                HState::Name | HState::Comment => {
                    let s = self.state;
                    if b == 0 {
                        self.field = 0;
                        self.next_after(s);
                    } else {
                        self.field += 1;
                        if self.field > MAX_FIELD {
                            return Err(Error::Invalid("gzip header field too long"));
                        }
                        let f = if s == HState::Name {
                            self.header.name.get_or_insert_with(Vec::new)
                        } else {
                            self.header.comment.get_or_insert_with(Vec::new)
                        };
                        if f.len() < KEEP_FIELD {
                            f.push(b);
                        }
                    }
                }
                HState::Crc => {
                    self.buf[self.n] = b;
                    self.n += 1;
                    if self.n == 2 {
                        let want = u16::from_le_bytes([self.buf[0], self.buf[1]]);
                        if want != self.crc.value() as u16 {
                            return Err(Error::Checksum("gzip header CRC mismatch"));
                        }
                        self.state = HState::Done;
                    }
                }
                HState::Done => {}
            }
        }
        Ok(i)
    }

    /// The state after `s`, by the flags.
    fn next_after(&mut self, s: HState) {
        let order = [
            (HState::XLen, FEXTRA),
            (HState::Name, FNAME),
            (HState::Comment, FCOMMENT),
            (HState::Crc, FHCRC),
        ];
        let from = match s {
            HState::Fixed => 0,
            HState::XLen | HState::Extra(_) => 1,
            HState::Name => 2,
            HState::Comment => 3,
            _ => 4,
        };
        // A name or comment field starts empty even when its first byte ends it.
        for &(st, f) in &order[from..] {
            if self.flags & f != 0 {
                match st {
                    HState::Name => self.header.name = Some(Vec::new()),
                    HState::Comment => self.header.comment = Some(Vec::new()),
                    _ => {}
                }
                self.state = st;
                return;
            }
        }
        self.state = HState::Done;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DState {
    Header,
    Body,
    Trailer(usize),
    /// Between members (or at the end).
    After,
    /// After a `1f` that may start another member.
    AfterMagic,
    ZeroPad,
}

/// A streaming gzip decoder (one or more members). See the module documentation.
pub struct Decoder {
    state: DState,
    hp: HeaderParser,
    inflater: Inflater,
    crc: Crc32,
    size: u32,
    trailer: [u8; 8],
    members: u64,
    header: Option<Header>,
    error: Option<Error>,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder {
    pub fn new() -> Decoder {
        Decoder {
            state: DState::Header,
            hp: HeaderParser::new(),
            inflater: Inflater::new(),
            crc: Crc32::new(),
            size: 0,
            trailer: [0; 8],
            members: 0,
            header: None,
            error: None,
        }
    }

    /// The header of the member being decoded (or the last one), once it is complete.
    pub fn header(&self) -> Option<&Header> {
        self.header.as_ref()
    }

    /// Complete members decoded and verified so far.
    pub fn members(&self) -> u64 {
        self.members
    }

    /// Decodes from `input` into `output` (see the crate documentation).
    /// [`Progress::done`]: a member just ended and all its output was delivered; another may
    /// follow, so call [`Decoder::finish`] when the input ends.
    pub fn decode(&mut self, input: &[u8], output: &mut [u8]) -> Result<Progress, Error> {
        if let Some(e) = self.error {
            return Err(e);
        }
        let mut ip = 0;
        let mut op = 0;
        let r = self.run(input, output, &mut ip, &mut op);
        let done = matches!(self.state, DState::After | DState::ZeroPad);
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

    fn run(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        ip: &mut usize,
        op: &mut usize,
    ) -> Result<(), Error> {
        loop {
            match self.state {
                DState::Header => {
                    *ip += self.hp.feed(&input[*ip..])?;
                    if self.hp.state != HState::Done {
                        return Ok(());
                    }
                    self.header = Some(core::mem::take(&mut self.hp.header));
                    self.inflater.reset();
                    self.crc = Crc32::new();
                    self.size = 0;
                    self.state = DState::Body;
                }
                DState::Body => {
                    let p = self.inflater.inflate(&input[*ip..], &mut output[*op..])?;
                    self.crc.update(&output[*op..*op + p.produced]);
                    self.size = self.size.wrapping_add(p.produced as u32);
                    *ip += p.consumed;
                    *op += p.produced;
                    if p.done {
                        // At most 7 bytes: all part of the 8-byte trailer.
                        let s = self.inflater.surplus();
                        self.trailer[..s.len()].copy_from_slice(s);
                        self.state = DState::Trailer(s.len());
                    } else if p.consumed == 0 && p.produced == 0 {
                        return Ok(());
                    }
                }
                DState::Trailer(mut n) => {
                    while n < 8 && *ip < input.len() {
                        self.trailer[n] = input[*ip];
                        n += 1;
                        *ip += 1;
                    }
                    if n < 8 {
                        self.state = DState::Trailer(n);
                        return Ok(());
                    }
                    let t = &self.trailer;
                    if u32::from_le_bytes([t[0], t[1], t[2], t[3]]) != self.crc.value() {
                        return Err(Error::Checksum("gzip CRC-32 mismatch"));
                    }
                    if u32::from_le_bytes([t[4], t[5], t[6], t[7]]) != self.size {
                        return Err(Error::Checksum("gzip length mismatch"));
                    }
                    self.members += 1;
                    self.state = DState::After;
                }
                DState::After => {
                    let Some(&b) = input.get(*ip) else {
                        return Ok(());
                    };
                    *ip += 1;
                    self.state = match b {
                        0x1f => DState::AfterMagic,
                        0 => DState::ZeroPad,
                        _ => return Err(Error::TrailingData),
                    };
                }
                DState::AfterMagic => {
                    let Some(&b) = input.get(*ip) else {
                        return Ok(());
                    };
                    if b != 0x8b {
                        return Err(Error::TrailingData);
                    }
                    self.hp = HeaderParser::new();
                    self.hp.feed(&[0x1f])?;
                    self.state = DState::Header;
                }
                DState::ZeroPad => {
                    let rest = &input[*ip..];
                    let zeros = rest.iter().take_while(|&&b| b == 0).count();
                    *ip += zeros;
                    if zeros < rest.len() {
                        return Err(Error::TrailingData);
                    }
                    return Ok(());
                }
            }
        }
    }

    /// The input has ended: `Ok` if at least one member was complete and nothing but zero
    /// padding followed; `Truncated` inside a member; the pending error otherwise.
    pub fn finish(&self) -> Result<(), Error> {
        if let Some(e) = self.error {
            return Err(e);
        }
        match self.state {
            DState::After | DState::ZeroPad => Ok(()),
            DState::AfterMagic => Err(Error::TrailingData),
            DState::Header
                if self.members == 0 && self.hp.n == 0 && self.hp.state == HState::Fixed =>
            {
                Err(Error::Invalid("empty input: not in gzip format"))
            }
            _ => Err(Error::Truncated),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EState {
    Header,
    Body,
    Trailer,
    Done,
}

/// A streaming gzip encoder (one member).
pub struct Encoder {
    state: EState,
    pending: Vec<u8>,
    pos: usize,
    deflater: Deflater,
    crc: Crc32,
    size: u32,
}

impl Encoder {
    pub fn new(level: Level, header: &Header) -> Encoder {
        Encoder {
            state: EState::Header,
            pending: header.encode(level),
            pos: 0,
            deflater: Deflater::new(level),
            crc: Crc32::new(),
            size: 0,
        }
    }

    /// Compresses `input` into `output`; `finish` as for [`Deflater::deflate`].
    pub fn encode(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        finish: bool,
    ) -> Result<Progress, Error> {
        let mut ip = 0;
        let mut op = 0;
        loop {
            match self.state {
                EState::Header | EState::Trailer => {
                    let n = (self.pending.len() - self.pos).min(output.len() - op);
                    output[op..op + n].copy_from_slice(&self.pending[self.pos..self.pos + n]);
                    op += n;
                    self.pos += n;
                    if self.pos < self.pending.len() {
                        break;
                    }
                    self.state = if self.state == EState::Header {
                        EState::Body
                    } else {
                        EState::Done
                    };
                }
                EState::Body => {
                    let p = self
                        .deflater
                        .deflate(&input[ip..], &mut output[op..], finish)?;
                    self.crc.update(&input[ip..ip + p.consumed]);
                    self.size = self.size.wrapping_add(p.consumed as u32);
                    ip += p.consumed;
                    op += p.produced;
                    if !p.done {
                        break;
                    }
                    self.pending.clear();
                    self.pending
                        .extend_from_slice(&self.crc.value().to_le_bytes());
                    self.pending.extend_from_slice(&self.size.to_le_bytes());
                    self.pos = 0;
                    self.state = EState::Trailer;
                }
                EState::Done => break,
            }
        }
        Ok(Progress {
            consumed: ip,
            produced: op,
            done: self.state == EState::Done,
        })
    }
}

/// Compresses `data` into one gzip member (no name, no time).
pub fn compress(data: &[u8], level: Level) -> Vec<u8> {
    let h = Header {
        os: OS_UNKNOWN,
        ..Header::default()
    };
    let mut e = Encoder::new(level, &h);
    crate::encode_to_vec(data, |i, o| e.encode(i, o, true))
}

/// Decompresses all the members in `data` into at most `limit` bytes. Bytes after the last
/// member other than zero padding are [`Error::TrailingData`].
pub fn decompress(data: &[u8], limit: usize) -> Result<Vec<u8>, Error> {
    let mut d = Decoder::new();
    let mut out = Vec::new();
    let mut buf = alloc::vec![0u8; 32 * 1024];
    let mut pos = 0;
    loop {
        let p = d.decode(&data[pos..], &mut buf)?;
        pos += p.consumed;
        if out.len() + p.produced > limit {
            return Err(Error::TooLarge);
        }
        out.extend_from_slice(&buf[..p.produced]);
        if p.consumed == 0 && p.produced == 0 {
            d.finish()?;
            return Ok(out);
        }
    }
}
