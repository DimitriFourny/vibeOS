//! zlib streams (RFC 1950): a 2-byte header, a DEFLATE stream, the Adler-32 of the data
//! (big-endian). What PNG `IDAT` and HTTP `Content-Encoding: deflate` carry.
//!
//! The header must name method 8 with a window of at most 32 KiB and pass its check; a preset
//! dictionary (`FDICT`) is [`Error::Unsupported`]. Bytes after the trailer are not consumed
//! (but see [`Decoder::surplus`]).

use alloc::vec::Vec;

use crate::adler32::Adler32;
use crate::deflate::{Deflater, Level};
use crate::inflate::Inflater;
use crate::{Error, Progress};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DState {
    Header(usize),
    Body,
    Trailer(usize),
    Done,
}

/// A streaming zlib decoder.
pub struct Decoder {
    state: DState,
    buf: [u8; 4],
    inflater: Inflater,
    adler: Adler32,
    /// Bytes after the stream that were consumed (see [`Decoder::surplus`]).
    surplus: usize,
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
            state: DState::Header(0),
            buf: [0; 4],
            inflater: Inflater::new(),
            adler: Adler32::new(),
            surplus: 0,
            error: None,
        }
    }

    /// Decodes from `input` into `output` (see the crate documentation). After the stream,
    /// nothing more is consumed.
    pub fn decode(&mut self, input: &[u8], output: &mut [u8]) -> Result<Progress, Error> {
        if let Some(e) = self.error {
            return Err(e);
        }
        let mut ip = 0;
        let mut op = 0;
        let r = self.run(input, output, &mut ip, &mut op);
        match r {
            Ok(()) => Ok(Progress {
                consumed: ip,
                produced: op,
                done: self.state == DState::Done,
            }),
            Err(e) => {
                self.error = Some(e);
                if op > 0 {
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
                DState::Header(mut n) => {
                    while n < 2 && *ip < input.len() {
                        self.buf[n] = input[*ip];
                        n += 1;
                        *ip += 1;
                    }
                    if n < 2 {
                        self.state = DState::Header(n);
                        return Ok(());
                    }
                    let (cmf, flg) = (self.buf[0], self.buf[1]);
                    if cmf & 15 != 8 {
                        return Err(Error::Invalid("zlib method is not deflate"));
                    }
                    if cmf >> 4 > 7 {
                        return Err(Error::Invalid("zlib window larger than 32 KiB"));
                    }
                    if !((cmf as u16) << 8 | flg as u16).is_multiple_of(31) {
                        return Err(Error::Invalid("zlib header check failed"));
                    }
                    if flg & 0x20 != 0 {
                        return Err(Error::Unsupported("zlib preset dictionary"));
                    }
                    self.state = DState::Body;
                }
                DState::Body => {
                    let p = self.inflater.inflate(&input[*ip..], &mut output[*op..])?;
                    self.adler.update(&output[*op..*op + p.produced]);
                    *ip += p.consumed;
                    *op += p.produced;
                    if p.done {
                        let s = self.inflater.surplus();
                        let n = s.len().min(4);
                        self.buf[..n].copy_from_slice(&s[..n]);
                        self.surplus = s.len() - n;
                        self.state = DState::Trailer(n);
                    } else if p.consumed == 0 && p.produced == 0 {
                        return Ok(());
                    }
                }
                DState::Trailer(mut n) => {
                    while n < 4 && *ip < input.len() {
                        self.buf[n] = input[*ip];
                        n += 1;
                        *ip += 1;
                    }
                    if n < 4 {
                        self.state = DState::Trailer(n);
                        return Ok(());
                    }
                    if u32::from_be_bytes(self.buf) != self.adler.value() {
                        return Err(Error::Checksum("zlib Adler-32 mismatch"));
                    }
                    self.state = DState::Done;
                }
                DState::Done => return Ok(()),
            }
        }
    }

    /// Bytes after the end of the stream that were consumed with it (rare: at most 3), which
    /// belong to whatever follows.
    pub fn surplus(&self) -> &[u8] {
        let s = self.inflater.surplus();
        &s[s.len() - self.surplus..]
    }

    /// `Ok` if the stream is complete; `Truncated` otherwise (or the pending error).
    pub fn finish(&self) -> Result<(), Error> {
        if let Some(e) = self.error {
            return Err(e);
        }
        if self.state == DState::Done {
            Ok(())
        } else {
            Err(Error::Truncated)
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

/// A streaming zlib encoder.
pub struct Encoder {
    state: EState,
    pending: [u8; 4],
    len: usize,
    pos: usize,
    deflater: Deflater,
    adler: Adler32,
}

impl Encoder {
    pub fn new(level: Level) -> Encoder {
        // CINFO 7 (32 KiB window), FLEVEL by level, FCHECK making the pair a multiple of 31.
        let flevel: u16 = match level.get() {
            0 | 1 => 0,
            2..=5 => 1,
            6 => 2,
            _ => 3,
        };
        let mut h = 0x7800u16 | flevel << 6;
        h += (31 - h % 31) % 31;
        let b = h.to_be_bytes();
        Encoder {
            state: EState::Header,
            pending: [b[0], b[1], 0, 0],
            len: 2,
            pos: 0,
            deflater: Deflater::new(level),
            adler: Adler32::new(),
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
                    let n = (self.len - self.pos).min(output.len() - op);
                    output[op..op + n].copy_from_slice(&self.pending[self.pos..self.pos + n]);
                    op += n;
                    self.pos += n;
                    if self.pos < self.len {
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
                    self.adler.update(&input[ip..ip + p.consumed]);
                    ip += p.consumed;
                    op += p.produced;
                    if !p.done {
                        break;
                    }
                    self.pending = self.adler.value().to_be_bytes();
                    self.len = 4;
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

/// Compresses `data` into a zlib stream.
pub fn compress(data: &[u8], level: Level) -> Vec<u8> {
    let mut e = Encoder::new(level);
    crate::encode_to_vec(data, |i, o| e.encode(i, o, true))
}

/// Decompresses a zlib stream into at most `limit` bytes; returns the data and the bytes of
/// `data` the stream took.
pub fn decompress(data: &[u8], limit: usize) -> Result<(Vec<u8>, usize), Error> {
    let mut d = Decoder::new();
    let (v, used) = crate::decode_to_vec(data, limit, |i, o| d.decode(i, o))?;
    Ok((v, used - d.surplus().len()))
}
