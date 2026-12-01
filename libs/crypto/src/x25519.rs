//! X25519 Diffie–Hellman (RFC 7748), as used by SSH's `curve25519-sha256` (RFC 8731) and
//! TLS 1.3's `x25519` group.
//!
//! Construction: exactly RFC 7748 section 5 — the scalar is clamped (`k[0] &= 248`,
//! `k[31] &= 127`, `k[31] |= 64`), the u-coordinate's top bit is masked and non-canonical
//! values (`>= p`) are accepted and reduced, and the Montgomery ladder runs over all 255 bits
//! with a constant-time conditional swap (one swap per bit, driven by `swap ^= k_t`, never
//! by a branch), followed by one inversion with a fixed addition chain.
//!
//! **All-zero output.** A peer public key of small order (or a twist point of small order)
//! makes the shared secret zero whatever our scalar is. RFC 7748 section 6.1 lets protocols
//! decide; RFC 8731 (SSH) and RFC 8446 (TLS 1.3) both say to check and abort. So the protocol
//! API, [`SecretKey::diffie_hellman`], always rejects it with [`Error::ZeroSharedSecret`]
//! (the check is constant time over the output bytes). The raw RFC function is
//! [`x25519_unchecked`]: it does not check, and its name says so; it exists for test vectors
//! and for callers with other rules. Protocol code uses [`SecretKey`].

use crate::ct::{self, Choice};
use crate::curve25519::field::FieldElement;
use crate::error::{Error, Result};
use crate::zeroize::Zeroize;

/// The u-coordinate of the base point (9).
pub const BASEPOINT: [u8; 32] = {
    let mut b = [0u8; 32];
    b[0] = 9;
    b
};

/// `(A - 2) / 4` for Curve25519's `A = 486662`.
const A24: u32 = 121665;

/// RFC 7748's `X25519(k, u)`: clamps `k`, decodes `u`, runs the ladder, encodes the result.
/// **Does not reject the all-zero output** (see the module docs): key exchanges go through
/// [`SecretKey::diffie_hellman`], which does.
pub fn x25519_unchecked(k: &[u8; 32], u: &[u8; 32]) -> [u8; 32] {
    let out = ladder(k, u);
    crate::zeroize::scrub_stack();
    out
}

/// The ladder itself, out of line so [`x25519_unchecked`] can scrub its dead stack frames.
#[inline(never)]
pub(crate) fn ladder(k: &[u8; 32], u: &[u8; 32]) -> [u8; 32] {
    let mut k = *k;
    k[0] &= 248;
    k[31] &= 127;
    k[31] |= 64;

    let x1 = FieldElement::from_bytes(u);
    let mut x2 = FieldElement::ONE;
    let mut z2 = FieldElement::ZERO;
    let mut x3 = x1;
    let mut z3 = FieldElement::ONE;
    let mut swap = 0u8;
    for t in (0..255).rev() {
        let kt = (k[t >> 3] >> (t & 7)) & 1;
        swap ^= kt;
        FieldElement::ct_swap(Choice::from_bit(swap), &mut x2, &mut x3);
        FieldElement::ct_swap(Choice::from_bit(swap), &mut z2, &mut z3);
        swap = kt;

        let a = x2.add(&z2);
        let aa = a.square();
        let b = x2.sub(&z2);
        let bb = b.square();
        let e = aa.sub(&bb);
        let c = x3.add(&z3);
        let d = x3.sub(&z3);
        let da = d.mul(&a);
        let cb = c.mul(&b);
        x3 = da.add(&cb).square();
        z3 = x1.mul(&da.sub(&cb).square());
        x2 = aa.mul(&bb);
        z2 = e.mul(&aa.add(&e.mul_small(A24)));
    }
    // As in the RFC. (Bit 0 of a clamped scalar is 0, so this last swap never fires; kept so
    // the ladder reads exactly like the specification.)
    FieldElement::ct_swap(Choice::from_bit(swap), &mut x2, &mut x3);
    FieldElement::ct_swap(Choice::from_bit(swap), &mut z2, &mut z3);
    let out = x2.mul(&z2.invert()).to_bytes();
    k.zeroize();
    // Best effort: the ladder state is secret too.
    for f in [&mut x2, &mut z2, &mut x3, &mut z3] {
        f.0.zeroize();
    }
    out
}

