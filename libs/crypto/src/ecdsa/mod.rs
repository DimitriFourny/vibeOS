//! ECDSA signature **verification** over NIST P-256 and P-384 ([`p256`], [`p384`]) — what
//! TLS 1.3 (`ecdsa_secp256r1_sha256`, `ecdsa_secp384r1_sha384`) and X.509 certificates need.
//!
//! **Verify-only by construction.** There is no private-key type, no signing, no key
//! agreement and no public scalar multiplication: the arithmetic below is variable time
//! (it branches on the scalars and on the coordinates), which is acceptable only because
//! verification handles public values — the key, the signature, the digest of a public
//! message. Do not build signing or ECDH on it: those need constant-time code.
//!
//! Verification (FIPS 186-5 section 6.4.2, as in SEC 1 v2 section 4.1.4):
//! 1. The public key is an uncompressed SEC 1 point `04 || X || Y` with `X, Y < p` on the
//!    curve (cofactor 1, so every such point is in the prime-order group and is not the
//!    point at infinity, which has no affine encoding). Compressed (`02`/`03`), hybrid
//!    (`06`/`07`) and the infinity encoding (`00`) are refused: X.509 and TLS keys are
//!    uncompressed in practice (RFC 8422 section 5.1.2 deprecates the others for TLS).
//! 2. The signature is strict DER `SEQUENCE { INTEGER r, INTEGER s }` (definite, minimal
//!    lengths; minimal positive integers; nothing after it), and `1 <= r, s <= n - 1`.
//! 3. `e` = the leftmost `bitlen(n)` bits of the digest (any digest of 20..=64 bytes: a
//!    certificate may pair a P-256 key with SHA-384), reduced mod `n`.
//! 4. `w = s^-1 mod n` (Fermat: `s^(n-2)`), `u1 = e·w`, `u2 = r·w`,
//!    `R = u1·G + u2·Q` (Shamir's simultaneous double-and-add, Straus 1964 / Shamir),
//!    reject `R = O`, accept iff `x(R) mod n == r`.
//!
//! Point arithmetic: homogeneous projective coordinates with the **complete** addition
//! formula for `a = -3` of Renes, Costello and Batina, "Complete addition formulas for prime
//! order elliptic curves" (EUROCRYPT 2016), Algorithm 4 — also used for doubling (it is
//! complete: no special case for `P = Q`, `P = -Q` or the identity), as in RustCrypto's
//! `primeorder` crate. Field and scalar arithmetic: Montgomery multiplication
//! ([`crate::bigint`]).
//!
//! Malleability: if `(r, s)` verifies, so does `(r, n - s)`. ECDSA as standardised accepts
//! both, and so does this module (no "low-S" rule: TLS and X.509 do not have one).

pub mod p256;
pub mod p384;

use crate::bigint::{self, Modulus};
use crate::error::{Error, Result};

/// The domain parameters of a short Weierstrass curve with `a = -3` (big-endian limbs).
pub(crate) struct Params<const N: usize> {
    pub p: [u64; N],
    pub n: [u64; N],
    pub b: [u64; N],
    pub gx: [u64; N],
    pub gy: [u64; N],
    /// Bytes in a field element and in a scalar (`p` and `n` have the same length here).
    pub bytes: usize,
}

/// A point in homogeneous projective coordinates, Montgomery form; `Z = 0` is the identity.
#[derive(Clone, Copy)]
struct Point<const N: usize> {
    x: [u64; N],
    y: [u64; N],
    z: [u64; N],
}

struct Curve<const N: usize> {
    fp: Modulus<N>,
    fnm: Modulus<N>,
    /// `b` in Montgomery form.
    b: [u64; N],
}

impl<const N: usize> Curve<N> {
    fn new(params: &Params<N>) -> Self {
        // Both moduli are odd primes: `new` cannot fail on the constants.
        let fp = Modulus::new(&params.p).expect("p is odd");
        let fnm = Modulus::new(&params.n).expect("n is odd");
        let b = fp.to_mont(&params.b);
        Curve { fp, fnm, b }
    }

