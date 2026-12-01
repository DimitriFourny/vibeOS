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
//! there with [`SealingKey::set_key`] / [`OpeningKey::set_key`]:
//!
//! ```ignore
//! let mut k = Box::new(SealingKey::new(Aes128Gcm::unkeyed(), &iv));
//! k.set_key(&key)?;
//! ```
//!
//! `set_key` succeeds only while the AEAD is unkeyed (else [`Error::AlreadyKeyed`], nothing
//! changed), so a sequence key holds one key for its whole life and its counter never restarts
//! under it: within one sequence key, a nonce never repeats under a key. What this type cannot
//! know: that the same key and IV are not given to a second sequence key (whose counter starts
//! at 0 again). That is the protocol's job — TLS derives a fresh key and IV for every traffic
//! secret and builds one sealing key from them.

use crate::aead::aes_gcm::{Aes128Gcm, Aes256Gcm};
use crate::aead::chacha20poly1305::ChaCha20Poly1305;
use crate::error::{Error, Result};
use crate::mac::tag::Tag16;
use crate::zeroize::Zeroize;

/// An AEAD with a 96-bit nonce and a 128-bit tag: ChaCha20-Poly1305, AES-128-GCM, AES-256-GCM.
pub trait Aead {
    /// The key, `[u8; 16]` or `[u8; 32]`.
    type Key;
    /// Keys an unkeyed AEAD in place (the sequence keys only call it while unkeyed).
    fn set_key(&mut self, key: &Self::Key);
    fn is_keyed(&self) -> bool;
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
    type Key = [u8; 32];

    fn set_key(&mut self, key: &[u8; 32]) {
        ChaCha20Poly1305::set_key(self, key)
    }

    fn is_keyed(&self) -> bool {
        ChaCha20Poly1305::is_keyed(self)
    }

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
    ($($t:ty, $k:literal);*) => {$(
        impl Aead for $t {
            type Key = [u8; $k];

            fn set_key(&mut self, key: &[u8; $k]) {
                <$t>::set_key(self, key)
            }

            fn is_keyed(&self) -> bool {
                <$t>::is_keyed(self)
            }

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

aead_impl!(Aes128Gcm, 16; Aes256Gcm, 32);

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

    /// Keys the AEAD in place (see the module docs): only while it is unkeyed, else
    /// [`Error::AlreadyKeyed`] and nothing changes. The record counter is never reset.
    pub fn set_key(&mut self, key: &A::Key) -> Result<()> {
        if self.aead.is_keyed() {
            return Err(Error::AlreadyKeyed);
        }
        self.aead.set_key(key);
        Ok(())
    }

    pub fn is_keyed(&self) -> bool {
        self.aead.is_keyed()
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

    /// Keys the AEAD in place (see the module docs): only while it is unkeyed, else
    /// [`Error::AlreadyKeyed`] and nothing changes. The record counter is never reset, and a
    /// key that saw a forgery stays dead.
    pub fn set_key(&mut self, key: &A::Key) -> Result<()> {
        if self.aead.is_keyed() {
            return Err(Error::AlreadyKeyed);
        }
        self.aead.set_key(key);
        Ok(())
    }

    pub fn is_keyed(&self) -> bool {
        self.aead.is_keyed()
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
