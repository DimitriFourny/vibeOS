//! AES-128-GCM and AES-256-GCM (NIST SP 800-38D; McGrew–Viega, "The Galois/Counter Mode of
//! Operation"), with 96-bit nonces only — TLS 1.3's `TLS_AES_128_GCM_SHA256` and
//! `TLS_AES_256_GCM_SHA384` (RFC 8446, RFC 5116 `AEAD_AES_*_GCM`).
//!
//! Construction (SP 800-38D section 7, the shape of BearSSL's `br_gcm` with its `aes_ct64` and
//! `ghash_ctmul64` back-ends, both constant time: [`crate::cipher::aes`], `aead::ghash`):
//! * `H = AES_K(0^128)`, computed once per key and erased with it.
//! * `J0 = IV || 0^31 || 1` (the 96-bit IV case; other IV lengths, which go through GHASH,
//!   are deliberately not supported: TLS never uses them and they weaken the bounds).
//! * Encryption: counter mode from `inc32(J0)` (counter 2).
//! * Tag: `GHASH_H(A || pad || C || pad || [len(A)]_64 || [len(C)]_64) XOR AES_K(J0)`, all 128
//!   bits (no truncated tags).
//!
//! Decryption computes the tag over the ciphertext and compares it in constant time
//! ([`Tag16`]) **before** decrypting: a bad tag releases no plaintext (the buffer keeps the
//! ciphertext; [`decrypt`](Aes128Gcm::decrypt)'s output is zero-filled).
//!
//! Limits (SP 800-38D section 5.2.1.1), enforced with [`Error::InvalidLength`] before any work:
//! plaintext at most `2^36 - 32` bytes (`2^32 - 2` blocks, so the 32-bit counter never wraps
//! into `J0`), AAD at most `2^61 - 1` bytes. Nonces must never repeat under one key: use
//! [`SealingKey`](crate::aead::SealingKey), and stay within TLS 1.3's per-key record limit
//! for AES-GCM (2^24.5 records, RFC 8446 section 5.5), which is the record layer's job.

use crate::aead::ghash::Ghash;
use crate::cipher::aes::AesKey;
use crate::error::{Error, Result};
use crate::mac::tag::Tag16;
use crate::zeroize::Zeroize;

pub const NONCE_LEN: usize = 12;
pub const TAG_LEN: usize = 16;
/// Longest plaintext: `2^32 - 2` blocks of 16 bytes.
pub const MAX_PLAINTEXT_LEN: u64 = (1u64 << 36) - 32;
/// Longest additional data: `2^64 - 1` bits, rounded down to whole bytes.
pub const MAX_AAD_LEN: u64 = (1u64 << 61) - 1;

/// The key-dependent part shared by both key sizes.
struct Gcm {
    aes: AesKey,
    ghash: Ghash,
}

fn check_lengths(aad: u64, text: u64) -> Result<()> {
    if text > MAX_PLAINTEXT_LEN || aad > MAX_AAD_LEN {
        Err(Error::InvalidLength)
    } else {
        Ok(())
    }
}

impl Gcm {
    fn new(aes: AesKey) -> Gcm {
        let mut h = [0u8; 16];
        aes.encrypt_block(&mut h);
        let ghash = Ghash::new(&h);
        h.zeroize();
        Gcm { aes, ghash }
    }

    fn tag(&self, nonce: &[u8; 12], aad: &[u8], ct: &[u8]) -> Tag16 {
        let mut g = self.ghash.start();
        g.update(aad);
        g.update(ct);
        let mut lens = [0u8; 16];
        lens[..8].copy_from_slice(&((aad.len() as u64) << 3).to_be_bytes());
        lens[8..].copy_from_slice(&((ct.len() as u64) << 3).to_be_bytes());
        g.update(&lens);
        let mut s = g.finalize();
        // AES_K(J0): counter 1.
        self.aes.ctr32_xor(nonce, 1, &mut s);
        let t = Tag16::new(s);
        s.zeroize();
        t
    }

    fn seal(&self, nonce: &[u8; 12], aad: &[u8], buf: &mut [u8]) -> Result<Tag16> {
        check_lengths(aad.len() as u64, buf.len() as u64)?;
        self.aes.ctr32_xor(nonce, 2, buf);
        Ok(self.tag(nonce, aad, buf))
    }

