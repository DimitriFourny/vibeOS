//! PEM certificates (RFC 7468 section 2, "strict" textual encoding with lax whitespace).
//!
//! [`certificates`] returns the DER of every well-formed `CERTIFICATE` block. Text outside
//! the blocks is ignored (bundles carry comments and titles). Inside a block only base64
//! characters and whitespace are allowed: headers (`Proc-Type:` ...), stray characters,
//! padding anywhere but at the end, non-zero trailing bits (a non-canonical encoding) or a
//! missing END line make the block malformed, and it is skipped. Everything is public data.

use alloc::vec::Vec;

const BEGIN: &[u8] = b"-----BEGIN CERTIFICATE-----";
const END: &[u8] = b"-----END CERTIFICATE-----";
/// Largest certificate accepted (the X.509 parser's own limit is lower).
const MAX_DER: usize = 64 * 1024;

/// Every well-formed certificate block of `text`, decoded. One pass: the scan looks at each
/// byte once (a marker is recognised where a `-` starts one), and each block body is decoded
/// once; a BEGIN inside an open block restarts the block there (the first one had no END).
pub fn certificates(text: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut open: Option<usize> = None; // where the current block's body starts
    let mut i = 0;
    while i < text.len() {
        if text[i] != b'-' {
            i += 1;
            continue;
        }
        let rest = &text[i..];
        if rest.starts_with(BEGIN) {
            i += BEGIN.len();
            open = Some(i);
        } else if rest.starts_with(END) {
            if let Some(start) = open.take()
                && let Some(der) = base64_decode(&text[start..i])
                && !der.is_empty()
            {
                out.push(der);
            }
            i += END.len();
        } else {
            i += 1;
        }
    }
    out
}

fn value(c: u8) -> Option<u8> {
    Some(match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        _ => return None,
    })
}

/// Strict base64 (RFC 4648 section 4) with whitespace skipped; `None` if malformed.
pub fn base64_decode(text: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity((text.len() / 4 * 3).min(MAX_DER + 3));
    let mut acc = 0u32;
    let mut n = 0usize; // sextets in the current quantum
    let mut pad = 0usize;
    for &c in text {
        if matches!(c, b' ' | b'\t' | b'\r' | b'\n') {
            continue;
        }
        if c == b'=' {
            pad += 1;
            if pad > 2 || n < 2 {
                return None;
            }
            continue;
        }
        if pad > 0 {
            return None; // data after padding
        }
        acc = (acc << 6) | value(c)? as u32;
        n += 1;
        if n == 4 {
            out.extend_from_slice(&[(acc >> 16) as u8, (acc >> 8) as u8, acc as u8]);
            acc = 0;
            n = 0;
            if out.len() > MAX_DER {
                return None;
            }
        }
    }
    match (n, pad) {
        (0, 0) => {}
        (2, 2) => {
            if acc & 0xf != 0 {
                return None;
            }
            out.push((acc >> 4) as u8);
        }
        (3, 1) => {
            if acc & 0x3 != 0 {
                return None;
            }
            out.extend_from_slice(&[(acc >> 10) as u8, (acc >> 2) as u8]);
        }
        _ => return None,
    }
    if out.len() > MAX_DER {
        return None;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64() {
        assert_eq!(base64_decode(b"aGVsbG8=").unwrap(), b"hello");
        assert_eq!(base64_decode(b"aGVs\nbG8h").unwrap(), b"hello!");
        assert_eq!(base64_decode(b"aGk=").unwrap(), b"hi");
        assert_eq!(base64_decode(b"aA==").unwrap(), b"h");
        assert!(base64_decode(b"aB==").is_none()); // non-zero trailing bits
        assert!(base64_decode(b"aGk").is_none()); // missing padding
        assert!(base64_decode(b"aG=k").is_none());
        assert!(base64_decode(b"a===").is_none());
        assert!(base64_decode(b"aGk*").is_none());
        assert_eq!(base64_decode(b"").unwrap(), b"");
        // Final (3, 1) quantum must not bypass MAX_DER (21845 * 3 + 2 = 65537 > 65536).
        let mut over = std::vec![b'A'; 21_845 * 4];
        over.extend_from_slice(b"AAA=");
        assert!(base64_decode(&over).is_none());
    }

    #[test]
    fn blocks() {
        let t = b"junk\n-----BEGIN CERTIFICATE-----\naGk=\n-----END CERTIFICATE-----\n\
            -----BEGIN CERTIFICATE-----\nProc-Type: 4\n-----END CERTIFICATE-----\n\
            -----BEGIN CERTIFICATE-----\naA==\n-----END CERTIFICATE-----\n\
            -----BEGIN CERTIFICATE-----\naGk=\n";
        assert_eq!(certificates(t), std::vec![b"hi".to_vec(), b"h".to_vec()]);
        let nested = b"-----BEGIN CERTIFICATE-----\nxx\n-----BEGIN CERTIFICATE-----\naGk=\n-----END CERTIFICATE-----";
        assert_eq!(certificates(nested), std::vec![b"hi".to_vec()]);
    }
}
