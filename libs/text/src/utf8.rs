//! Text as units: a Unicode scalar value, or one byte of invalid UTF-8 (`INVALID + byte`), so
//! every byte string decodes without loss and without panicking.

use alloc::vec::Vec;

/// Units at or above this value are invalid bytes: `INVALID + byte`.
pub const INVALID: u32 = 0x11_0000;
/// "No unit" (before the start or past the end of a haystack).
pub const NONE: u32 = u32::MAX;

/// Decodes the unit at `s[i]` (`i < s.len()`): `(unit, length in bytes)`.
#[inline]
pub fn decode(s: &[u8], i: usize) -> (u32, usize) {
    let b0 = s[i];
    if b0 < 0x80 {
        return (b0 as u32, 1);
    }
    let cont = |k: usize| s.get(i + k).copied().filter(|b| b & 0xC0 == 0x80);
    let bad = (INVALID + b0 as u32, 1);
    match b0 {
        0xC2..=0xDF => match cont(1) {
            Some(b1) => ((((b0 & 0x1F) as u32) << 6) | (b1 & 0x3F) as u32, 2),
            None => bad,
        },
        0xE0..=0xEF => {
            let Some(b1) = cont(1) else { return bad };
            if (b0 == 0xE0 && b1 < 0xA0) || (b0 == 0xED && b1 > 0x9F) {
                return bad;
            }
            let Some(b2) = cont(2) else { return bad };
            (
                (((b0 & 0x0F) as u32) << 12) | (((b1 & 0x3F) as u32) << 6) | (b2 & 0x3F) as u32,
                3,
            )
        }
        0xF0..=0xF4 => {
            let Some(b1) = cont(1) else { return bad };
            if (b0 == 0xF0 && b1 < 0x90) || (b0 == 0xF4 && b1 > 0x8F) {
                return bad;
            }
            let (Some(b2), Some(b3)) = (cont(2), cont(3)) else {
                return bad;
            };
            (
                (((b0 & 0x07) as u32) << 18)
                    | (((b1 & 0x3F) as u32) << 12)
                    | (((b2 & 0x3F) as u32) << 6)
                    | (b3 & 0x3F) as u32,
                4,
            )
        }
        _ => bad,
    }
}

/// The unit that ends at `s[..i]`, `NONE` at the start.
pub fn before(s: &[u8], i: usize) -> u32 {
    if i == 0 {
        return NONE;
    }
    for back in 2..=4.min(i) {
        let j = i - back;
        if s[j] & 0xC0 != 0x80 {
            let (u, n) = decode(s, j);
            if n == back {
                return u;
            }
            break;
        }
    }
    let b = s[i - 1];
    if b < 0x80 {
        b as u32
    } else {
        INVALID + b as u32
    }
}

/// Appends the bytes of a unit.
pub fn push(out: &mut Vec<u8>, u: u32) {
    if u >= INVALID {
        out.push((u - INVALID) as u8);
    } else if let Some(c) = char::from_u32(u) {
        let mut b = [0u8; 4];
        out.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
    }
}

/// Simple (one-to-one) lower case of a unit.
#[inline]
pub fn lower(u: u32) -> u32 {
    if u < 0x80 {
        return (u as u8).to_ascii_lowercase() as u32;
    }
    one(char::from_u32(u).map(|c| c.to_lowercase()), u)
}

/// Simple (one-to-one) upper case of a unit.
#[inline]
pub fn upper(u: u32) -> u32 {
    if u < 0x80 {
        return (u as u8).to_ascii_uppercase() as u32;
    }
    one(char::from_u32(u).map(|c| c.to_uppercase()), u)
}

fn one(it: Option<impl Iterator<Item = char>>, u: u32) -> u32 {
    let Some(mut it) = it else { return u };
    match (it.next(), it.next()) {
        (Some(c), None) => c as u32,
        _ => u,
    }
}

/// Length in bytes of the unit at `s[i]` (1 past the end).
#[inline]
pub fn len_at(s: &[u8], i: usize) -> usize {
    if i < s.len() { decode(s, i).1 } else { 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_valid_and_invalid() {
        let s = "aé€😀".as_bytes();
        let mut i = 0;
        let mut got = Vec::new();
        while i < s.len() {
            let (u, n) = decode(s, i);
            got.push(u);
            i += n;
        }
        assert_eq!(got, ['a' as u32, 'é' as u32, '€' as u32, '😀' as u32]);
        // Overlong, surrogate, truncated, stray continuation, too large.
        for bad in [
            &b"\xC0\x80"[..],
            b"\xED\xA0\x80",
            b"\xE2\x82",
            b"\x80",
            b"\xF5\x80\x80\x80",
            b"\xF4\x90\x80\x80",
            b"\xE0\x80\x80",
        ] {
            assert_eq!(decode(bad, 0), (INVALID + bad[0] as u32, 1), "{bad:?}");
        }
        assert_eq!(before(s, 3), 'é' as u32);
        assert_eq!(before(s, s.len()), '😀' as u32);
        assert_eq!(before(b"a\x80", 2), INVALID + 0x80);
        assert_eq!(before(b"\xE2\x82", 2), INVALID + 0x82);
        assert_eq!(before(b"x", 0), NONE);
        let mut v = Vec::new();
        push(&mut v, 'é' as u32);
        push(&mut v, INVALID + 0xFF);
        assert_eq!(v, b"\xC3\xA9\xFF");
        assert_eq!(lower('Ä' as u32), 'ä' as u32);
        assert_eq!(upper('ß' as u32), 'ß' as u32);
    }
}
