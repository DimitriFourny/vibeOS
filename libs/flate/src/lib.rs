//! # vibe-flate — DEFLATE, gzip and zlib
//!
//! A pure library (`no_std` + `alloc`, no syscalls, no globals but constant tables), original
//! code following the RFCs:
//!
//! | module | what | reference |
//! |---|---|---|
//! | [`inflate`] | streaming DEFLATE decoder (stored, fixed, dynamic blocks) | RFC 1951 |
//! | [`deflate`] | streaming DEFLATE encoder: LZ77 hash chains, lazy matching, length-limited dynamic Huffman codes, fixed/stored blocks when smaller; levels 0..=9 | RFC 1951 |
//! | [`gzip`] | gzip members: header fields parsed and bounded, multi-member streams, CRC-32 and ISIZE checked | RFC 1952 |
//! | [`zlib`] | zlib streams (Adler-32) | RFC 1950 |
//! | [`crc32`] | CRC-32 (IEEE 802.3, reflected; gzip, zip, PNG), slicing by 8 | ISO 3309 |
//! | [`adler32`] | Adler-32 | RFC 1950 |
//!
//! ## One streaming shape
//!
//! Every coder has the same call: `coder.xxx(input, output, ...) -> Result<Progress, Error>`.
//! It takes what it can from `input` and writes what it can into `output`, and says how much
//! of each it used ([`Progress::consumed`], [`Progress::produced`]). Input is taken whole
//! unless the output fills up or the stream ends; the caller presents what is left on the next
//! call. Input may come in pieces of any size, output may be drained in pieces of any size
//! (one byte works). A call that neither consumed nor produced anything has taken all its
//! input and needs more (or the stream is complete, or `output` was empty). Memory is fixed
//! when the coder is made: whatever the compression ratio, a decoder holds its window and
//! tables, never the whole output.
//!
//! Decoding HTTP `Content-Encoding: gzip` body bytes as they arrive:
//!
//! ```ignore
//! let mut dec = vibe_flate::gzip::Decoder::new();
//! let mut out = [0u8; 16 * 1024];
//! for chunk in body_chunks {
//!     let mut rest = &chunk[..];
//!     loop {
//!         let p = dec.decode(rest, &mut out)?;
//!         rest = &rest[p.consumed..];
//!         deliver(&out[..p.produced]);
//!         if p.consumed == 0 && p.produced == 0 { break } // wants the next chunk
//!     }
//! }
//! dec.finish()?;   // the body ended: Ok only after a complete, verified member
//! ```
//!
//! **Errors** are values ([`Error`]), never panics, on any input: every malformed stream (bad
//! block type, over-subscribed or incomplete code sets, distances beyond the window or the
//! output so far, bad stored lengths, header fields out of bounds, checksum mismatches) is
//! reported; input that ends early is [`Error::Truncated`] from `finish`. A decoder reports an
//! error once it has delivered the output decoded before it (the call that meets it returns
//! that output; the next call returns the error, and every call after that too).

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod adler32;
pub mod crc32;
pub mod deflate;
pub mod gzip;
pub mod inflate;
mod tables;
pub mod zlib;

pub use deflate::{Deflater, Level};
pub use inflate::Inflater;

/// What one call of a streaming coder did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    /// Bytes taken from the input (the caller presents the rest again).
    pub consumed: usize,
    /// Bytes written to the start of the output.
    pub produced: usize,
    /// The stream is complete and all its output has been delivered (for a gzip decoder: a
    /// member just ended; another may follow).
    pub done: bool,
}

/// Why data could not be decoded (or a coder was misused).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Not a valid stream: what is wrong.
    Invalid(&'static str),
    /// The input ended inside the stream.
    Truncated,
    /// A checksum or length check failed: the data is corrupt.
    Checksum(&'static str),
    /// A valid stream using something this library does not do (a zlib preset dictionary).
    Unsupported(&'static str),
    /// The output would exceed the caller's limit (the `*_to_vec` helpers).
    TooLarge,
    /// Bytes after the last gzip member that do not start another member. Everything before
    /// them was decoded and verified; what to do with them is the caller's policy.
    TrailingData,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Error::Invalid(w) => write!(f, "invalid compressed data: {w}"),
            Error::Truncated => f.write_str("unexpected end of compressed data"),
            Error::Checksum(w) => write!(f, "corrupt data: {w}"),
            Error::Unsupported(w) => write!(f, "unsupported: {w}"),
            Error::TooLarge => f.write_str("decompressed data larger than allowed"),
            Error::TrailingData => f.write_str("trailing garbage after compressed data"),
        }
    }
}

/// Runs a decoder over a whole buffer into a vector of at most `limit` bytes; `Truncated` if
/// the stream does not end inside `data`.
pub(crate) fn decode_to_vec(
    data: &[u8],
    limit: usize,
    mut step: impl FnMut(&[u8], &mut [u8]) -> Result<Progress, Error>,
) -> Result<(alloc::vec::Vec<u8>, usize), Error> {
    let mut out = alloc::vec::Vec::new();
    let mut buf = alloc::vec![0u8; 32 * 1024];
    let mut pos = 0;
    loop {
        let p = step(&data[pos..], &mut buf)?;
        pos += p.consumed;
        if out.len() + p.produced > limit {
            return Err(Error::TooLarge);
        }
        out.extend_from_slice(&buf[..p.produced]);
        if p.done {
            return Ok((out, pos));
        }
        if p.consumed == 0 && p.produced == 0 {
            return Err(Error::Truncated);
        }
    }
}

/// Runs an encoder over a whole buffer.
pub(crate) fn encode_to_vec(
    data: &[u8],
    mut step: impl FnMut(&[u8], &mut [u8]) -> Result<Progress, Error>,
) -> alloc::vec::Vec<u8> {
    let mut out = alloc::vec::Vec::with_capacity(data.len() / 2 + 64);
    let mut buf = alloc::vec![0u8; 32 * 1024];
    let mut pos = 0;
    loop {
        // An encoder fed a whole input with `finish` cannot fail.
        let Ok(p) = step(&data[pos..], &mut buf) else {
            return out;
        };
        pos += p.consumed;
        out.extend_from_slice(&buf[..p.produced]);
        if p.done {
            return out;
        }
    }
}
