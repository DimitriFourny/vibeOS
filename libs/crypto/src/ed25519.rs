//! Ed25519 signatures (RFC 8032 section 5.1, "pure" Ed25519 — what SSH's `ssh-ed25519` and
//! TLS 1.3's `ed25519` use).
//!
//! * Key from seed: `h = SHA-512(seed)`, `s = clamp(h[0..32])`, `prefix = h[32..64]`,
//!   `A = [s]B` (constant-time scalar multiplication).
//! * Sign: deterministic nonce `r = SHA-512(prefix || M) mod L`, `R = [r]B` (constant time),
//!   `k = SHA-512(R || A || M) mod L`, `S = r + k·s mod L` (constant-time scalar arithmetic).
//! * Verify (variable time; every input is public).
//!
//! ## Verification strictness
//! [`VerifyingKey::verify_vartime`] accepts a signature only if **all** of these hold:
//! 1. `S < L` (canonical) — mandatory in RFC 8032, and what stops signature malleability.
//! 2. `A` and `R` decode under RFC 8032 section 5.1.3: canonical `y < p`, a square root
//!    exists, and `x = 0` with the sign bit set is rejected.
//! 3. Neither `A` nor `R` has small order (8-torsion: the identity and the 7 other points of
//!    order 2, 4, 8).
//! 4. The **cofactorless** equation `[S]B = R + [k]A`, checked as
//!    `encode([S]B - [k]A) == R_bytes`.
//!
//! This is the policy of libsodium's `crypto_sign_verify_detached` and of
//! ed25519-dalek's `verify_strict`. RFC 8032 permits the cofactorless check ("sufficient,
//! but not required"). OpenSSH (SUPERCOP `ref` code) is more permissive: it checks only the
//! top three bits of `S`, accepts small-order keys and points, and compares `R` by bytes like
//! we do. An honest signer (OpenSSH, Go, OpenSSL, us) never produces a signature or key that
//! the extra rules reject — they matter only against crafted inputs — so the stricter rules
//! cost no interoperability. Against the twelve "Taming the many EdDSAs" vectors we accept
//! exactly case 3 (mixed-order `A` and `R`, valid both ways), like libsodium; see the test
//! suite.

use crate::curve25519::edwards::EdwardsPoint;
use crate::curve25519::scalar::Scalar;
use crate::error::{Error, Result};
use crate::hash::{Hash, Sha512};
use crate::zeroize::Zeroize;

pub const SEED_LEN: usize = 32;
pub const PUBLIC_KEY_LEN: usize = 32;
pub const SIGNATURE_LEN: usize = 64;

/// A signing key (the 32-byte RFC 8032 private key, a.k.a. seed, plus what is derived from
/// it). Not `Copy`, not printable, erased on drop.
pub struct SigningKey {
    seed: [u8; 32],
    s: Scalar,
    prefix: [u8; 32],
    public: VerifyingKey,
}

impl SigningKey {
    /// Derives the key from the RFC 8032 private key. Scrubs its dead stack afterwards.
    pub fn from_seed(seed: &[u8; 32]) -> SigningKey {
        let k = SigningKey::derive(seed);
        crate::zeroize::scrub_stack();
        k
    }

    #[inline(never)]
    pub(crate) fn derive(seed: &[u8; 32]) -> SigningKey {
        let mut h = Sha512::digest(seed);
        let mut sb = [0u8; 32];
        sb.copy_from_slice(&h[..32]);
        sb[0] &= 248;
        sb[31] &= 127;
        sb[31] |= 64;
        // [s]B = [s mod L]B because B has order L; the scalar arithmetic needs s mod L too.
        let s = Scalar::from_bytes_mod_order(&sb);
        let mut prefix = [0u8; 32];
        prefix.copy_from_slice(&h[32..]);
        let a = EdwardsPoint::mul_base(&s);
        h.zeroize();
        sb.zeroize();
        SigningKey {
            seed: *seed,
            s,
            prefix,
            public: VerifyingKey {
                bytes: a.compress(),
                point: a,
            },
        }
    }

    /// A fresh random key.
    pub fn generate(rng: &mut impl crate::rand::CryptoRng) -> SigningKey {
        let mut seed = [0u8; 32];
        rng.fill_bytes(&mut seed);
        let k = SigningKey::from_seed(&seed);
        seed.zeroize();
        k
    }

    /// The RFC 8032 private key (what OpenSSH stores as the first half of its 64-byte key).
    pub fn seed(&self) -> &[u8; 32] {
        &self.seed
    }

