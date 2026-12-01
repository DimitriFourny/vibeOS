//! RFC 4251 section 5 data types: a bounds-checked reader (every length is checked against
//! what is left before anything is sliced, so hostile input yields an error, never a panic
//! or an allocation) and append-only writers. Plus base64 (RFC 4648) for key files and
//! fingerprints.

use alloc::string::String;
use alloc::vec::Vec;

use crate::error::{Error, Result};

/// Reads SSH data types from a message, front to back.
pub struct Reader<'a> {
    buf: &'a [u8],
}

const TRUNCATED: Error = Error::proto("truncated message");

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Reader<'a> {
        Reader { buf }
    }

    pub fn u8(&mut self) -> Result<u8> {
        let (&b, rest) = self.buf.split_first().ok_or(TRUNCATED)?;
        self.buf = rest;
        Ok(b)
    }

    /// RFC 4251: any non-zero value is TRUE.
    pub fn bool(&mut self) -> Result<bool> {
        Ok(self.u8()? != 0)
    }

    pub fn u32(&mut self) -> Result<u32> {
        let b = self.bytes(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        if n > self.buf.len() {
            return Err(TRUNCATED);
        }
        let (a, b) = self.buf.split_at(n);
        self.buf = b;
        Ok(a)
    }

    /// A `string` (length-prefixed bytes), borrowed.
    pub fn string(&mut self) -> Result<&'a [u8]> {
        let n = self.u32()? as usize;
        self.bytes(n)
    }

    /// A `string` that must be UTF-8 and at most `max` bytes.
    pub fn utf8(&mut self, max: usize) -> Result<&'a str> {
        let s = self.string()?;
        if s.len() > max {
            return Err(Error::proto("string too long"));
        }
        core::str::from_utf8(s).map_err(|_| Error::proto("string is not UTF-8"))
    }

    /// A `string` of exactly `N` bytes.
    pub fn fixed<const N: usize>(&mut self) -> Result<&'a [u8; N]> {
        let s = self.string()?;
        s.try_into().map_err(|_| Error::proto("bad field length"))
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    pub fn rest(&self) -> &'a [u8] {
        self.buf
    }

    /// Fails if anything is left (messages are parsed exactly).
    pub fn finish(&self) -> Result<()> {
        if self.buf.is_empty() {
            Ok(())
        } else {
            Err(Error::proto("trailing bytes in message"))
        }
    }
}

pub fn put_u8(o: &mut Vec<u8>, v: u8) {
    o.push(v);
}

pub fn put_bool(o: &mut Vec<u8>, v: bool) {
    o.push(v as u8);
}

pub fn put_u32(o: &mut Vec<u8>, v: u32) {
    o.extend_from_slice(&v.to_be_bytes());
}

pub fn put_string(o: &mut Vec<u8>, s: &[u8]) {
    put_u32(o, s.len() as u32);
    o.extend_from_slice(s);
}

/// The RFC 4251 `mpint` encoding (length included) of the unsigned big-endian number `be`
/// (at most 32 bytes) into `out`; returns the used prefix. Used for the X25519 shared
/// secret (RFC 8731 section 3.1), so it works in a fixed buffer the caller erases.
///
/// Not constant time in the number of leading zero bytes (one in 256 secrets has one): the
/// encoding's length depends on it by definition and the exchange hash runs over it, as in
/// every SSH implementation.
pub fn mpint32<'o>(be: &[u8; 32], out: &'o mut [u8; 37]) -> &'o [u8] {
    let skip = be.iter().take_while(|&&b| b == 0).count();
    let digits = &be[skip..];
    let pad = digits.first().is_some_and(|b| b & 0x80 != 0) as usize;
    let len = digits.len() + pad;
    out[..4].copy_from_slice(&(len as u32).to_be_bytes());
    out[4] = 0;
    out[4 + pad..4 + len].copy_from_slice(digits);
    &out[..4 + len]
}

