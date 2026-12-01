//! Integers modulo the prime group order `L = 2^252 + 27742317777372353535851937790883648493`.
//!
//! Construction: five 52-bit limbs in `u64` (260 bits) with Montgomery multiplication
//! (`R = 2^260`), word-by-word reduction with `u128` accumulators — the representation of
//! curve25519-dalek's `u64` scalar backend. Every operation is straight-line and constant
//! time: the only conditional, the final `-L`, is a borrow mask.
//!
//! * Wide reduction (64-byte hash outputs, RFC 8032's `SHA-512(...) mod L`): split the 512
//!   bits as `lo + hi·2^260` (`lo < 2^260`, `hi < 2^252`) and compute
//!   `lo·R·R^-1 + hi·R^2·R^-1 = lo + hi·2^260 (mod L)`. Both Montgomery products have inputs
//!   whose product is `< 2^260·L`, which keeps the reduction's output `< 2L`, so one
//!   conditional subtraction makes it canonical.
//! * `a·b` is `mont(mont(a, b), R^2)`; `a + b` is a limb add and one conditional subtraction.
//!
//! Values are always canonical (`< L`). [`Scalar`] is not `Copy` (it is often a secret) and
//! erases itself on drop.

use crate::ct::Choice;
use crate::zeroize::Zeroize;

const M52: u64 = (1 << 52) - 1;

/// L in 52-bit limbs.
const L: [u64; 5] = [
    671914833335277,
    3916664325105025,
    1367801,
    0,
    17592186044416,
];
/// `-L^-1 mod 2^52`.
const LFACTOR: u64 = 1439961107955227;
/// `R = 2^260 mod L`.
const R: [u64; 5] = [
    4302102966953709,
    1049714374468698,
    4503599278581019,
    4503599627370495,
    17592186044415,
];
/// `R^2 = 2^520 mod L`.
const RR: [u64; 5] = [
    2764609938444603,
    3768881411696287,
    1616719297148420,
    1087343033131391,
    10175238647962,
];

/// The group order as little-endian bytes.
pub const L_BYTES: [u8; 32] = [
    0xed, 0xd3, 0xf5, 0x5c, 0x1a, 0x63, 0x12, 0x58, 0xd6, 0x9c, 0xf7, 0xa2, 0xde, 0xf9, 0xde, 0x14,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x10,
];

#[derive(Clone)]
pub struct Scalar(pub(crate) [u64; 5]);

#[inline(always)]
fn m(a: u64, b: u64) -> u128 {
    a as u128 * b as u128
}

/// `a - b`, plus `L` if that is negative. Needs limbs `< 2^52` and `-L <= a - b < L`; the
/// result is then in `[0, L)`.
fn sub_mod(a: &[u64; 5], b: &[u64; 5]) -> [u64; 5] {
    let mut d = [0u64; 5];
    let mut borrow = 0u64;
    for i in 0..5 {
        // a[i] - b[i] - borrow is in (-2^52 - 1, 2^52): the top bit of the wrapped word is
        // the borrow and the low 52 bits the digit.
        borrow = a[i].wrapping_sub(b[i] + (borrow >> 63));
        d[i] = borrow & M52;
    }
    // Through the barrier: without it LLVM turns `L[i] & mask` into a branch on the borrow
    // (seen in the aarch64 release code of `mont_mul`).
    let mask = Choice::from_bit((borrow >> 63) as u8).mask_u64();
    let mut carry = 0u64;
    for i in 0..5 {
        carry = (carry >> 52) + d[i] + (L[i] & mask);
        d[i] = carry & M52;
    }
    d
}

/// Column sums of `a·b`: `z[k] = sum a[i]·b[j], i + j = k`, each `< 5·2^104`.
fn mul_wide(a: &[u64; 5], b: &[u64; 5]) -> [u128; 9] {
    let mut z = [0u128; 9];
    for i in 0..5 {
        for j in 0..5 {
            z[i + j] += m(a[i], b[j]);
        }
    }
    z
}