    fn identity(&self) -> Point<N> {
        Point {
            x: [0; N],
            y: self.fp.one_mont(),
            z: [0; N],
        }
    }

    /// An affine point (plain limbs, already validated) in projective Montgomery form.
    fn lift(&self, x: &[u64; N], y: &[u64; N]) -> Point<N> {
        Point {
            x: self.fp.to_mont(x),
            y: self.fp.to_mont(y),
            z: self.fp.one_mont(),
        }
    }

    /// `y^2 == x^3 - 3x + b` for `x, y < p` (plain limbs).
    fn on_curve(&self, x: &[u64; N], y: &[u64; N]) -> bool {
        let f = &self.fp;
        let (xm, ym) = (f.to_mont(x), f.to_mont(y));
        let y2 = f.mul(&ym, &ym);
        let x3 = f.mul(&f.mul(&xm, &xm), &xm);
        let three_x = f.add(&f.add(&xm, &xm), &xm);
        let rhs = f.add(&f.sub(&x3, &three_x), &self.b);
        y2 == rhs
    }

    /// `P + Q`: Renes–Costello–Batina 2016, Algorithm 4 (complete, `a = -3`). The step
    /// numbers are the paper's.
    fn add(&self, p: &Point<N>, q: &Point<N>) -> Point<N> {
        let f = &self.fp;
        let mul = |a: &[u64; N], b: &[u64; N]| f.mul(a, b);
        let add = |a: &[u64; N], b: &[u64; N]| f.add(a, b);
        let sub = |a: &[u64; N], b: &[u64; N]| f.sub(a, b);
        let triple = |a: &[u64; N]| add(&add(a, a), a);

        let xx = mul(&p.x, &q.x); // 1
        let yy = mul(&p.y, &q.y); // 2
        let zz = mul(&p.z, &q.z); // 3
        let xy = sub(&mul(&add(&p.x, &p.y), &add(&q.x, &q.y)), &add(&xx, &yy)); // 4-8
        let yz = sub(&mul(&add(&p.y, &p.z), &add(&q.y, &q.z)), &add(&yy, &zz)); // 9-13
        let xz = sub(&mul(&add(&p.x, &p.z), &add(&q.x, &q.z)), &add(&xx, &zz)); // 14-18
        let bzz3 = triple(&sub(&xz, &mul(&self.b, &zz))); // 19-22
        let yy_m = sub(&yy, &bzz3); // 23
        let yy_p = add(&yy, &bzz3); // 24
        let zz3 = triple(&zz); // 26-27
        let bxz3 = triple(&sub(&mul(&self.b, &xz), &add(&zz3, &xx))); // 25, 28-31
        let xx3_m_zz3 = sub(&triple(&xx), &zz3); // 32-34
        Point {
            x: sub(&mul(&yy_p, &xy), &mul(&yz, &bxz3)), // 35, 39, 40
            y: add(&mul(&yy_p, &yy_m), &mul(&xx3_m_zz3, &bxz3)), // 36-38
            z: add(&mul(&yy_m, &yz), &mul(&xy, &xx3_m_zz3)), // 41-43
        }
    }

    /// `u1·G + u2·Q` (plain scalars), Shamir's trick over the table `{G, Q, G + Q}`.
    fn double_mul(&self, u1: &[u64; N], g: &Point<N>, u2: &[u64; N], q: &Point<N>) -> Point<N> {
        let gq = self.add(g, q);
        let table = [g, q, &gq];
        let top = bigint::bits(u1).max(bigint::bits(u2));
        let mut acc = self.identity();
        for i in (0..top).rev() {
            acc = self.add(&acc, &acc);
            let idx = ((u1[i / 64] >> (i % 64)) & 1) | (((u2[i / 64] >> (i % 64)) & 1) << 1);
            if idx != 0 {
                acc = self.add(&acc, table[idx as usize - 1]);
            }
        }
        acc
    }

    /// `m - 2` (for Fermat inversion; the low limb of both moduli is far above 2).
    fn minus_two(m: &[u64; N]) -> [u64; N] {
        let mut e = *m;
        e[0] -= 2;
        e
    }
}