/// Whether `list` (an SSH name-list) contains `name`.
pub fn list_has(list: &[u8], name: &str) -> bool {
    list.split(|&b| b == b',').any(|n| n == name.as_bytes())
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64, with `=` padding when `pad`.
pub fn base64_encode(data: &[u8], pad: bool) -> String {
    let mut s = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..=c.len() {
            s.push(B64[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
        if pad {
            for _ in c.len()..3 {
                s.push('=');
            }
        }
    }
    s
}

/// Strict standard base64: padding optional but, if present, correct; no whitespace; unused
/// trailing bits must be zero (so every encoding is canonical). `None` on any defect.
pub fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    let body = b
        .strip_suffix(b"==")
        .or_else(|| b.strip_suffix(b"="))
        .unwrap_or(b);
    if body.len() != b.len() && !b.len().is_multiple_of(4) {
        return None;
    }
    if body.len() % 4 == 1 {
        return None;
    }
    let val = |c: u8| B64.iter().position(|&x| x == c).map(|v| v as u32);
    let mut out = Vec::with_capacity(body.len() * 3 / 4);
    for chunk in body.chunks(4) {
        let mut n = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            n |= val(c)? << (18 - 6 * i);
        }
        let bytes = chunk.len() - 1;
        // Bits below the last full byte must be zero.
        if n & ((1 << (24 - 8 * bytes)) - 1) != 0 {
            return None;
        }
        for i in 0..bytes {
            out.push((n >> (16 - 8 * i)) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_rejects_truncation_everywhere() {
        let mut w = Vec::new();
        put_u32(&mut w, 7);
        put_string(&mut w, b"hello");
        put_bool(&mut w, true);
        for cut in 0..w.len() {
            let mut r = Reader::new(&w[..cut]);
            let ok = r.u32().is_ok() && r.string().is_ok() && r.bool().is_ok();
            assert!(!ok, "cut at {cut} parsed");
        }
        let mut r = Reader::new(&w);
        assert_eq!(r.u32().unwrap(), 7);
        assert_eq!(r.string().unwrap(), b"hello");
        assert!(r.bool().unwrap());
        r.finish().unwrap();
        // A length larger than the message.
        let mut r = Reader::new(&[0xff, 0xff, 0xff, 0xff, 1, 2]);
        assert!(r.string().is_err());
    }

    #[test]
    fn mpint_rfc4251_examples() {
        let enc = |v: &[u8]| {
            let mut be = [0u8; 32];
            be[32 - v.len()..].copy_from_slice(v);
            let mut o = [0u8; 37];
            mpint32(&be, &mut o).to_vec()
        };
        assert_eq!(enc(&[]), [0, 0, 0, 0]);
        assert_eq!(
            enc(&[0x09, 0xa3, 0x78, 0xf9, 0xb2, 0xe3, 0x32, 0xa7]),
            [0, 0, 0, 8, 0x09, 0xa3, 0x78, 0xf9, 0xb2, 0xe3, 0x32, 0xa7]
        );
        assert_eq!(enc(&[0x80]), [0, 0, 0, 2, 0, 0x80]);
        let full = [0xffu8; 32];
        let mut o = [0u8; 37];
        let e = mpint32(&full, &mut o);
        assert_eq!(e.len(), 37);
        assert_eq!(&e[..5], &[0, 0, 0, 33, 0]);
    }

    #[test]
    fn base64_round_trip_and_strictness() {
        for n in 0..40 {
            let d: Vec<u8> = (0..n).map(|i| (i * 37 + 11) as u8).collect();
            for pad in [true, false] {
                let e = base64_encode(&d, pad);
                assert_eq!(base64_decode(&e).unwrap(), d);
            }
        }
        assert_eq!(base64_encode(b"foobar", true), "Zm9vYmFy");
        assert_eq!(base64_encode(b"fo", true), "Zm8=");
        assert_eq!(base64_encode(b"f", false), "Zg");
        assert!(base64_decode("Zm8").is_some());
        assert!(base64_decode("Zm9=").is_none(), "non-zero trailing bits");
        assert!(base64_decode("Zm8==").is_none());
        assert!(base64_decode("Z").is_none());
        assert!(base64_decode("Zm 8=").is_none());
        assert!(base64_decode("Zm8=Zm8=").is_none());
    }
}
