//! The TLS presentation language (RFC 8446 section 3): big-endian integers and
//! length-prefixed vectors. [`Reader`] checks every length against what is left before
//! slicing, so a hostile length never panics or reads past the message; any shortfall is a
//! `decode_error`. Writers append to a `Vec` and patch length prefixes afterwards.

use alloc::vec::Vec;

use crate::error::{Error, Result};

const SHORT: Error = Error::decode("message too short");

pub(crate) struct Reader<'a> {
    b: &'a [u8],
}

impl<'a> Reader<'a> {
    pub fn new(b: &'a [u8]) -> Reader<'a> {
        Reader { b }
    }

    pub fn is_empty(&self) -> bool {
        self.b.is_empty()
    }

    pub fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if n > self.b.len() {
            return Err(SHORT);
        }
        let (h, t) = self.b.split_at(n);
        self.b = t;
        Ok(h)
    }

    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    pub fn u16(&mut self) -> Result<u16> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    pub fn u24(&mut self) -> Result<usize> {
        let b = self.take(3)?;
        Ok((b[0] as usize) << 16 | (b[1] as usize) << 8 | b[2] as usize)
    }

    pub fn u32(&mut self) -> Result<u32> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn vec8(&mut self) -> Result<&'a [u8]> {
        let n = self.u8()? as usize;
        self.take(n)
    }

    pub fn vec16(&mut self) -> Result<&'a [u8]> {
        let n = self.u16()? as usize;
        self.take(n)
    }

    pub fn vec24(&mut self) -> Result<&'a [u8]> {
        let n = self.u24()?;
        self.take(n)
    }

    /// The message must end here (trailing bytes are a `decode_error`).
    pub fn finish(&self) -> Result<()> {
        if self.b.is_empty() {
            Ok(())
        } else {
            Err(Error::decode("trailing bytes in a message"))
        }
    }
}

pub(crate) fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_be_bytes());
}

pub(crate) fn put_u24(out: &mut Vec<u8>, v: usize) {
    out.extend_from_slice(&[(v >> 16) as u8, (v >> 8) as u8, v as u8]);
}

/// Starts a vector with an `n`-byte length prefix; returns where the body starts.
pub(crate) fn begin(out: &mut Vec<u8>, n: usize) -> usize {
    out.extend(core::iter::repeat_n(0u8, n));
    out.len()
}

/// Fills in the `n`-byte length prefix of the vector started at `start`.
pub(crate) fn end(out: &mut [u8], start: usize, n: usize) {
    let len = out.len() - start;
    debug_assert!(n < 8 && len < (1usize << (8 * n)));
    for i in 0..n {
        out[start - 1 - i] = (len >> (8 * i)) as u8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_bounds() {
        let mut r = Reader::new(&[0, 3, 1, 2]);
        assert_eq!(r.vec16(), Err(SHORT));
        let mut r = Reader::new(&[2, 1, 2, 9]);
        assert_eq!(r.vec8().unwrap(), &[1, 2]);
        assert!(r.finish().is_err());
        assert_eq!(r.u8().unwrap(), 9);
        assert!(r.finish().is_ok());
        assert_eq!(r.u8(), Err(SHORT));
        let mut r = Reader::new(&[0xff, 0xff, 0xff]);
        assert_eq!(r.vec24(), Err(SHORT));
    }

    #[test]
    fn writer_lengths() {
        let mut v = Vec::new();
        let s = begin(&mut v, 3);
        v.extend_from_slice(&[7; 300]);
        end(&mut v, s, 3);
        assert_eq!(&v[..3], &[0, 1, 44]);
        let mut r = Reader::new(&v);
        assert_eq!(r.vec24().unwrap().len(), 300);
    }
}
