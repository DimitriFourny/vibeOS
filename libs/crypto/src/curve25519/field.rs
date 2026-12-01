//! Arithmetic in GF(p), p = 2^255 - 19.
//!
//! Construction: the radix-2^51 representation of the well-known 64-bit implementations
//! (curve25519-donna-c64, ref10's 64-bit descendants, curve25519-dalek's `u64` backend): five
//! unsaturated `u64` limbs, `value = l0 + l1·2^51 + l2·2^102 + l3·2^153 + l4·2^204`, products
//! accumulated in `u128`, and the wrap-around `2^255 = 19 (mod p)` folded into the products.
//! Values are kept *weakly* reduced; only [`FieldElement::to_bytes`] produces the canonical
//! representative.
//!
//! ## Bounds
//! Invariant: every limb of every `FieldElement` this module returns is `< 2^52` ("tight").
//! [`weak_reduce`] establishes it from any limbs `< 2^63`. Each operation states what it needs
//! and why the intermediate values fit:
//!
//! * `add`: `a + b < 2^53` per limb, then `weak_reduce`.
//! * `sub`: `a + 16p - b` per limb; `16p`'s limbs are `2^55 - 304` and `2^55 - 16`, larger than
//!   any tight `b`, so no underflow; the sum is `< 2^56`, then `weak_reduce`.
//! * `mul`/`square`: inputs `< 2^54` (tight values qualify with room to spare). See
//!   [`carry_wide`] for the product bounds.
//!
//! Every operation is straight-line code: no branch or index depends on a value.

use crate::ct::{self, Choice, CtSelect};

const M51: u64 = (1 << 51) - 1;

#[derive(Clone, Copy)]
pub struct FieldElement(pub(crate) [u64; 5]);

/// Carries limbs `< 2^63` down to the tight bound: l1..l4 `< 2^51`, l0 `< 2^51 + 19·2^13`.
#[inline(always)]
fn weak_reduce(mut l: [u64; 5]) -> FieldElement {
    // Each carry out is < 2^12 (limbs < 2^63), so the receiving limb stays < 2^64.
    let c = l[0] >> 51;
    l[0] &= M51;
    l[1] += c;
    let c = l[1] >> 51;
    l[1] &= M51;
    l[2] += c;
    let c = l[2] >> 51;
    l[2] &= M51;
    l[3] += c;
    let c = l[3] >> 51;
    l[3] &= M51;
    l[4] += c;
    let c = l[4] >> 51; // the part at 2^255, worth 19
    l[4] &= M51;
    l[0] += c * 19;
    FieldElement(l)
}

/// Reduces the five column sums of a product to a tight element.
///
/// Inputs (limbs `< 2^54`): a product is `< 2^108`, one multiplied by 19 is `< 2^112.25`, so
/// `c0..c3 < 2^114.3` and `c4` (no wrapped terms) `< 5·2^108 < 2^110.33`. After carrying
/// `c3 >> 51 < 2^63.3` into it, `c4 < 2^110.4`, its carry out is `< 2^59.4`, times 19 is
/// `< 2^63.7`: it fits in `u64` and so does `l0 + 19·carry`. One more carry from `l0` leaves
/// `l1 < 2^51 + 2^13`. All limbs end `< 2^52`.
#[inline(always)]
fn carry_wide(mut c: [u128; 5]) -> FieldElement {
    let mut l = [0u64; 5];
    c[1] += c[0] >> 51;
    l[0] = c[0] as u64 & M51;
    c[2] += c[1] >> 51;
    l[1] = c[1] as u64 & M51;
    c[3] += c[2] >> 51;
    l[2] = c[2] as u64 & M51;
    c[4] += c[3] >> 51;
    l[3] = c[3] as u64 & M51;
    let carry = (c[4] >> 51) as u64;
    l[4] = c[4] as u64 & M51;
    l[0] += carry * 19;
    l[1] += l[0] >> 51;
    l[0] &= M51;
    FieldElement(l)
}

#[inline(always)]
fn m(a: u64, b: u64) -> u128 {
    a as u128 * b as u128
}

impl FieldElement {
    pub const ZERO: FieldElement = FieldElement([0; 5]);
    pub const ONE: FieldElement = FieldElement([1, 0, 0, 0, 0]);

    /// Reads 32 little-endian bytes, ignoring the top bit (RFC 7748 and RFC 8032 both mask
    /// it). Values `>= p` are accepted and reduced by the arithmetic; callers that need a
    /// canonical encoding compare with [`to_bytes`](Self::to_bytes).
    pub const fn from_bytes(b: &[u8; 32]) -> FieldElement {
        const fn load8(b: &[u8; 32], i: usize) -> u64 {
            let mut v = 0u64;
            let mut k = 0;
            while k < 8 {
                v |= (b[i + k] as u64) << (8 * k);
                k += 1;
            }
            v
        }
        FieldElement([
            load8(b, 0) & M51,
            (load8(b, 6) >> 3) & M51,
            (load8(b, 12) >> 6) & M51,
            (load8(b, 19) >> 1) & M51,
            (load8(b, 24) >> 12) & M51,
        ])
    }

