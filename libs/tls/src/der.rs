//! A strict DER reader (ITU-T X.690 section 10, the Distinguished Encoding Rules) for the
//! structures X.509 uses.
//!
//! Construction: the reader of webpki/rustls (`untrusted` + `der.rs`) and of Go's
//! `cryptobyte`: a cursor over a byte slice that hands out the *contents* of one
//! tag-length-value at a time, never recursing on its own — callers descend into the
//! structures they know, so nesting depth is bounded by the code, not by the input.
//!
//! Strictness (every rule is a test in `tests/x509_der.rs`):
//! * single-byte tags only (the high-tag-number form, low five bits `11111`, is refused: X.509
//!   never needs it);
//! * definite lengths only (the indefinite form `0x80` is BER);
//! * minimal lengths: the short form below 128, the long form only for 128 and above, with no
//!   leading zero byte and at most 4 length bytes (X.690 10.1);
//! * a length must fit in what is left of the input;
//! * INTEGERs minimal (X.690 8.3.2: no leading `00` before a byte below `0x80`, no leading `FF`
//!   before a byte at or above `0x80`), BOOLEAN `00` or `FF` only (X.690 11.1).
//!
//! Every function returns [`Error`] instead of panicking; nothing here allocates. All input is
//! public data: the code is variable time.

/// The input is not the DER this reader accepts. Deliberately carries no detail: callers map
/// it to `CertError::BadEncoding`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Error;

pub type Result<T> = core::result::Result<T, Error>;

pub const BOOLEAN: u8 = 0x01;
pub const INTEGER: u8 = 0x02;
pub const BIT_STRING: u8 = 0x03;
pub const OCTET_STRING: u8 = 0x04;
pub const NULL: u8 = 0x05;
pub const OID: u8 = 0x06;
pub const UTC_TIME: u8 = 0x17;
pub const GENERALIZED_TIME: u8 = 0x18;
pub const SEQUENCE: u8 = 0x30;
pub const SET: u8 = 0x31;

/// `[n]` context-specific, constructed (EXPLICIT tags, constructed IMPLICIT ones).
pub const fn context(n: u8) -> u8 {
    0xa0 | n
}

/// `[n]` context-specific, primitive (IMPLICIT tags on primitive types).
pub const fn context_primitive(n: u8) -> u8 {
    0x80 | n
}

/// One element: its tag, contents, and the whole encoding (tag and length included).
#[derive(Clone, Copy, Debug)]
pub struct Tlv<'a> {
    pub tag: u8,
    pub value: &'a [u8],
    pub raw: &'a [u8],
}

/// Splits the first TLV off `input`: `(element, rest)`.
pub fn split_tlv(input: &[u8]) -> Result<(Tlv<'_>, &[u8])> {
    let (&tag, after_tag) = input.split_first().ok_or(Error)?;
    if tag & 0x1f == 0x1f {
        return Err(Error); // high-tag-number form
    }
    let (&first, mut rest) = after_tag.split_first().ok_or(Error)?;
    let len = if first < 0x80 {
        first as usize
    } else {
        let n = (first & 0x7f) as usize;
        if n == 0 || n > 4 || rest.len() < n {
            return Err(Error); // indefinite, too long, or truncated
        }
        if rest[0] == 0 {
            return Err(Error); // leading zero length byte
        }
        let mut l = 0usize;
        for &b in &rest[..n] {
            l = (l << 8) | b as usize;
        }
        if l < 0x80 {
            return Err(Error); // long form for a short length
        }
        rest = &rest[n..];
        l
    };
    if len > rest.len() {
        return Err(Error);
    }
    let header = input.len() - rest.len();
    Ok((
        Tlv {
            tag,
            value: &rest[..len],
            raw: &input[..header + len],
        },
        &rest[len..],
    ))
}

/// A cursor over a sequence of TLVs (the contents of a SEQUENCE, or a whole document).
#[derive(Clone, Copy, Debug)]
pub struct Reader<'a> {
    data: &'a [u8],
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Reader<'a> {
        Reader { data }
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Fails unless everything was consumed (no trailing data).
    pub fn finish(&self) -> Result<()> {
        if self.data.is_empty() {
            Ok(())
        } else {
            Err(Error)
        }
    }

    pub fn peek_tag(&self) -> Option<u8> {
        self.data.first().copied()
    }

    /// The next element, whatever its tag.
    pub fn any(&mut self) -> Result<Tlv<'a>> {
        let (t, rest) = split_tlv(self.data)?;
        self.data = rest;
        Ok(t)
    }

    /// The next element, which must have tag `tag`.
    pub fn tlv(&mut self, tag: u8) -> Result<Tlv<'a>> {
        if self.peek_tag() != Some(tag) {
            return Err(Error);
        }
        self.any()
    }

    /// The contents of the next element, which must have tag `tag`.
    pub fn read(&mut self, tag: u8) -> Result<&'a [u8]> {
        Ok(self.tlv(tag)?.value)
    }

    /// The contents of the next element if it has tag `tag`.
    pub fn optional(&mut self, tag: u8) -> Result<Option<&'a [u8]>> {
        if self.peek_tag() == Some(tag) {
            Ok(Some(self.read(tag)?))
        } else {
            Ok(None)
        }
    }

    /// A SEQUENCE's contents as a new reader.
    pub fn sequence(&mut self) -> Result<Reader<'a>> {
        Ok(Reader::new(self.read(SEQUENCE)?))
    }

    /// A BOOLEAN (`00` or `FF` only).
    pub fn boolean(&mut self) -> Result<bool> {
        match self.read(BOOLEAN)? {
            [0x00] => Ok(false),
            [0xff] => Ok(true),
            _ => Err(Error),
        }
    }

    /// A non-negative INTEGER as its magnitude (minimal encoding, sign byte removed).
    pub fn unsigned_integer(&mut self) -> Result<&'a [u8]> {
        let v = self.read(INTEGER)?;
        unsigned(v)
    }

    /// A non-negative INTEGER that fits in a `u64`.
    pub fn small_unsigned(&mut self) -> Result<u64> {
        let m = self.unsigned_integer()?;
        if m.len() > 8 {
            return Err(Error);
        }
        Ok(m.iter().fold(0u64, |a, &b| (a << 8) | b as u64))
    }

    /// A BIT STRING whose unused-bit count is zero (keys, signatures).
    pub fn bit_string_octets(&mut self) -> Result<&'a [u8]> {
        match self.read(BIT_STRING)? {
            [0, rest @ ..] => Ok(rest),
            _ => Err(Error),
        }
    }
}

