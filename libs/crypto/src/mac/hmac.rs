//! HMAC (RFC 2104, FIPS 198-1) over any [`Hash`].
//!
//! The key is hashed if longer than a block, zero-padded to a block, and the two padded keys
//! (`^ 0x36`, `^ 0x5c`) are absorbed once at construction; the inner and outer hash states
//! are kept, so cloning an [`Hmac`] reuses a key without re-deriving it (SSH MACs every
//! packet with the same key). Verification compares in constant time. Every key-derived
//! buffer is erased; the hash states erase themselves on drop.

use crate::error::{Error, Result};
use crate::hash::{ByteArray, Hash, Sha256, Sha384, Sha512};
use crate::mac::tag::Tag;
use crate::zeroize::Zeroize;

#[derive(Clone)]
pub struct Hmac<H: Hash> {
    inner: H,
    outer: H,
}

pub type HmacSha256 = Hmac<Sha256>;
pub type HmacSha384 = Hmac<Sha384>;
pub type HmacSha512 = Hmac<Sha512>;

impl<H: Hash> Hmac<H> {
    /// Any key length is accepted (RFC 2104); keys shorter than the output length are weak
    /// and the protocols built on this never use them.
    pub fn new(key: &[u8]) -> Self {
        let mut k = H::Block::zeroed();
        if key.len() > H::BLOCK_LEN {
            let mut d = H::digest(key);
            k.as_mut()[..H::OUTPUT_LEN].copy_from_slice(d.as_ref());
            d.zeroize();
        } else {
            k.as_mut()[..key.len()].copy_from_slice(key);
        }
        for b in k.as_mut() {
            *b ^= 0x36;
        }
        let mut inner = H::new();
        inner.update(k.as_ref());
        for b in k.as_mut() {
            *b ^= 0x36 ^ 0x5c;
        }
        let mut outer = H::new();
        outer.update(k.as_ref());
        k.zeroize();
        Hmac { inner, outer }
    }

    pub fn update(&mut self, data: &[u8]) {
        self.inner.update(data);
    }

    /// The tag (compare it with `==`, which is constant time).
    pub fn finalize(self) -> Tag<H::Output> {
        let Hmac { inner, mut outer } = self;
        let mut ih = inner.finalize();
        outer.update(ih.as_ref());
        ih.zeroize();
        Tag::new(outer.finalize())
    }

    /// Checks a full-length tag in constant time.
    pub fn verify(self, tag: &[u8]) -> Result<()> {
        if tag.len() != H::OUTPUT_LEN {
            return Err(Error::InvalidLength);
        }
        if self.finalize().ct_eq(tag) {
            Ok(())
        } else {
            Err(Error::AuthenticationFailed)
        }
    }

    /// One-shot MAC.
    pub fn mac(key: &[u8], data: &[u8]) -> Tag<H::Output> {
        let mut h = Self::new(key);
        h.update(data);
        h.finalize()
    }
}
