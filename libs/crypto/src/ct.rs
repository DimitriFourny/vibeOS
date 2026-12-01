//! Constant-time helpers: a secret boolean ([`Choice`]), equality, selection and swap.
//!
//! Construction (the discipline of the `subtle` crate and of BearSSL's constant-time notes):
//! a secret bit is turned into an all-zeros / all-ones mask (`0 - bit`), selection is
//! `b ^ (mask & (a ^ b))`, comparisons are computed with arithmetic on the full word (never
//! `==` on secrets, which compiles to a flag and invites a branch), and every value that
//! carries a secret *bit* passes through [`barrier`] — a volatile read, the same optimization
//! barrier `subtle` uses — so the optimizer cannot prove that it is 0 or 1 and rewrite the
//! masking back into a branch or a conditional table index.
//!
//! Rust gives no constant-time guarantee; the generated aarch64 code of these helpers was
//! inspected in release mode (see the crate docs). Revealing a [`Choice`] is explicit:
//! [`Choice::into_bool`] is the only way out and is used only on values that are public
//! anyway (did the tag match? did the signature verify?).

use core::ops::{BitAnd, BitOr, Not};

/// Hides `x` from the optimizer: the compiler must assume the result can be any value.
#[inline(always)]
pub fn barrier(x: u8) -> u8 {
    // SAFETY: `&x` is a valid, aligned, initialized local; a volatile read of it is always
    // sound. Volatile only stops the optimizer from reasoning about the value.
    unsafe { core::ptr::read_volatile(&x) }
}

/// Same as [`barrier`] for a 64-bit word (masks derived from a [`Choice`]).
#[inline(always)]
pub fn barrier_u64(x: u64) -> u64 {
    // SAFETY: as in `barrier`.
    unsafe { core::ptr::read_volatile(&x) }
}

/// A secret boolean: `0` or `1`, never branched on.
#[derive(Clone, Copy)]
pub struct Choice(u8);

impl Choice {
    pub const TRUE: Choice = Choice(1);
    pub const FALSE: Choice = Choice(0);

    /// `bit` must be 0 or 1 (only the low bit is kept).
    #[inline(always)]
    pub fn from_bit(bit: u8) -> Choice {
        Choice(barrier(bit & 1))
    }

    /// Reveals the bit. Only for values that are public (a MAC that did or did not match).
    #[inline]
    pub fn into_bool(self) -> bool {
        barrier(self.0) != 0
    }

    /// `0` or `u64::MAX`.
    #[inline(always)]
    pub fn mask_u64(self) -> u64 {
        barrier_u64(self.0 as u64).wrapping_neg()
    }

    /// `0` or `u32::MAX`.
    #[inline(always)]
    pub fn mask_u32(self) -> u32 {
        self.mask_u64() as u32
    }

    /// `0` or `0xff`.
    #[inline(always)]
    pub fn mask_u8(self) -> u8 {
        self.mask_u64() as u8
    }
}

impl BitAnd for Choice {
    type Output = Choice;
    #[inline(always)]
    fn bitand(self, rhs: Choice) -> Choice {
        Choice::from_bit(self.0 & rhs.0)
    }
}

impl BitOr for Choice {
    type Output = Choice;
    #[inline(always)]
    fn bitor(self, rhs: Choice) -> Choice {
        Choice::from_bit(self.0 | rhs.0)
    }
}

impl Not for Choice {
    type Output = Choice;
    #[inline(always)]
    fn not(self) -> Choice {
        Choice::from_bit(self.0 ^ 1)
    }
}

/// `x == 0` without a comparison: `x | -x` has its top bit set iff `x != 0`.
#[inline(always)]
pub fn is_zero_u64(x: u64) -> Choice {
    Choice::from_bit((((x | x.wrapping_neg()) >> 63) ^ 1) as u8)
}

/// `a == b`.
#[inline(always)]
pub fn eq_u64(a: u64, b: u64) -> Choice {
    is_zero_u64(a ^ b)
}

/// `a < b` (unsigned): the borrow out of `a - b`, computed as in BearSSL's `LT`.
#[inline(always)]
pub fn lt_u64(a: u64, b: u64) -> Choice {
    let d = a.wrapping_sub(b);
    Choice::from_bit(((a ^ ((a ^ b) | (d ^ b))) >> 63) as u8)
}

/// Byte-string equality in time that depends only on the lengths (which are public). Slices
/// of different lengths are unequal.
pub fn eq_bytes(a: &[u8], b: &[u8]) -> Choice {
    if a.len() != b.len() {
        return Choice::FALSE;
    }
    let mut acc = 0u8;
    for (x, y) in a.iter().zip(b) {
        acc |= x ^ y;
    }
    is_zero_u64(barrier(acc) as u64)
}

/// Whether every byte is zero (constant time in the contents).
pub fn is_zero_bytes(a: &[u8]) -> Choice {
    let mut acc = 0u8;
    for x in a {
        acc |= x;
    }
    is_zero_u64(barrier(acc) as u64)
}

/// Types that can be selected and swapped without branching on the [`Choice`].
pub trait CtSelect: Sized {
    /// `if c { a } else { b }`.
    fn ct_select(c: Choice, a: &Self, b: &Self) -> Self;

    /// `if c { *self = other }`.
    fn ct_assign(&mut self, other: &Self, c: Choice) {
        *self = Self::ct_select(c, other, self);
    }

    /// `if c { swap(a, b) }`.
    fn ct_swap(c: Choice, a: &mut Self, b: &mut Self) {
        let t = Self::ct_select(c, b, a);
        *b = Self::ct_select(c, a, b);
        *a = t;
    }
}

impl CtSelect for u64 {
    #[inline(always)]
    fn ct_select(c: Choice, a: &u64, b: &u64) -> u64 {
        b ^ (c.mask_u64() & (a ^ b))
    }

    #[inline(always)]
    fn ct_swap(c: Choice, a: &mut u64, b: &mut u64) {
        let t = c.mask_u64() & (*a ^ *b);
        *a ^= t;
        *b ^= t;
    }
}

impl CtSelect for u8 {
    #[inline(always)]
    fn ct_select(c: Choice, a: &u8, b: &u8) -> u8 {
        b ^ (c.mask_u8() & (a ^ b))
    }
}

impl<const N: usize> CtSelect for [u64; N] {
    #[inline]
    fn ct_select(c: Choice, a: &Self, b: &Self) -> Self {
        let m = c.mask_u64();
        let mut r = *b;
        for i in 0..N {
            r[i] ^= m & (a[i] ^ b[i]);
        }
        r
    }

    #[inline]
    fn ct_swap(c: Choice, a: &mut Self, b: &mut Self) {
        let m = c.mask_u64();
        for i in 0..N {
            let t = m & (a[i] ^ b[i]);
            a[i] ^= t;
            b[i] ^= t;
        }
    }
}

impl<const N: usize> CtSelect for [u8; N] {
    #[inline]
    fn ct_select(c: Choice, a: &Self, b: &Self) -> Self {
        let m = c.mask_u8();
        let mut r = *b;
        for i in 0..N {
            r[i] ^= m & (a[i] ^ b[i]);
        }
        r
    }
}

/// `if c { dst.copy_from_slice(src) }` for equal-length slices (panics otherwise: lengths are
/// public).
pub fn ct_copy(c: Choice, dst: &mut [u8], src: &[u8]) {
    assert_eq!(dst.len(), src.len());
    let m = c.mask_u8();
    for (d, s) in dst.iter_mut().zip(src) {
        *d ^= m & (*d ^ s);
    }
}
