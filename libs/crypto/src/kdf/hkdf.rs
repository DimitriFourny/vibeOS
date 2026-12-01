//! HKDF (RFC 5869) over any [`Hash`]: extract-then-expand.
//!
//! [`Hkdf::extract`] keeps the pseudorandom key; [`Hkdf::expand`] produces up to
//! `255 * HashLen` bytes. TLS 1.3 builds its `HKDF-Expand-Label` from [`Hkdf::expand_multi`]
//! (the label is assembled from pieces without a heap) and its key schedule from
//! [`Hkdf::from_prk`] / [`Hkdf::prk`]. The PRK and every intermediate block are erased.

use crate::error::{Error, Result};
use crate::hash::{ByteArray, Hash, Sha256, Sha384, Sha512};
use crate::mac::hmac::Hmac;
use crate::zeroize::Zeroize;

pub struct Hkdf<H: Hash> {
    prk: H::Output,
}

pub type HkdfSha256 = Hkdf<Sha256>;
pub type HkdfSha384 = Hkdf<Sha384>;
pub type HkdfSha512 = Hkdf<Sha512>;

impl<H: Hash> Hkdf<H> {
    /// `PRK = HMAC(salt, ikm)`. An empty salt means `HashLen` zero bytes (identical under
    /// HMAC's zero padding, as RFC 5869 section 2.2 intends).
    pub fn extract(salt: &[u8], ikm: &[u8]) -> Self {
        Hkdf {
            prk: Hmac::<H>::mac(salt, ikm).into_bytes(),
        }
    }

    /// Starts from an existing PRK, which must be exactly `HashLen` bytes.
    pub fn from_prk(prk: &[u8]) -> Result<Self> {
        if prk.len() != H::OUTPUT_LEN {
            return Err(Error::InvalidLength);
        }
        let mut p = H::Output::zeroed();
        p.as_mut().copy_from_slice(prk);
        Ok(Hkdf { prk: p })
    }

    pub fn prk(&self) -> &[u8] {
        self.prk.as_ref()
    }

    /// Fills `okm` (at most `255 * HashLen` bytes, else `InvalidLength`).
    pub fn expand(&self, info: &[u8], okm: &mut [u8]) -> Result<()> {
        self.expand_multi(&[info], okm)
    }

    /// Like [`expand`](Self::expand) with `info` the concatenation of `info`'s pieces.
    pub fn expand_multi(&self, info: &[&[u8]], okm: &mut [u8]) -> Result<()> {
        if okm.len() > 255 * H::OUTPUT_LEN {
            return Err(Error::InvalidLength);
        }
        let keyed = Hmac::<H>::new(self.prk.as_ref());
        let mut t = H::Output::zeroed();
        for (i, chunk) in okm.chunks_mut(H::OUTPUT_LEN).enumerate() {
            let mut m = keyed.clone();
            if i > 0 {
                m.update(t.as_ref());
            }
            for piece in info {
                m.update(piece);
            }
            m.update(&[(i + 1) as u8]);
            t = m.finalize().into_bytes();
            chunk.copy_from_slice(&t.as_ref()[..chunk.len()]);
        }
        t.zeroize();
        Ok(())
    }
}

impl<H: Hash> Drop for Hkdf<H> {
    fn drop(&mut self) {
        self.prk.zeroize();
    }
}
