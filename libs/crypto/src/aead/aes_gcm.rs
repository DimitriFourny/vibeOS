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
//! Keys and erasure: the expanded AES key (about 1 KB of round keys) and `H` live in one place
//! only if the caller keys the AEAD where it will stay: make it with [`Aes128Gcm::unkeyed`]
//! (an all-zero placeholder that refuses to work, [`Error::NoKey`]) in its final location
//! (e.g. inside a boxed [`SealingKey`](crate::aead::SealingKey)) and key it there (directly,
//! or through `SealingKey::set_key`, which keys it once): the round keys and `H` are written
//! straight into it, the expansion's temporaries are erased, and its dead stack is scrubbed
//! ([`zeroize::scrub_stack`](crate::zeroize::scrub_stack)). [`Aes128Gcm::new`] is the same
//! followed by a return by value: every move of the result can leave a copy of the round keys
//! in the frames it passes through (the security review counted two or three in dead stack),
//! which this crate cannot erase. GHASH keeps `H` in the key only; each message has its own
//! small accumulator (`Y`), erased when done. Per-record work (counter blocks, keystream,
//! the bitsliced state, `Y`) is erased explicitly, and every seal and open scrubs its dead
//! stack afterwards ([`zeroize::scrub_record_stack`](crate::zeroize::scrub_record_stack)):
//! the compiler spills round-key words and `H` into those frames as it sees fit (the release
//! build of `aarch64-unknown-none` stages the last round key's words 4..7 on the stack in
//! `encrypt_words`), so explicit erasure of named temporaries alone cannot cover them
//! (`tests/stack_residue.rs` on the host, `t_crypto` on the target, both profiles).
//!
//! ARMv8 acceleration is opt-in: key with [`Aes128Gcm::new_with_features`] /
//! [`set_key_with_features`](Aes128Gcm::set_key_with_features) and a caller-asserted
//! [`Features`] (AES instructions, optionally `PMULL` for GHASH). Everything else, and every
//! target without NEON, uses the constant-time software paths; no CPU discovery happens here.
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

use crate::aead::ghash::{Ghash, GhashState};
pub use crate::cipher::aes::Features;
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
pub(crate) struct Gcm {
    /// Unkeyed (its round count is 0) until `set_key`: an unkeyed AEAD refuses every
    /// operation. (No separate flag: the struct stays free of padding bytes.)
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
    const fn unkeyed() -> Gcm {
        Gcm {
            aes: AesKey::zeroed(),
            ghash: Ghash::zeroed(),
        }
    }

    /// Expands `key` into `self` and derives `H`, then scrubs the dead stack of the work.
    fn set_key(&mut self, key: &[u8], features: Features) {
        self.set_key_inner(key, features);
        crate::zeroize::scrub_stack();
    }

    #[inline(never)]
    fn set_key_inner(&mut self, key: &[u8], features: Features) {
        self.aes.set_key_with(key, features);
        let mut h = [0u8; 16];
        self.aes.encrypt_block(&mut h);
        self.ghash.set_h(&h, features.pmull());
        h.zeroize();
    }

    fn keyed(&self) -> bool {
        self.aes.is_keyed()
    }

    fn check(&self, aad: u64, text: u64) -> Result<()> {
        if !self.keyed() {
            return Err(Error::NoKey);
        }
        check_lengths(aad, text)
    }

    fn tag(&self, nonce: &[u8; 12], aad: &[u8], ct: &[u8]) -> Tag16 {
        let mut y = GhashState::default();
        self.ghash.update(&mut y, aad);
        self.ghash.update(&mut y, ct);
        let mut lens = [0u8; 16];
        lens[..8].copy_from_slice(&((aad.len() as u64) << 3).to_be_bytes());
        lens[8..].copy_from_slice(&((ct.len() as u64) << 3).to_be_bytes());
        self.ghash.update(&mut y, &lens);
        let mut s = y.finalize();
        // AES_K(J0): counter 1.
        self.aes.ctr32_xor(nonce, 1, &mut s);
        let t = Tag16::new(s);
        s.zeroize();
        crate::zeroize::erasure_probe!(s);
        t
    }