/// Validates an uncompressed SEC 1 point (module docs, rule 1).
pub(crate) fn decode_point<const N: usize>(
    params: &Params<N>,
    bytes: &[u8],
) -> Result<([u64; N], [u64; N])> {
    let l = params.bytes;
    if bytes.len() != 1 + 2 * l || bytes[0] != 0x04 {
        return Err(Error::InvalidPublicKey);
    }
    let x: [u64; N] = bigint::from_be_bytes(&bytes[1..1 + l]).ok_or(Error::InvalidPublicKey)?;
    let y: [u64; N] = bigint::from_be_bytes(&bytes[1 + l..]).ok_or(Error::InvalidPublicKey)?;
    if bigint::cmp(&x, &params.p).is_ge() || bigint::cmp(&y, &params.p).is_ge() {
        return Err(Error::InvalidPublicKey);
    }
    if !Curve::new(params).on_curve(&x, &y) {
        return Err(Error::InvalidPublicKey);
    }
    Ok((x, y))
}

/// `1 <= v <= n - 1`.
fn scalar_in_range<const N: usize>(params: &Params<N>, v: &[u64; N]) -> bool {
    !bigint::is_zero(v) && bigint::cmp(v, &params.n).is_lt()
}

/// `(r, s)` from two big-endian fixed-width scalars.
pub(crate) fn decode_scalars<const N: usize>(
    params: &Params<N>,
    r: &[u8],
    s: &[u8],
) -> Result<([u64; N], [u64; N])> {
    if r.len() != params.bytes || s.len() != params.bytes {
        return Err(Error::InvalidSignature);
    }
    let r: [u64; N] = bigint::from_be_bytes(r).ok_or(Error::InvalidSignature)?;
    let s: [u64; N] = bigint::from_be_bytes(s).ok_or(Error::InvalidSignature)?;
    if !scalar_in_range(params, &r) || !scalar_in_range(params, &s) {
        return Err(Error::InvalidSignature);
    }
    Ok((r, s))
}

/// One DER TLV with tag `tag` at the start of `der`: `(contents, rest)`. Short-form lengths
/// only: an ECDSA-Sig-Value for these curves is at most 104 bytes of contents, so a long form
/// could only be a non-minimal encoding, which DER forbids. (Any long form would also fail the
/// length checks that follow; refusing it here keeps the rule visible.)
fn der_tlv(der: &[u8], tag: u8) -> Result<(&[u8], &[u8])> {
    if der.len() < 2 || der[0] != tag || der[1] >= 0x80 {
        return Err(Error::InvalidSignature);
    }
    let len = der[1] as usize;
    let rest = &der[2..];
    if rest.len() < len {
        return Err(Error::InvalidSignature);
    }
    Ok(rest.split_at(len))
}

/// A minimally encoded, positive DER INTEGER's magnitude (no leading zero byte).
fn der_uint(content: &[u8]) -> Result<&[u8]> {
    match content {
        [] => Err(Error::InvalidSignature),
        [b, ..] if b & 0x80 != 0 => Err(Error::InvalidSignature), // negative
        [0, next, ..] if next & 0x80 == 0 => Err(Error::InvalidSignature), // non-minimal
        [0, rest @ ..] => Ok(rest),
        _ => Ok(content),
    }
}

/// Strict DER `ECDSA-Sig-Value` (module docs, rule 2).
pub(crate) fn decode_der<const N: usize>(
    params: &Params<N>,
    der: &[u8],
) -> Result<([u64; N], [u64; N])> {
    let (seq, rest) = der_tlv(der, 0x30)?;
    if !rest.is_empty() {
        return Err(Error::InvalidSignature);
    }
    let (r, seq) = der_tlv(seq, 0x02)?;
    let (s, seq) = der_tlv(seq, 0x02)?;
    if !seq.is_empty() {
        return Err(Error::InvalidSignature);
    }
    let (r, s) = (der_uint(r)?, der_uint(s)?);
    if r.len() > params.bytes || s.len() > params.bytes {
        return Err(Error::InvalidSignature);
    }
    let r: [u64; N] = bigint::from_be_bytes(r).ok_or(Error::InvalidSignature)?;
    let s: [u64; N] = bigint::from_be_bytes(s).ok_or(Error::InvalidSignature)?;
    if !scalar_in_range(params, &r) || !scalar_in_range(params, &s) {
        return Err(Error::InvalidSignature);
    }
    Ok((r, s))
}

