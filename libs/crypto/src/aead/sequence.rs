//! AEAD keys that own their nonce sequence, so a protocol cannot hand the AEAD a reused nonce.
//!
//! Construction (TLS 1.3, RFC 8446 section 5.3; the shape of ring's `SealingKey` /
//! `OpeningKey` with a counting nonce sequence): a fixed 96-bit IV per direction and a 64-bit
//! record counter starting at 0; the nonce of record `n` is the IV XOR `n` as a big-endian
//! number in the last 8 bytes. The counter advances by exactly one per sealed (or
//! successfully opened) record and never wraps: once it would, the key refuses to work
//! ([`Error::NonceExhausted`]). An [`OpeningKey`] that saw one bad tag refuses all further
//! records — every protocol here treats a forged record as fatal, and continuing would let an
//! attacker probe.
//!
//! Keying in place: `new(aead, iv)` takes the AEAD by value, and a keyed AEAD moved around can
//! leave copies of its key in dead stack (AES-GCM's expanded key is about 1 KB). To keep the
//! key in one place, build the sequence key with an unkeyed AEAD where it will stay and key it
//! there through [`SealingKey::aead_mut`] / [`OpeningKey::aead_mut`]:
//!
//! ```ignore
//! let mut k = Box::new(SealingKey::new(Aes128Gcm::unkeyed(), &iv));
//! k.aead_mut().set_key(&key);
//! ```
//!
//! `aead_mut` never touches the record counter, so it cannot make a nonce repeat under one
//! key: re-keying through it only changes the key under a counter that keeps increasing.

use crate::aead::aes_gcm::{Aes128Gcm, Aes256Gcm};
use crate::aead::chacha20poly1305::ChaCha20Poly1305;
use crate::error::{Error, Result};
use crate::mac::tag::Tag16;
use crate::zeroize::Zeroize;

/// An AEAD with a 96-bit nonce and a 128-bit tag: ChaCha20-Poly1305, AES-128-GCM, AES-256-GCM.
pub trait Aead {
    fn seal_in_place(&self, nonce: &[u8; 12], aad: &[u8], buf: &mut [u8]) -> Result<Tag16>;
    fn open_in_place(
        &self,
        nonce: &[u8; 12],
        aad: &[u8],
        buf: &mut [u8],
        tag: &[u8; 16],
    ) -> Result<()>;
}

impl Aead for ChaCha20Poly1305 {
    fn seal_in_place(&self, nonce: &[u8; 12], aad: &[u8], buf: &mut [u8]) -> Result<Tag16> {
        self.encrypt_in_place_detached(nonce, aad, buf)
    }

    fn open_in_place(
        &self,
        nonce: &[u8; 12],
        aad: &[u8],
        buf: &mut [u8],
        tag: &[u8; 16],
    ) -> Result<()> {
        self.decrypt_in_place_detached(nonce, aad, buf, tag)
    }
}

macro_rules! aead_impl {
    ($($t:ty),*) => {$(
        impl Aead for $t {
            fn seal_in_place(
                &self,
                nonce: &[u8; 12],
                aad: &[u8],
                buf: &mut [u8],
            ) -> Result<Tag16> {
                self.encrypt_in_place_detached(nonce, aad, buf)
            }

            fn open_in_place(
                &self,
                nonce: &[u8; 12],
                aad: &[u8],
                buf: &mut [u8],
                tag: &[u8; 16],
            ) -> Result<()> {
                self.decrypt_in_place_detached(nonce, aad, buf, tag)
            }
        }
    )*};
}

aead_impl!(Aes128Gcm, Aes256Gcm);

fn nonce(iv: &[u8; 12], seq: u64) -> [u8; 12] {
    let mut n = *iv;
    for (b, s) in n[4..].iter_mut().zip(seq.to_be_bytes()) {
        *b ^= s;
    }
    n
}

/// The sending half: seals records `0, 1, 2, ...`.
pub struct SealingKey<A: Aead> {
    aead: A,
    iv: [u8; 12],
    seq: u64,
}

impl<A: Aead> SealingKey<A> {
    /// Starts at record `seq`: only for tests of the exhaustion rule (the `testing` feature),
    /// since restarting a sequence would reuse nonces.
    #[cfg(any(test, feature = "testing"))]
    #[doc(hidden)]
    pub fn new_at(aead: A, iv: &[u8; 12], seq: u64) -> Self {
        let mut k = Self::new(aead, iv);
        k.seq = seq;
        k
    }

    pub fn new(aead: A, iv: &[u8; 12]) -> Self {
        SealingKey {
            aead,
            iv: *iv,
            seq: 0,
        }
    }

    /// The number of the next record.
    pub fn sequence(&self) -> u64 {
        self.seq
    }

    /// The AEAD, to key it in place (see the module docs). The record counter is not reset.
    pub fn aead_mut(&mut self) -> &mut A {
        &mut self.aead
    }

    /// Encrypts `buf` in place as the next record and returns its tag. A length error uses no
    /// nonce.
    pub fn seal_in_place(&mut self, aad: &[u8], buf: &mut [u8]) -> Result<Tag16> {
        if self.seq == u64::MAX {
            return Err(Error::NonceExhausted);
        }
        let mut n = nonce(&self.iv, self.seq);
        let r = self.aead.seal_in_place(&n, aad, buf);
        n.zeroize();
        if r.is_ok() {
            self.seq += 1;
        }
        r
    }
}

impl<A: Aead> Drop for SealingKey<A> {
    fn drop(&mut self) {
        self.iv.zeroize();
    }
}

/// The receiving half: opens records `0, 1, 2, ...` in order.
pub struct OpeningKey<A: Aead> {
    aead: A,
    iv: [u8; 12],
    seq: u64,
    failed: bool,
}

impl<A: Aead> OpeningKey<A> {
    /// Starts at record `seq`: only for tests of the exhaustion rule (the `testing` feature),
    /// since restarting a sequence would reuse nonces.
    #[cfg(any(test, feature = "testing"))]
    #[doc(hidden)]
    pub fn new_at(aead: A, iv: &[u8; 12], seq: u64) -> Self {
        let mut k = Self::new(aead, iv);
        k.seq = seq;
        k
    }

    pub fn new(aead: A, iv: &[u8; 12]) -> Self {
        OpeningKey {
            aead,
            iv: *iv,
            seq: 0,
            failed: false,
        }
    }

    pub fn sequence(&self) -> u64 {
        self.seq
    }

    /// The AEAD, to key it in place (see the module docs). The record counter is not reset,
    /// and a key that saw a forgery stays dead.
    pub fn aead_mut(&mut self) -> &mut A {
        &mut self.aead
    }

    /// Authenticates and decrypts the next record in place. After a failure (bad tag: the
    /// buffer still holds the ciphertext) the key is dead: every later call fails too.
    pub fn open_in_place(&mut self, aad: &[u8], buf: &mut [u8], tag: &[u8; 16]) -> Result<()> {
        if self.failed {
            return Err(Error::NonceExhausted);
        }
        if self.seq == u64::MAX {
            return Err(Error::NonceExhausted);
        }
        let mut n = nonce(&self.iv, self.seq);
        let r = self.aead.open_in_place(&n, aad, buf, tag);
        n.zeroize();
        match r {
            Ok(()) => self.seq += 1,
            Err(Error::AuthenticationFailed) => self.failed = true,
            Err(_) => {}
        }
        r
    }
}

impl<A: Aead> Drop for OpeningKey<A> {
    fn drop(&mut self) {
        self.iv.zeroize();
    }
}