/// Checks an INTEGER's contents for minimal encoding (X.690 8.3.2).
pub fn integer_is_minimal(v: &[u8]) -> bool {
    match v {
        [] => false,
        [0x00, b, ..] => *b >= 0x80,
        [0xff, b, ..] => *b < 0x80,
        _ => true,
    }
}

/// The magnitude of a non-negative minimal INTEGER (the `00` sign byte removed).
pub fn unsigned(v: &[u8]) -> Result<&[u8]> {
    if !integer_is_minimal(v) || v[0] & 0x80 != 0 {
        return Err(Error);
    }
    if v[0] == 0 && v.len() > 1 {
        Ok(&v[1..])
    } else {
        Ok(v)
    }
}

/// A BIT STRING with named bits (keyUsage): returns the bits as a `u16`, bit 0 = the most
/// significant bit of the first content byte (X.680's numbering). The unused bits must be
/// zero. At most two content bytes (keyUsage has nine named bits).
pub fn named_bits(v: &[u8]) -> Result<u16> {
    let (&unused, bytes) = v.split_first().ok_or(Error)?;
    if unused > 7 || bytes.len() > 2 || (bytes.is_empty() && unused != 0) {
        return Err(Error);
    }
    if let Some(&last) = bytes.last()
        && last & ((1u8 << unused) - 1) != 0
    {
        return Err(Error);
    }
    let mut bits = 0u16;
    for (i, &b) in bytes.iter().enumerate() {
        for j in 0..8 {
            if b & (0x80 >> j) != 0 {
                bits |= 1 << (i * 8 + j);
            }
        }
    }
    Ok(bits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths() {
        assert!(split_tlv(&[0x04, 0x00]).is_ok());
        assert!(split_tlv(&[0x04, 0x01]).is_err()); // truncated
        assert!(split_tlv(&[0x04, 0x80]).is_err()); // indefinite
        assert!(split_tlv(&[0x04, 0x81, 0x05, 0, 0, 0, 0, 0]).is_err()); // non-minimal
        let mut v = std::vec![0x04, 0x81, 0x80];
        v.extend(std::iter::repeat_n(0, 0x80));
        assert!(split_tlv(&v).is_ok());
        assert!(split_tlv(&[0x04, 0x82, 0x00, 0x80]).is_err()); // leading zero
        assert!(split_tlv(&[0x04, 0x85, 1, 0, 0, 0, 0]).is_err()); // 5 length bytes
        assert!(split_tlv(&[0x1f, 0x01, 0x00]).is_err()); // high tag number
        assert!(split_tlv(&[]).is_err());
        assert!(split_tlv(&[0x30]).is_err());
    }

    #[test]
    fn integers_and_booleans() {
        assert_eq!(unsigned(&[0x00, 0x80]), Ok(&[0x80][..]));
        assert!(unsigned(&[0x00, 0x7f]).is_err());
        assert!(unsigned(&[0x80]).is_err());
        assert!(unsigned(&[]).is_err());
        assert_eq!(unsigned(&[0x00]), Ok(&[0x00][..]));
        assert!(integer_is_minimal(&[0xff, 0x00]));
        assert!(!integer_is_minimal(&[0xff, 0x80]));
        assert!(Reader::new(&[1, 1, 0x01]).boolean().is_err());
        assert_eq!(Reader::new(&[1, 1, 0xff]).boolean(), Ok(true));
        assert_eq!(named_bits(&[0x07, 0x80]), Ok(1));
        assert_eq!(named_bits(&[0x02, 0x84]), Ok(0b10_0001)); // bits 0 and 5
        assert!(named_bits(&[0x07, 0x81]).is_err());
        assert!(named_bits(&[0x08, 0x00]).is_err());
        assert_eq!(named_bits(&[0x07, 0x00, 0x80]), Ok(1 << 8));
        assert_eq!(
            Reader::new(&[3, 2, 0, 0xaa]).bit_string_octets(),
            Ok(&[0xaa][..])
        );
        assert!(Reader::new(&[3, 2, 1, 0xaa]).bit_string_octets().is_err());
        assert!(Reader::new(&[3, 0]).bit_string_octets().is_err());
    }
}