/// FIPS 186-5 section 6.4.2 (module docs, rules 3 and 4). `q` was validated by
/// [`decode_point`], `(r, s)` by [`decode_der`] / [`decode_scalars`].
pub(crate) fn verify<const N: usize>(
    params: &Params<N>,
    q: &([u64; N], [u64; N]),
    digest: &[u8],
    r: &[u64; N],
    s: &[u64; N],
) -> Result<()> {
    if !(20..=64).contains(&digest.len()) {
        return Err(Error::InvalidLength);
    }
    // `r` and `s` are in [1, n-1]: the only constructors of a signature check it.
    let c = Curve::new(params);
    let fnm = &c.fnm;
    // bits2int: the leftmost bitlen(n) bits (bitlen(n) = 8·bytes for both curves).
    let e_bytes = &digest[..digest.len().min(params.bytes)];
    let e: [u64; N] = bigint::from_be_bytes(e_bytes).ok_or(Error::InvalidLength)?;
    // e < 2^bitlen(n) < 2n. (The CIOS product below would also reduce an e in [n, 2^bitlen):
    // this keeps the documented `< n` precondition of `mul` true rather than incidental.)
    let e = fnm.reduce_once(&e);

    // w = s^(n-2) in the Montgomery domain; mul(plain, mont) gives a plain product.
    let w = fnm.pow_vartime(&fnm.to_mont(s), &Curve::minus_two(&params.n));
    let u1 = fnm.mul(&e, &w);
    let u2 = fnm.mul(r, &w);

    let g = c.lift(&params.gx, &params.gy);
    let qp = c.lift(&q.0, &q.1);
    let rp = c.double_mul(&u1, &g, &u2, &qp);
    // FIPS 186-5 6.4.2 step 6. (The identity is (0 : Y : 0), so without this check x would
    // be 0 and never equal r >= 1: the check is what the standard writes, kept explicit.)
    if bigint::is_zero(&rp.z) {
        return Err(Error::InvalidSignature);
    }
    let fp = &c.fp;
    let zinv = fp.pow_vartime(&rp.z, &Curve::minus_two(&params.p));
    let x = fp.leave_mont(&fp.mul(&rp.x, &zinv));
    // x < p < 2n for both curves (Hasse): one subtraction reduces it mod n.
    let x = fnm.reduce_once(&x);
    if x == *r {
        Ok(())
    } else {
        Err(Error::InvalidSignature)
    }
}