/// `z·R^-1 mod L` for `z < 2^260·L` (Montgomery reduction, one 52-bit word at a time).
///
/// Bounds: every accumulator is a column sum (`< 2^106.4`) plus at most five `n·L` terms
/// (`< 2^104` each) plus the previous carry (`< 2^56`): far below 2^128. The value before
/// the final subtraction is `(z + n·L)/2^260 < 2^260·L/2^260 + L = 2L`.
fn montgomery_reduce(z: &[u128; 9]) -> [u64; 5] {
    let mut n = [0u64; 5];
    let mut carry = 0u128;
    for i in 0..5 {
        let mut acc = z[i] + carry;
        for j in 0..i {
            acc += m(n[j], L[i - j]);
        }
        // Choose n[i] so that the low 52 bits of acc + n[i]·L[0] are zero.
        let ni = (acc as u64).wrapping_mul(LFACTOR) & M52;
        acc += m(ni, L[0]);
        debug_assert_eq!(acc as u64 & M52, 0);
        n[i] = ni;
        carry = acc >> 52;
    }
    let mut r = [0u64; 5];
    for k in 5..9 {
        let mut acc = z[k] + carry;
        for j in (k - 4)..5 {
            acc += m(n[j], L[k - j]);
        }
        r[k - 5] = acc as u64 & M52;
        carry = acc >> 52;
    }
    r[4] = carry as u64;
    let out = sub_mod(&r, &L);
    n.zeroize();
    r.zeroize();
    out
}

fn mont_mul(a: &[u64; 5], b: &[u64; 5]) -> [u64; 5] {
    let mut z = mul_wide(a, b);
    let r = montgomery_reduce(&z);
    z.zeroize();
    r
}

/// Unpacks 32 little-endian bytes into five 52-bit limbs (the top limb gets 48 bits).
fn unpack32(b: &[u8; 32]) -> [u64; 5] {
    let w: [u64; 4] =
        core::array::from_fn(|i| u64::from_le_bytes(b[8 * i..8 * i + 8].try_into().unwrap()));
    [
        w[0] & M52,
        (w[0] >> 52 | w[1] << 12) & M52,
        (w[1] >> 40 | w[2] << 24) & M52,
        (w[2] >> 28 | w[3] << 36) & M52,
        w[3] >> 16,
    ]
}

impl Scalar {
    pub const ZERO: Scalar = Scalar([0; 5]);
    pub const ONE: Scalar = Scalar([1, 0, 0, 0, 0]);

    /// `b mod L` for a 512-bit little-endian integer (RFC 8032 hash outputs).
    pub fn from_bytes_mod_order_wide(b: &[u8; 64]) -> Scalar {
        let w: [u64; 8] =
            core::array::from_fn(|i| u64::from_le_bytes(b[8 * i..8 * i + 8].try_into().unwrap()));
        let mut lo = [
            w[0] & M52,
            (w[0] >> 52 | w[1] << 12) & M52,
            (w[1] >> 40 | w[2] << 24) & M52,
            (w[2] >> 28 | w[3] << 36) & M52,
            (w[3] >> 16 | w[4] << 48) & M52,
        ];
        let mut hi = [
            (w[4] >> 4) & M52,
            (w[4] >> 56 | w[5] << 8) & M52,
            (w[5] >> 44 | w[6] << 20) & M52,
            (w[6] >> 32 | w[7] << 32) & M52,
            w[7] >> 20,
        ];
        let mut a = mont_mul(&lo, &R); // lo
        let mut b = mont_mul(&hi, &RR); // hi·2^260
        let s = Scalar::add_limbs(&a, &b);
        lo.zeroize();
        hi.zeroize();
        a.zeroize();
        b.zeroize();
        s
    }

    /// `b mod L` for a 256-bit little-endian integer.
    pub fn from_bytes_mod_order(b: &[u8; 32]) -> Scalar {
        let mut wide = [0u8; 64];
        wide[..32].copy_from_slice(b);
        let s = Scalar::from_bytes_mod_order_wide(&wide);
        wide.zeroize();
        s
    }

    /// The scalar encoded by `b` if it is canonical (`< L`), as RFC 8032 requires of a
    /// signature's `S`. Constant time in `b`.
    pub fn from_canonical_bytes(b: &[u8; 32]) -> Option<Scalar> {
        let l = unpack32(b);
        // b < L iff b - L borrows.
        let mut borrow = 0u64;
        for i in 0..5 {
            borrow = l[i].wrapping_sub(L[i] + (borrow >> 63));
        }
        let lt = Choice::from_bit((borrow >> 63) as u8);
        if lt.into_bool() {
            Some(Scalar(l))
        } else {
            None
        }
    }

    pub fn to_bytes(&self) -> [u8; 32] {
        let l = &self.0;
        let w = [
            l[0] | l[1] << 52,
            l[1] >> 12 | l[2] << 40,
            l[2] >> 24 | l[3] << 28,
            l[3] >> 36 | l[4] << 16,
        ];
        let mut out = [0u8; 32];
        for (o, w) in out.as_chunks_mut::<8>().0.iter_mut().zip(w) {
            o.copy_from_slice(&w.to_le_bytes());
        }
        out
    }

