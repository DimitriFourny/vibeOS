//! Hash functions: SHA-256, SHA-384, SHA-512 (FIPS 180-4) and SHA-1 (legacy, FIPS 180-4),
//! behind one streaming trait that HMAC, HKDF and PBKDF2 are generic over.
//!
//! SHA-1 is only for protocols pinned to it by the wire format (WPA2's PBKDF2-HMAC-SHA1 and
//! PRF); it is never used for signatures or certificates, and TLS keeps refusing it.

pub mod sha1;
pub mod sha256;
pub mod sha512;

pub use sha1::Sha1;
pub use sha256::Sha256;
pub use sha512::{Sha384, Sha512};

use crate::zeroize::Zeroize;

/// A fixed-size byte array (`[u8; N]`), so generic code can build digests and blocks.
pub trait ByteArray: Copy + AsRef<[u8]> + AsMut<[u8]> + Zeroize {
    fn zeroed() -> Self;
}

impl<const N: usize> ByteArray for [u8; N] {
    #[inline]
    fn zeroed() -> Self {
        [0; N]
    }
}

/// A streaming hash function. States erase themselves when dropped (they may hold key
/// material, e.g. inside HMAC or Ed25519 signing).
pub trait Hash: Clone {
    /// The digest, `[u8; OUTPUT_LEN]`.
    type Output: ByteArray;
    /// One input block, `[u8; BLOCK_LEN]` (HMAC pads keys to it).
    type Block: ByteArray;
    const OUTPUT_LEN: usize;
    const BLOCK_LEN: usize;

    fn new() -> Self;
    fn update(&mut self, data: &[u8]);
    fn finalize(self) -> Self::Output;

    /// One-shot hash of `data`.
    fn digest(data: &[u8]) -> Self::Output {
        let mut h = Self::new();
        h.update(data);
        h.finalize()
    }
}

/// Shared buffering for Merkle–Damgård hashes: fills `buf` and hands full blocks to
/// `compress`. Returns the new buffer length. Not secret-dependent: lengths are public.
#[inline]
pub(crate) fn absorb<const B: usize>(
    buf: &mut [u8; B],
    buf_len: usize,
    mut data: &[u8],
    mut compress: impl FnMut(&[u8; B]),
) -> usize {
    if buf_len > 0 {
        let take = (B - buf_len).min(data.len());
        buf[buf_len..buf_len + take].copy_from_slice(&data[..take]);
        data = &data[take..];
        if buf_len + take < B {
            return buf_len + take;
        }
        compress(buf);
    }
    let (blocks, rest) = data.as_chunks::<B>();
    for b in blocks {
        compress(b);
    }
    buf[..rest.len()].copy_from_slice(rest);
    rest.len()
}