/// An X25519 private key. Not `Copy`, not printable, erased on drop.
pub struct SecretKey([u8; 32]);

impl SecretKey {
    /// Any 32 bytes are a valid key (clamping happens at use). They must be uniformly random.
    pub fn from_bytes(bytes: &[u8; 32]) -> SecretKey {
        SecretKey(*bytes)
    }

    /// A fresh random key.
    pub fn generate(rng: &mut impl crate::rand::CryptoRng) -> SecretKey {
        let mut k = [0u8; 32];
        rng.fill_bytes(&mut k);
        let s = SecretKey(k);
        k.zeroize();
        s
    }

    pub fn public_key(&self) -> PublicKey {
        PublicKey(x25519_unchecked(&self.0, &BASEPOINT))
    }

    /// The shared secret with `peer`, lent to `kdf` (which derives what the protocol needs
    /// from it); fails if it is all zero (small-order peer key). The secret is never returned:
    /// it lives in one buffer, erased after `kdf` returns, and the dead stack of the whole
    /// computation — `kdf`'s frames included — is scrubbed. This is the shape of ring's
    /// `agree_ephemeral`, and the way to use X25519 when no copy of the secret may linger.
    pub fn agree<R>(&self, peer: &PublicKey, kdf: impl FnOnce(&[u8; 32]) -> R) -> Result<R> {
        let r = self.agree_inner(peer, kdf);
        crate::zeroize::scrub_stack();
        r
    }

    #[inline(never)]
    fn agree_inner<R>(&self, peer: &PublicKey, kdf: impl FnOnce(&[u8; 32]) -> R) -> Result<R> {
        let mut s = ladder(&self.0, &peer.0);
        let r = if ct::is_zero_bytes(&s).into_bool() {
            Err(Error::ZeroSharedSecret)
        } else {
            Ok(kdf(&s))
        };
        s.zeroize();
        r
    }

    /// The shared secret with `peer` as a value; fails if it is all zero (small-order peer
    /// key). The computation's dead stack is scrubbed, but the secret itself is handed out by
    /// value: moving it (in particular in unoptimized builds) can leave copies in the frames it
    /// passes through, outside this library's reach. Prefer [`agree`](Self::agree).
    pub fn diffie_hellman(&self, peer: &PublicKey) -> Result<SharedSecret> {
        let r = self.diffie_hellman_inner(peer);
        crate::zeroize::scrub_stack();
        r
    }

    /// The whole exchange, result included, below [`diffie_hellman`](Self::diffie_hellman)'s
    /// frame: every intermediate copy of the secret is in the region the scrub covers.
    #[inline(never)]
    fn diffie_hellman_inner(&self, peer: &PublicKey) -> Result<SharedSecret> {
        let mut s = SharedSecret([0; 32]);
        s.0 = ladder(&self.0, &peer.0);
        if ct::is_zero_bytes(&s.0).into_bool() {
            return Err(Error::ZeroSharedSecret);
        }
        Ok(s)
    }
}

impl Drop for SecretKey {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl core::fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("x25519::SecretKey(..)")
    }
}

/// An X25519 public key (a u-coordinate). Every 32-byte string is accepted, as RFC 7748
/// requires; bad ones show up as an all-zero shared secret.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PublicKey(pub [u8; 32]);

impl PublicKey {
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// The Diffie–Hellman output. Erased on drop; feed it to the protocol's KDF.
pub struct SharedSecret([u8; 32]);

impl SharedSecret {
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl Drop for SharedSecret {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl core::fmt::Debug for SharedSecret {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("x25519::SharedSecret(..)")
    }
}
