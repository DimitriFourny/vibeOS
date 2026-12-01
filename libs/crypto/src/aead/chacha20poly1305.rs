//! ChaCha20-Poly1305 AEAD (RFC 8439 section 2.8).
//!
//! One-time Poly1305 key = first 32 bytes of ChaCha20 block 0 under (key, nonce); the
//! plaintext is encrypted from block 1; the tag covers
//! `aad || pad16 || ciphertext || pad16 || le64(len(aad)) || le64(len(ciphertext))`.
//! Decryption computes and checks the tag over the ciphertext first (constant-time compare)
//! and only then decrypts. Plaintexts are limited to `(2^32 - 1) * 64` bytes (the 32-bit
//! counter, starting at 1).
//!
//! Nonces must never repeat under one key; protocols use a counter (TLS 1.3 XORs the record
//! sequence number into a per-connection IV).
//!
//! Every seal and open scrubs the dead stack of its work (`zeroize::scrub_record_stack`): the
//! ChaCha20 state holds the key words and the optimizer spills it, and the release build of
//! the target left a copy of the raw key in those frames (`t_tls`'s record-key residue test).

use crate::cipher::chacha20::ChaCha20;
use crate::error::{Error, Result};
use crate::mac::poly1305::Poly1305;
use crate::mac::tag::Tag16;
use crate::zeroize::Zeroize;

pub const KEY_LEN: usize = 32;
pub const NONCE_LEN: usize = 12;
pub const TAG_LEN: usize = 16;
/// Longest plaintext: the 32-bit block counter starts at 1.
pub const MAX_PLAINTEXT_LEN: u64 = ((1u64 << 32) - 1) * 64;

pub struct ChaCha20Poly1305 {
    key: [u8; 32],
    /// 0 until `set_key` (an `unkeyed` placeholder refuses every operation), then 1; erased
    /// with the key.
    keyed: u8,
}

impl ChaCha20Poly1305 {
    /// A keyed AEAD returned by value (moves may leave copies of the 32-byte key in the
    /// frames it passes through; [`unkeyed`](Self::unkeyed) + [`set_key`](Self::set_key)
    /// in the final location avoid them).
    pub fn new(key: &[u8; 32]) -> Self {
        let mut a = Self::unkeyed();
        a.set_key(key);
        a
    }

    /// A placeholder that refuses every operation ([`Error::NoKey`]) until
    /// [`set_key`](Self::set_key).
    pub const fn unkeyed() -> Self {
        ChaCha20Poly1305 {
            key: [0; 32],
            keyed: 0,
        }
    }

    /// Keys (or re-keys) `self` in place.
    pub fn set_key(&mut self, key: &[u8; 32]) {
        self.key = *key;
        self.keyed = 1;
    }

    pub fn is_keyed(&self) -> bool {
        self.keyed != 0
    }

    fn mac(&self, nonce: &[u8; 12], aad: &[u8], ct: &[u8]) -> Tag16 {
        let mut otk = [0u8; 32];
        // Cannot fail: 32 bytes from block 0.
        let _ = ChaCha20::new(&self.key, nonce, 0).apply_keystream(&mut otk);
        let mut p = Poly1305::new(&otk);
        otk.zeroize();
        p.update(aad);
        p.pad16();
        p.update(ct);
        p.pad16();
        p.update(&(aad.len() as u64).to_le_bytes());
        p.update(&(ct.len() as u64).to_le_bytes());
        p.finalize()
    }

    fn check_len(&self, len: usize) -> Result<()> {
        if self.keyed == 0 {
            return Err(Error::NoKey);
        }
        if len as u64 > MAX_PLAINTEXT_LEN {
            Err(Error::InvalidLength)
        } else {
            Ok(())
        }
    }

    /// Encrypts `buf` in place and returns the tag.
    /// Encrypts in place, then scrubs the dead stack of the work (module docs).
    pub fn encrypt_in_place_detached(
        &self,
        nonce: &[u8; 12],
        aad: &[u8],
        buf: &mut [u8],
    ) -> Result<Tag16> {
        let r = self.seal_work(nonce, aad, buf);
        crate::zeroize::scrub_record_stack();
        r
    }

    #[inline(never)]
    pub(crate) fn seal_work(&self, nonce: &[u8; 12], aad: &[u8], buf: &mut [u8]) -> Result<Tag16> {
        self.check_len(buf.len())?;
        ChaCha20::new(&self.key, nonce, 1).apply_keystream(buf)?;
        Ok(self.mac(nonce, aad, buf))
    }

    /// Authenticates `buf` against `tag`, then decrypts it in place. On failure `buf` still
    /// holds the (unauthenticated) ciphertext and no plaintext was produced.
    pub fn decrypt_in_place_detached(
        &self,
        nonce: &[u8; 12],
        aad: &[u8],
        buf: &mut [u8],
        tag: &[u8; 16],
    ) -> Result<()> {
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
        self.check_len(buf.len())?;
        if self.mac(nonce, aad, buf) != *tag {
            return Err(Error::AuthenticationFailed);
        }
        ChaCha20::new(&self.key, nonce, 1).apply_keystream(buf)
    }

    /// `out = ciphertext || tag`; `out.len()` must be `plaintext.len() + 16`. On failure `out`
    /// is zero-filled, and the key and lengths are checked before the plaintext is copied:
    /// no plaintext is ever left in `out`.
    pub fn encrypt(
        &self,
        nonce: &[u8; 12],
        aad: &[u8],
        plaintext: &[u8],
        out: &mut [u8],
    ) -> Result<()> {
        let r = self.encrypt_inner(nonce, aad, plaintext, out);
        if r.is_err() {
            out.fill(0);
        }
        r
    }

    fn encrypt_inner(
        &self,
        nonce: &[u8; 12],
        aad: &[u8],
        plaintext: &[u8],
        out: &mut [u8],
    ) -> Result<()> {
        if Some(out.len()) != plaintext.len().checked_add(TAG_LEN) {
            return Err(Error::InvalidLength);
        }
        self.check_len(plaintext.len())?;
        let (c, t) = out.split_at_mut(plaintext.len());
        c.copy_from_slice(plaintext);
        let tag = self.encrypt_in_place_detached(nonce, aad, c)?;
        t.copy_from_slice(tag.as_bytes());
        Ok(())
    }

    /// Input `ciphertext || tag`; `out.len()` must be `input.len() - 16`. On failure `out`
    /// is zero-filled.
    pub fn decrypt(
        &self,
        nonce: &[u8; 12],
        aad: &[u8],
        input: &[u8],
        out: &mut [u8],
    ) -> Result<()> {
        if input.len() < TAG_LEN || out.len() != input.len() - TAG_LEN {
            return Err(Error::InvalidLength);
        }
        let (c, t) = input.split_at(out.len());
        out.copy_from_slice(c);
        let r = self.decrypt_in_place_detached(nonce, aad, out, t.try_into().unwrap());
        if r.is_err() {
            out.fill(0);
        }
        r
    }
}

impl Drop for ChaCha20Poly1305 {
    fn drop(&mut self) {
        self.key.zeroize();
        self.keyed.zeroize();
    }
}