/// The public API of one curve (the same for P-256 and P-384).
macro_rules! curve_api {
    ($limbs:literal, $bytes:literal, $params:expr, $name:literal) => {
        use crate::error::Result;
        use crate::hash::Hash;

        /// Length of a field element and of a scalar, in bytes.
        pub const SCALAR_LEN: usize = $bytes;
        /// Length of an uncompressed SEC 1 public key (`04 || X || Y`).
        pub const PUBLIC_KEY_LEN: usize = 1 + 2 * $bytes;

        const PARAMS: super::Params<$limbs> = $params;

        #[doc = concat!("A validated ", $name, " public key (a point on the curve, not the identity).")]
        #[derive(Clone, Copy, PartialEq, Eq)]
        pub struct VerifyingKey {
            q: ([u64; $limbs], [u64; $limbs]),
        }

        impl VerifyingKey {
            /// An uncompressed SEC 1 point `04 || X || Y`, fully validated (see the module
            /// docs of [`crate::ecdsa`]).
            pub fn from_sec1_bytes(bytes: &[u8]) -> Result<VerifyingKey> {
                Ok(VerifyingKey {
                    q: super::decode_point(&PARAMS, bytes)?,
                })
            }

            /// Verifies `sig` over a message digest (20..=64 bytes; truncated to the
            /// leftmost bits of the group order as FIPS 186 says). Variable time: every
            /// input is public.
            pub fn verify_digest_vartime(&self, digest: &[u8], sig: &Signature) -> Result<()> {
                super::verify(&PARAMS, &self.q, digest, &sig.r, &sig.s)
            }

            /// Verifies `sig` over SHA-256(`msg`).
            pub fn verify_sha256_vartime(&self, msg: &[u8], sig: &Signature) -> Result<()> {
                self.verify_digest_vartime(&crate::hash::Sha256::digest(msg), sig)
            }

            /// Verifies `sig` over SHA-384(`msg`).
            pub fn verify_sha384_vartime(&self, msg: &[u8], sig: &Signature) -> Result<()> {
                self.verify_digest_vartime(&crate::hash::Sha384::digest(msg), sig)
            }
        }

        impl core::fmt::Debug for VerifyingKey {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str(concat!($name, " VerifyingKey"))
            }
        }

        /// A signature `(r, s)` with `1 <= r, s <= n - 1`.
        #[derive(Clone, Copy, PartialEq, Eq)]
        pub struct Signature {
            r: [u64; $limbs],
            s: [u64; $limbs],
        }

        impl Signature {
            /// Strict DER `ECDSA-Sig-Value` (what TLS and X.509 carry).
            pub fn from_der(der: &[u8]) -> Result<Signature> {
                let (r, s) = super::decode_der(&PARAMS, der)?;
                Ok(Signature { r, s })
            }

            /// Big-endian fixed-width `r` and `s`.
            pub fn from_scalars(r: &[u8; $bytes], s: &[u8; $bytes]) -> Result<Signature> {
                let (r, s) = super::decode_scalars(&PARAMS, r, s)?;
                Ok(Signature { r, s })
            }
        }

        impl core::fmt::Debug for Signature {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str(concat!($name, " Signature"))
            }
        }
    };
}

pub(crate) use curve_api;

#[cfg(test)]
mod tests {
    use super::*;

    fn check_curve<const N: usize>(params: &Params<N>) {
        let c = Curve::new(params);
        assert!(c.on_curve(&params.gx, &params.gy));
        let g = c.lift(&params.gx, &params.gy);
        // [n]G = O and [n-1]G = -G.
        let mut n1 = params.n;
        n1[0] -= 1;
        let one = {
            let mut o = [0u64; N];
            o[0] = 1;
            o
        };
        let id = c.identity();
        let ng = c.double_mul(&params.n, &g, &[0; N], &g);
        assert!(bigint::is_zero(&ng.z), "[n]G != O");
        let m = c.double_mul(&n1, &g, &one, &g);
        assert!(bigint::is_zero(&m.z), "[n-1]G + G != O");
        // Identity is neutral; P + P == 2P through double_mul.
        let s = c.add(&g, &id);
        let two = c.add(&g, &g);
        let mut k2 = [0u64; N];
        k2[0] = 2;
        let two_b = c.double_mul(&k2, &g, &[0; N], &g);
        let eqp = |a: &Point<N>, b: &Point<N>| {
            let f = &c.fp;
            f.mul(&a.x, &b.z) == f.mul(&b.x, &a.z) && f.mul(&a.y, &b.z) == f.mul(&b.y, &a.z)
        };
        assert!(eqp(&s, &g));
        assert!(eqp(&two, &two_b));
    }

    #[test]
    fn group_order() {
        check_curve(&p256::PARAMS_FOR_TESTS);
        check_curve(&p384::PARAMS_FOR_TESTS);
    }

    #[test]
    fn der_integers() {
        assert!(der_uint(&[]).is_err());
        assert!(der_uint(&[0x80]).is_err());
        assert!(der_uint(&[0, 0x7f]).is_err());
        assert_eq!(der_uint(&[0, 0x80]).unwrap(), &[0x80]);
        assert_eq!(der_uint(&[0]).unwrap(), &[] as &[u8]);
        assert_eq!(der_uint(&[1, 2]).unwrap(), &[1, 2]);
    }
}