    fn open(&self, nonce: &[u8; 12], aad: &[u8], buf: &mut [u8], tag: &[u8; 16]) -> Result<()> {
        check_lengths(aad.len() as u64, buf.len() as u64)?;
        if self.tag(nonce, aad, buf) != *tag {
            return Err(Error::AuthenticationFailed);
        }
        self.aes.ctr32_xor(nonce, 2, buf);
        Ok(())
    }

    fn encrypt(&self, nonce: &[u8; 12], aad: &[u8], pt: &[u8], out: &mut [u8]) -> Result<()> {
        if out.len() != pt.len().checked_add(TAG_LEN).ok_or(Error::InvalidLength)? {
            return Err(Error::InvalidLength);
        }
        let (c, t) = out.split_at_mut(pt.len());
        c.copy_from_slice(pt);
        let tag = self.seal(nonce, aad, c)?;
        t.copy_from_slice(tag.as_bytes());
        Ok(())
    }

    fn decrypt(&self, nonce: &[u8; 12], aad: &[u8], input: &[u8], out: &mut [u8]) -> Result<()> {
        if input.len() < TAG_LEN || out.len() != input.len() - TAG_LEN {
            return Err(Error::InvalidLength);
        }
        let (c, t) = input.split_at(out.len());
        out.copy_from_slice(c);
        let r = self.open(nonce, aad, out, t.try_into().unwrap());
        if r.is_err() {
            out.fill(0);
        }
        r
    }
}

macro_rules! gcm_type {
    ($name:ident, $klen:literal, $doc:literal) => {
        #[doc = $doc]
        /// Not `Copy`, not printable; the AES round keys and `H` are erased on drop.
        pub struct $name(Gcm);

        impl $name {
            pub const KEY_LEN: usize = $klen;
            pub const NONCE_LEN: usize = NONCE_LEN;
            pub const TAG_LEN: usize = TAG_LEN;

            pub fn new(key: &[u8; $klen]) -> Self {
                $name(Gcm::new(AesKey::new(key)))
            }

            /// Encrypts `buf` in place and returns the tag.
            pub fn encrypt_in_place_detached(
                &self,
                nonce: &[u8; 12],
                aad: &[u8],
                buf: &mut [u8],
            ) -> Result<Tag16> {
                self.0.seal(nonce, aad, buf)
            }

            /// Authenticates `buf` against `tag`, then decrypts it in place. On failure `buf`
            /// still holds the (unauthenticated) ciphertext and no plaintext was produced.
            pub fn decrypt_in_place_detached(
                &self,
                nonce: &[u8; 12],
                aad: &[u8],
                buf: &mut [u8],
                tag: &[u8; 16],
            ) -> Result<()> {
                self.0.open(nonce, aad, buf, tag)
            }

            /// `out = ciphertext || tag`; `out.len()` must be `plaintext.len() + 16`.
            pub fn encrypt(
                &self,
                nonce: &[u8; 12],
                aad: &[u8],
                plaintext: &[u8],
                out: &mut [u8],
            ) -> Result<()> {
                self.0.encrypt(nonce, aad, plaintext, out)
            }

            /// Input `ciphertext || tag`; `out.len()` must be `input.len() - 16`. On failure
            /// `out` is zero-filled.
            pub fn decrypt(
                &self,
                nonce: &[u8; 12],
                aad: &[u8],
                input: &[u8],
                out: &mut [u8],
            ) -> Result<()> {
                self.0.decrypt(nonce, aad, input, out)
            }
        }

        impl core::fmt::Debug for $name {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str(concat!(stringify!($name), "(..)"))
            }
        }
    };
}

gcm_type!(Aes128Gcm, 16, "AES-128-GCM (16-byte key).");
gcm_type!(Aes256Gcm, 32, "AES-256-GCM (32-byte key).");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn length_limits() {
        assert!(check_lengths(0, MAX_PLAINTEXT_LEN).is_ok());
        assert_eq!(
            check_lengths(0, MAX_PLAINTEXT_LEN + 1),
            Err(Error::InvalidLength)
        );
        assert!(check_lengths(MAX_AAD_LEN, 0).is_ok());
        assert_eq!(check_lengths(MAX_AAD_LEN + 1, 0), Err(Error::InvalidLength));
        // The largest plaintext ends exactly at counter 2^32 - 1: the counter never returns
        // to J0's value 1 (or 0) inside one message.
        let blocks = MAX_PLAINTEXT_LEN / 16;
        assert_eq!(2 + blocks - 1, u32::MAX as u64);
    }
}