    /// The canonical encoding (value in `[0, p)`, 32 bytes little-endian, top bit 0).
    pub fn to_bytes(&self) -> [u8; 32] {
        // After weak_reduce the value is < 2^255 + 2^18 < 2p.
        let mut l = weak_reduce(self.0).0;
        // q = floor((value + 19) / 2^255), computed by an exact carry chain: 1 iff value >= p.
        let mut q = (l[0] + 19) >> 51;
        q = (l[1] + q) >> 51;
        q = (l[2] + q) >> 51;
        q = (l[3] + q) >> 51;
        q = (l[4] + q) >> 51;
        // value - q·p = value + 19q - q·2^255: add 19q, carry, and drop bit 255.
        l[0] += 19 * q;
        l[1] += l[0] >> 51;
        l[0] &= M51;
        l[2] += l[1] >> 51;
        l[1] &= M51;
        l[3] += l[2] >> 51;
        l[2] &= M51;
        l[4] += l[3] >> 51;
        l[3] &= M51;
        l[4] &= M51;
        let w = [
            l[0] | l[1] << 51,
            l[1] >> 13 | l[2] << 38,
            l[2] >> 26 | l[3] << 25,
            l[3] >> 39 | l[4] << 12,
        ];
        let mut out = [0u8; 32];
        for (o, w) in out.as_chunks_mut::<8>().0.iter_mut().zip(w) {
            o.copy_from_slice(&w.to_le_bytes());
        }
        out
    }

    /// Limbs, for tests checking the bound invariant.
    pub fn limbs(&self) -> [u64; 5] {
        self.0
    }

    /// An element with arbitrary limbs, for tests that push the operations to the input
    /// bound they are proved for (`< 2^54`), beyond the `< 2^52` invariant.
    #[doc(hidden)]
    pub fn from_limbs(l: [u64; 5]) -> FieldElement {
        assert!(l.iter().all(|&x| x < 1 << 54), "limb above 2^54");
        FieldElement(l)
    }

    pub fn add(&self, b: &FieldElement) -> FieldElement {
        let a = &self.0;
        let b = &b.0;
        weak_reduce([
            a[0] + b[0],
            a[1] + b[1],
            a[2] + b[2],
            a[3] + b[3],
            a[4] + b[4],
        ])
    }

    pub fn sub(&self, b: &FieldElement) -> FieldElement {
        const P16_0: u64 = 16 * ((1 << 51) - 19);
        const P16_N: u64 = 16 * ((1 << 51) - 1);
        let a = &self.0;
        let b = &b.0;
        weak_reduce([
            (a[0] + P16_0) - b[0],
            (a[1] + P16_N) - b[1],
            (a[2] + P16_N) - b[2],
            (a[3] + P16_N) - b[3],
            (a[4] + P16_N) - b[4],
        ])
    }

    pub fn neg(&self) -> FieldElement {
        FieldElement::ZERO.sub(self)
    }

    // Out of line on purpose: inlined at every call site it more than doubles the curve
    // code (fat LTO, opt-level 3) for about 20% of X25519 speed.
    #[inline(never)]
    pub fn mul(&self, b: &FieldElement) -> FieldElement {
        let [a0, a1, a2, a3, a4] = self.0;
        let [b0, b1, b2, b3, b4] = b.0;
        // b < 2^54, so 19·b < 2^58.3: still a u64.
        let (b1_19, b2_19, b3_19, b4_19) = (b1 * 19, b2 * 19, b3 * 19, b4 * 19);
        carry_wide([
            m(a0, b0) + m(a1, b4_19) + m(a2, b3_19) + m(a3, b2_19) + m(a4, b1_19),
            m(a0, b1) + m(a1, b0) + m(a2, b4_19) + m(a3, b3_19) + m(a4, b2_19),
            m(a0, b2) + m(a1, b1) + m(a2, b0) + m(a3, b4_19) + m(a4, b3_19),
            m(a0, b3) + m(a1, b2) + m(a2, b1) + m(a3, b0) + m(a4, b4_19),
            m(a0, b4) + m(a1, b3) + m(a2, b2) + m(a3, b1) + m(a4, b0),
        ])
    }

    pub fn square(&self) -> FieldElement {
        let [a0, a1, a2, a3, a4] = self.0;
        // Doubled and 19/38-scaled limbs: < 2^59.3 for a < 2^54; the column bounds of
        // `carry_wide` still hold (c0 < 2^114.4, c4 < 2^110.33).
        let (a0_2, a1_2) = (a0 * 2, a1 * 2);
        let (a1_38, a2_38, a3_38) = (a1 * 38, a2 * 38, a3 * 38);
        let (a3_19, a4_19) = (a3 * 19, a4 * 19);
        carry_wide([
            m(a0, a0) + m(a1_38, a4) + m(a2_38, a3),
            m(a0_2, a1) + m(a2_38, a4) + m(a3_19, a3),
            m(a0_2, a2) + m(a1, a1) + m(a3_38, a4),
            m(a0_2, a3) + m(a1_2, a2) + m(a4_19, a4),
            m(a0_2, a4) + m(a1_2, a3) + m(a2, a2),
        ])
    }