    fn add_limbs(a: &[u64; 5], b: &[u64; 5]) -> Scalar {
        // a, b < L, so a + b < 2L < 2^254: fits five 52-bit limbs after carrying.
        let mut s = [0u64; 5];
        let mut carry = 0u64;
        for i in 0..5 {
            carry = a[i] + b[i] + (carry >> 52);
            s[i] = carry & M52;
        }
        let r = Scalar(sub_mod(&s, &L));
        s.zeroize();
        r
    }

    pub fn add(&self, b: &Scalar) -> Scalar {
        Scalar::add_limbs(&self.0, &b.0)
    }

    pub fn mul(&self, b: &Scalar) -> Scalar {
        let mut ab = mont_mul(&self.0, &b.0); // a·b·R^-1
        let r = Scalar(mont_mul(&ab, &RR)); // a·b
        ab.zeroize();
        r
    }

    /// `self·b + c`.
    pub fn mul_add(&self, b: &Scalar, c: &Scalar) -> Scalar {
        self.mul(b).add(c)
    }

    pub fn neg(&self) -> Scalar {
        Scalar(sub_mod(&[0; 5], &self.0))
    }

    /// Signed radix-16 digits `e[0..64]` in `[-8, 8]` with `self = sum e[i]·16^i`, for the
    /// constant-time fixed-window scalar multiplication. Branch-free (arithmetic shifts of
    /// signed digits).
    pub fn to_radix16(&self) -> [i8; 64] {
        let mut b = self.to_bytes();
        let mut e = [0i8; 64];
        for i in 0..32 {
            e[2 * i] = (b[i] & 15) as i8;
            e[2 * i + 1] = (b[i] >> 4) as i8;
        }
        // Digits in [0, 15] become [-8, 7] with a carry into the next one. The scalar is
        // < L < 2^253, so the top digit is <= 1 before and <= 2 after its carry.
        let mut carry = 0i8;
        for d in e.iter_mut().take(63) {
            *d += carry;
            carry = (*d + 8) >> 4;
            *d -= carry << 4;
        }
        e[63] += carry;
        b.zeroize();
        e
    }

    /// Width-`w` non-adjacent form (`2 <= w <= 8`): digits that are zero or odd in
    /// `(-2^(w-1), 2^(w-1))`, at most one non-zero digit in any `w` consecutive positions.
    /// **Variable time**: only for public scalars (signature verification).
    pub fn non_adjacent_form_vartime(&self, w: u32) -> [i8; 256] {
        debug_assert!((2..=8).contains(&w));
        let b = self.to_bytes();
        // Five words: subtracting a negative digit can carry past bit 255 briefly.
        let mut k = [0u64; 5];
        for i in 0..4 {
            k[i] = u64::from_le_bytes(b[8 * i..8 * i + 8].try_into().unwrap());
        }
        let width = 1i64 << w;
        let mut naf = [0i8; 256];
        let mut pos = 0;
        while k.iter().any(|&x| x != 0) {
            if k[0] & 1 == 1 {
                let mut d = (k[0] & (width as u64 - 1)) as i64;
                if d >= width / 2 {
                    d -= width;
                }
                naf[pos] = d as i8;
                if d > 0 {
                    // k -= d
                    let mut borrow = d as u64;
                    for x in k.iter_mut() {
                        let (v, o) = x.overflowing_sub(borrow);
                        *x = v;
                        borrow = o as u64;
                    }
                } else {
                    // k += -d
                    let mut carry = (-d) as u64;
                    for x in k.iter_mut() {
                        let (v, o) = x.overflowing_add(carry);
                        *x = v;
                        carry = o as u64;
                    }
                }
            }
            for i in 0..4 {
                k[i] = k[i] >> 1 | k[i + 1] << 63;
            }
            k[4] >>= 1;
            pos += 1;
        }
        naf
    }

    pub fn ct_eq(&self, other: &Scalar) -> Choice {
        crate::ct::eq_bytes(&self.to_bytes(), &other.to_bytes())
    }
}

impl Zeroize for Scalar {
    fn zeroize(&mut self) {
        self.0.zeroize();
    }
}

impl Drop for Scalar {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl core::fmt::Debug for Scalar {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Scalar(..)")
    }
}