    /// Seals, then scrubs the dead stack of the work: the bitsliced AES and GHASH spill key
    /// material (round-key words, `H`) into their frames, and the compiler decides which
    /// (`zeroize::scrub_record_stack`).
    fn seal(&self, nonce: &[u8; 12], aad: &[u8], buf: &mut [u8]) -> Result<Tag16> {
        let r = self.seal_work(nonce, aad, buf);
        crate::zeroize::scrub_record_stack();
        r
    }

    #[inline(never)]
    pub(crate) fn seal_work(&self, nonce: &[u8; 12], aad: &[u8], buf: &mut [u8]) -> Result<Tag16> {
        self.check(aad.len() as u64, buf.len() as u64)?;
        self.aes.ctr32_xor(nonce, 2, buf);
        Ok(self.tag(nonce, aad, buf))
    }

    /// Opens, then scrubs the dead stack of the work (see [`seal`](Self::seal)).
    fn open(&self, nonce: &[u8; 12], aad: &[u8], buf: &mut [u8], tag: &[u8; 16]) -> Result<()> {
        let r = self.open_work(nonce, aad, buf, tag);
        crate::zeroize::scrub_record_stack();
        r
    }

    #[inline(never)]
    pub(crate) fn open_work(
        &self,
        nonce: &[u8; 12],
        aad: &[u8],
        buf: &mut [u8],
        tag: &[u8; 16],
    ) -> Result<()> {
        self.check(aad.len() as u64, buf.len() as u64)?;
        if self.tag(nonce, aad, buf) != *tag {
            return Err(Error::AuthenticationFailed);
        }
        self.aes.ctr32_xor(nonce, 2, buf);
        Ok(())
    }

    /// On any error `out` is zero-filled, and the key and lengths are checked before the
    /// plaintext is copied: no plaintext is ever left in `out`.
    fn encrypt(&self, nonce: &[u8; 12], aad: &[u8], pt: &[u8], out: &mut [u8]) -> Result<()> {
        let r = self.encrypt_inner(nonce, aad, pt, out);
        if r.is_err() {
            out.fill(0);
        }
        r
    }

    fn encrypt_inner(&self, nonce: &[u8; 12], aad: &[u8], pt: &[u8], out: &mut [u8]) -> Result<()> {
        if out.len() != pt.len().checked_add(TAG_LEN).ok_or(Error::InvalidLength)? {
            return Err(Error::InvalidLength);
        }
        self.check(aad.len() as u64, pt.len() as u64)?;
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
        pub struct $name(pub(crate) Gcm);

        impl $name {
            pub const KEY_LEN: usize = $klen;
            pub const NONCE_LEN: usize = NONCE_LEN;
            pub const TAG_LEN: usize = TAG_LEN;

            /// A keyed AEAD returned by value. Moving it can leave copies of the expanded key
            /// in the frames it passes through (see the module docs): to keep the key in one
            /// place, use [`unkeyed`](Self::unkeyed) + [`set_key`](Self::set_key) where it
            /// will stay.
            pub fn new(key: &[u8; $klen]) -> Self {
                Self::new_with_features(key, Features::SOFTWARE)
            }

            /// [`new`](Self::new) with the hardware paths `features` asserts.
            pub fn new_with_features(key: &[u8; $klen], features: Features) -> Self {
                let mut g = Self::unkeyed();
                g.set_key_with_features(key, features);
                g
            }

            /// An all-zero placeholder that refuses every operation ([`Error::NoKey`]) until
            /// [`set_key`](Self::set_key). Moving it carries no secret.
            pub const fn unkeyed() -> Self {
                $name(Gcm::unkeyed())
            }

            /// Keys (or re-keys) `self` in place: the round keys and `H` are written into it
            /// directly, the temporaries erased and the dead stack scrubbed.
            pub fn set_key(&mut self, key: &[u8; $klen]) {
                self.set_key_with_features(key, Features::SOFTWARE);
            }

            /// [`set_key`](Self::set_key) with the hardware paths `features` asserts (it
            /// replaces the previous choice: `set_key` goes back to software).
            pub fn set_key_with_features(&mut self, key: &[u8; $klen], features: Features) {
                self.0.set_key(key, features);
            }

            /// Whether [`set_key`](Self::set_key) (or `new`) gave it a key.
            pub fn is_keyed(&self) -> bool {
                self.0.keyed()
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

            /// `out = ciphertext || tag`; `out.len()` must be `plaintext.len() + 16`. On
            /// failure `out` is zero-filled (nothing of the plaintext is left in it).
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