    /// `self^(2^k)`, `k >= 1`.
    pub fn pow2k(&self, k: u32) -> FieldElement {
        let mut r = self.square();
        for _ in 1..k {
            r = r.square();
        }
        r
    }

    /// Multiplication by a small constant (`k < 2^20`): products `< 2^72`, carried like a
    /// product (`c4 < 2^72`, its carry times 19 `< 2^26`).
    pub fn mul_small(&self, k: u32) -> FieldElement {
        let k = k as u64;
        let a = &self.0;
        carry_wide([m(a[0], k), m(a[1], k), m(a[2], k), m(a[3], k), m(a[4], k)])
    }

    /// Returns `(self^(2^250 - 1), self^11)`, the shared prefix of the inversion and square
    /// root addition chains.
    fn pow_2_250_minus_1(&self) -> (FieldElement, FieldElement) {
        let a = self;
        let t0 = a.square(); // 2
        let t1 = t0.pow2k(2).mul(a); // 9
        let a11 = t0.mul(&t1); // 11
        let t2 = a11.square(); // 22
        let t1 = t1.mul(&t2); // 31 = 2^5 - 1
        let t2 = t1.pow2k(5).mul(&t1); // 2^10 - 1
        let t3 = t2.pow2k(10).mul(&t2); // 2^20 - 1
        let t4 = t3.pow2k(20).mul(&t3); // 2^40 - 1
        let t3 = t4.pow2k(10).mul(&t2); // 2^50 - 1
        let t4 = t3.pow2k(50).mul(&t3); // 2^100 - 1
        let t5 = t4.pow2k(100).mul(&t4); // 2^200 - 1
        let t5 = t5.pow2k(50).mul(&t3); // 2^250 - 1
        (t5, a11)
    }

    /// `self^(p-2) = self^-1` (and `0` for `0`), by a fixed addition chain: 254 squarings and
    /// 11 multiplications, the same sequence for every input.
    pub fn invert(&self) -> FieldElement {
        let (t, a11) = self.pow_2_250_minus_1();
        t.pow2k(5).mul(&a11) // 2^255 - 32 + 11 = p - 2
    }

    /// `self^((p-5)/8) = self^(2^252 - 3)`, for square roots.
    pub fn pow_p58(&self) -> FieldElement {
        let (t, _) = self.pow_2_250_minus_1();
        t.pow2k(2).mul(self)
    }

    /// Low bit of the canonical value ("negative" in RFC 8032's sense).
    pub fn is_negative(&self) -> Choice {
        Choice::from_bit(self.to_bytes()[0] & 1)
    }

    pub fn is_zero(&self) -> Choice {
        ct::is_zero_bytes(&self.to_bytes())
    }

    pub fn ct_eq(&self, other: &FieldElement) -> Choice {
        ct::eq_bytes(&self.to_bytes(), &other.to_bytes())
    }

    pub fn ct_swap(c: Choice, a: &mut FieldElement, b: &mut FieldElement) {
        <[u64; 5]>::ct_swap(c, &mut a.0, &mut b.0);
    }
}

impl CtSelect for FieldElement {
    #[inline]
    fn ct_select(c: Choice, a: &Self, b: &Self) -> Self {
        FieldElement(<[u64; 5]>::ct_select(c, &a.0, &b.0))
    }

    #[inline]
    fn ct_swap(c: Choice, a: &mut Self, b: &mut Self) {
        <[u64; 5]>::ct_swap(c, &mut a.0, &mut b.0);
    }
}

/// Equality of the field values (constant time).
impl PartialEq for FieldElement {
    fn eq(&self, other: &Self) -> bool {
        self.ct_eq(other).into_bool()
    }
}

impl Eq for FieldElement {}

impl core::fmt::Debug for FieldElement {
    /// Field elements are often secret: never printed.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("FieldElement(..)")
    }
}

/// `d = -121665/121666`, the Edwards curve constant.
pub const D: FieldElement = FieldElement([
    929955233495203,
    466365720129213,
    1662059464998953,
    2033849074728123,
    1442794654840575,
]);

/// `2d`.
pub const D2: FieldElement = FieldElement([
    1859910466990425,
    932731440258426,
    1072319116312658,
    1815898335770999,
    633789495995903,
]);

/// `sqrt(-1) = 2^((p-1)/4)`.
pub const SQRT_M1: FieldElement = FieldElement([
    1718705420411056,
    234908883556509,
    2233514472574048,
    2117202627021982,
    765476049583133,
]);