    pub fn verifying_key(&self) -> &VerifyingKey {
        &self.public
    }

    /// Signs `msg` (deterministic). Scrubs its dead stack afterwards: the nonce `r`, which
    /// together with the public signature would give the key, must not linger.
    pub fn sign(&self, msg: &[u8]) -> Signature {
        let s = self.sign_inner(msg);
        crate::zeroize::scrub_stack();
        s
    }

    #[inline(never)]
    pub(crate) fn sign_inner(&self, msg: &[u8]) -> Signature {
        let mut h = Sha512::new();
        h.update(&self.prefix);
        h.update(msg);
        let mut rh = h.finalize();
        let r = Scalar::from_bytes_mod_order_wide(&rh);
        rh.zeroize();
        let big_r = EdwardsPoint::mul_base(&r).compress();

        let mut h = Sha512::new();
        h.update(&big_r);
        h.update(&self.public.bytes);
        h.update(msg);
        let k = Scalar::from_bytes_mod_order_wide(&h.finalize());
        let s = k.mul_add(&self.s, &r);

        let mut sig = [0u8; 64];
        sig[..32].copy_from_slice(&big_r);
        sig[32..].copy_from_slice(&s.to_bytes());
        Signature(sig)
    }
}

impl Drop for SigningKey {
    fn drop(&mut self) {
        self.seed.zeroize();
        self.prefix.zeroize();
        // `s` erases itself.
    }
}

impl core::fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ed25519::SigningKey")
            .field("public", &self.public)
            .finish_non_exhaustive()
    }
}

/// A validated public key: canonical, on the curve, not of small order.
#[derive(Clone, Copy)]
pub struct VerifyingKey {
    bytes: [u8; 32],
    point: EdwardsPoint,
}

impl VerifyingKey {
    /// Decodes and validates (rules 2 and 3 of the module docs).
    pub fn from_bytes(bytes: &[u8; 32]) -> Result<VerifyingKey> {
        let point = EdwardsPoint::decompress_vartime(bytes).ok_or(Error::InvalidPublicKey)?;
        if point.is_small_order().into_bool() {
            return Err(Error::InvalidPublicKey);
        }
        Ok(VerifyingKey {
            bytes: *bytes,
            point,
        })
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.bytes
    }

    /// Strict verification (see the module docs). Variable time: key, message and signature
    /// are public.
    pub fn verify_vartime(&self, msg: &[u8], sig: &Signature) -> Result<()> {
        let r_bytes: &[u8; 32] = sig.0[..32].try_into().unwrap();
        let s_bytes: &[u8; 32] = sig.0[32..].try_into().unwrap();
        let s = Scalar::from_canonical_bytes(s_bytes).ok_or(Error::InvalidSignature)?;
        let r = EdwardsPoint::decompress_vartime(r_bytes).ok_or(Error::InvalidSignature)?;
        if r.is_small_order().into_bool() {
            return Err(Error::InvalidSignature);
        }
        let mut h = Sha512::new();
        h.update(r_bytes);
        h.update(&self.bytes);
        h.update(msg);
        let k = Scalar::from_bytes_mod_order_wide(&h.finalize());
        // R' = [S]B - [k]A = [k](-A) + [S]B. Negate the point, not the scalar: for a key with
        // a torsion component [L - k]A != -[k]A (Wycheproof's mixed-order keys catch this).
        let check =
            EdwardsPoint::vartime_double_scalar_mul_basepoint(&k, &self.point.neg(), &s).compress();
        if check == *r_bytes {
            Ok(())
        } else {
            Err(Error::InvalidSignature)
        }
    }
}

impl PartialEq for VerifyingKey {
    fn eq(&self, other: &Self) -> bool {
        self.bytes == other.bytes
    }
}

impl Eq for VerifyingKey {}

impl core::fmt::Debug for VerifyingKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "ed25519::VerifyingKey(")?;
        for b in self.bytes {
            write!(f, "{b:02x}")?;
        }
        write!(f, ")")
    }
}

/// `R || S`. Parsing does not validate; [`VerifyingKey::verify_vartime`] does.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Signature(pub [u8; 64]);

impl Signature {
    pub fn from_bytes(b: &[u8; 64]) -> Signature {
        Signature(*b)
    }

    pub fn to_bytes(&self) -> [u8; 64] {
        self.0
    }
}

impl core::fmt::Debug for Signature {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "ed25519::Signature(")?;
        for b in self.0 {
            write!(f, "{b:02x}")?;
        }
        write!(f, ")")
    }
}
