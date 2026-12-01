//! Fixed-size modular arithmetic for **public** values: RSA signature verification (moduli
//! up to 8192 bits) and the P-256/P-384 field and scalar arithmetic of ECDSA verification.
//!
//! **Variable time.** Everything here branches on and loops over the values it is given. That
//! is acceptable only because every caller works on public data (keys, signatures, digests of
//! public messages); nothing secret may ever go through this module. Keep it crate-private.
//!
//! Construction:
//! * Numbers are little-endian arrays of 64-bit limbs of a fixed capacity `N` (no heap);
//!   a [`Modulus`] uses the first `len` limbs and keeps the rest zero.
//! * Multiplication is Montgomery's, in the CIOS form (Koç, Acar, Kaliski, "Analyzing and
//!   Comparing Montgomery Multiplication Algorithms", IEEE Micro 1996, section 4.2) with
//!   `R = 2^(64·len)` — the structure of BearSSL's `br_i62_montymul` / `br_i31_montymul`
//!   and of OpenSSL's `bn_mul_mont` fallback. Inputs are below the modulus; the result is
//!   below the modulus after one final conditional subtraction.
//! * `-m^-1 mod 2^64` by Newton iteration (`x = x·(2 - m·x)`, each step doubles the correct
//!   low bits; BearSSL `br_i31_ninv31`, Dussé–Kaliski).
//! * `R^2 mod m` without division: start from `2^(bits-1)` (which is below `m`), then double
//!   with a conditional subtraction until `2^(2·64·len)` — what BearSSL's `br_i31_to_monty`
//!   achieves by repeated shifting.
//! * Exponentiation is left-to-right square-and-multiply (public exponents only).

use core::cmp::Ordering;

/// Parses a big-endian hex string at compile time (curve constants written as in the
/// standards). Panics (a compile error in a `const`) on a bad digit or a value too long.
pub const fn limbs_from_be_hex<const N: usize>(s: &str) -> [u64; N] {
    let b = s.as_bytes();
    let mut out = [0u64; N];
    let mut i = 0;
    let mut nibble = 0;
    while i < b.len() {
        let c = b[b.len() - 1 - i];
        i += 1;
        let v = match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'f' => c - b'a' + 10,
            b'A'..=b'F' => c - b'A' + 10,
            b' ' | b'_' | b':' => continue,
            _ => panic!("bad hex digit"),
        };
        assert!(nibble < 16 * N, "constant too long");
        out[nibble / 16] |= (v as u64) << (4 * (nibble % 16));
        nibble += 1;
    }
    out
}

/// Big-endian bytes into limbs. `None` if the value does not fit in `N` limbs.
pub fn from_be_bytes<const N: usize>(bytes: &[u8]) -> Option<[u64; N]> {
    let mut out = [0u64; N];
    for (i, &byte) in bytes.iter().rev().enumerate() {
        if i / 8 >= N {
            if byte != 0 {
                return None;
            }
            continue;
        }
        out[i / 8] |= (byte as u64) << (8 * (i % 8));
    }
    Some(out)
}

/// The value as exactly `out.len()` big-endian bytes. `false` (and `out` unspecified) if it
/// does not fit.
pub fn to_be_bytes<const N: usize>(a: &[u64; N], out: &mut [u8]) -> bool {
    let n = out.len();
    for (i, o) in out.iter_mut().enumerate() {
        let k = n - 1 - i; // byte index from the least significant end
        *o = if k / 8 < N {
            (a[k / 8] >> (8 * (k % 8))) as u8
        } else {
            0
        };
    }
    // Every byte beyond the output must be zero.
    (n..8 * N).all(|k| (a[k / 8] >> (8 * (k % 8))) as u8 == 0)
}

/// Number of significant bits.
pub fn bits<const N: usize>(a: &[u64; N]) -> usize {
    for i in (0..N).rev() {
        if a[i] != 0 {
            return 64 * i + 64 - a[i].leading_zeros() as usize;
        }
    }
    0
}

pub fn is_zero<const N: usize>(a: &[u64; N]) -> bool {
    a.iter().all(|&x| x == 0)
}

pub fn cmp<const N: usize>(a: &[u64; N], b: &[u64; N]) -> Ordering {
    for i in (0..N).rev() {
        match a[i].cmp(&b[i]) {
            Ordering::Equal => {}
            o => return o,
        }
    }
    Ordering::Equal
}

/// `a -= b` over the first `len` limbs; returns the borrow out.
fn sub_in_place(a: &mut [u64], b: &[u64], len: usize) -> bool {
    let mut borrow = false;
    for i in 0..len {
        let (d1, b1) = a[i].overflowing_sub(b[i]);
        let (d2, b2) = d1.overflowing_sub(borrow as u64);
        a[i] = d2;
        borrow = b1 | b2;
    }
    borrow
}

/// `a += b` over the first `len` limbs; returns the carry out.
fn add_in_place(a: &mut [u64], b: &[u64], len: usize) -> bool {
    let mut carry = false;
    for i in 0..len {
        let (s1, c1) = a[i].overflowing_add(b[i]);
        let (s2, c2) = s1.overflowing_add(carry as u64);
        a[i] = s2;
        carry = c1 | c2;
    }
    carry
}

/// `r = 2r mod m` for `r < m` (`m` of `len` limbs).
fn double_mod<const N: usize>(r: &mut [u64; N], m: &[u64; N], len: usize) {
    let top = r[len - 1] >> 63;
    for i in (1..len).rev() {
        r[i] = (r[i] << 1) | (r[i - 1] >> 63);
    }
    r[0] <<= 1;
    // 2r < 2m: subtract once if the shifted-out bit is set or r >= m.
    if top == 1 || cmp(r, m) != Ordering::Less {
        sub_in_place(r, m, len);
    }
}

#[inline(always)]
fn mac(acc: u64, a: u64, b: u64, carry: u64) -> (u64, u64) {
    // acc + a*b + carry < 2^128: (2^64-1) + (2^64-1)^2 + (2^64-1) = 2^128 - 1.
    let t = acc as u128 + (a as u128) * (b as u128) + carry as u128;
    (t as u64, (t >> 64) as u64)
}

/// An odd modulus `m` of `len` limbs (top limb non-zero) with its Montgomery constants.
#[derive(Clone)]
pub struct Modulus<const N: usize> {
    m: [u64; N],
    len: usize,
    /// `-m^-1 mod 2^64`.
    m0inv: u64,
    /// `R^2 mod m`, `R = 2^(64·len)`.
    rr: [u64; N],
}

impl<const N: usize> Modulus<N> {
    /// `None` unless `m` is odd and greater than one.
    pub fn new(m: &[u64; N]) -> Option<Self> {
        let mut md = Self::zero();
        md.m = *m;
        md.init().then_some(md)
    }

    /// An unusable placeholder, to be filled in place with [`set_be_bytes`](Self::set_be_bytes)
    /// (RSA keys are built without moving 2 KiB values around on small stacks).
    pub const fn zero() -> Self {
        Modulus {
            m: [0; N],
            len: 0,
            m0inv: 0,
            rr: [0; N],
        }
    }

    /// Sets the modulus from big-endian bytes, in place. `false` (and `self` unusable) if
    /// it does not fit, is even or is not greater than one.
    pub fn set_be_bytes(&mut self, bytes: &[u8]) -> bool {
        self.m = [0; N];
        for (i, &byte) in bytes.iter().rev().enumerate() {
            if i / 8 >= N {
                if byte != 0 {
                    return false;
                }
                continue;
            }
            self.m[i / 8] |= (byte as u64) << (8 * (i % 8));
        }
        self.init()
    }

    /// Derives `len`, `m0inv` and `rr` from `self.m`.
    fn init(&mut self) -> bool {
        let m = &self.m;
        let nbits = bits(m);
        if m[0] & 1 == 0 || nbits < 2 {
            self.len = 0;
            return false;
        }
        let len = nbits.div_ceil(64);
        // Newton: x = m^-1 mod 2^k with k doubling each step (m odd: x = 1 is right mod 2).
        let mut x: u64 = 1;
        for _ in 0..6 {
            x = x.wrapping_mul(2u64.wrapping_sub(m[0].wrapping_mul(x)));
        }
        debug_assert_eq!(m[0].wrapping_mul(x), 1);
        self.len = len;
        self.m0inv = x.wrapping_neg();
        // 2^(nbits-1) < m; double up to 2^(128·len) mod m, in place.
        self.rr = [0; N];
        self.rr[(nbits - 1) / 64] = 1 << ((nbits - 1) % 64);
        for _ in (nbits - 1)..(128 * len) {
            double_mod(&mut self.rr, &self.m, len);
        }
        true
    }

    pub fn limbs(&self) -> &[u64; N] {
        &self.m
    }

    pub fn bits(&self) -> usize {
        bits(&self.m)
    }

    /// `a + b mod m` for `a, b < m`.
    pub fn add(&self, a: &[u64; N], b: &[u64; N]) -> [u64; N] {
        let mut r = *a;
        let carry = add_in_place(&mut r, b, self.len);
        if carry || cmp(&r, &self.m) != Ordering::Less {
            sub_in_place(&mut r, &self.m, self.len);
        }
        r
    }

    /// `a - b mod m` for `a, b < m`.
    pub fn sub(&self, a: &[u64; N], b: &[u64; N]) -> [u64; N] {
        let mut r = *a;
        if sub_in_place(&mut r, b, self.len) {
            add_in_place(&mut r, &self.m, self.len);
        }
        r
    }

    /// `a mod m` for any `a < 2m` (one conditional subtraction).
    pub fn reduce_once(&self, a: &[u64; N]) -> [u64; N] {
        let mut r = *a;
        if cmp(&r, &self.m) != Ordering::Less {
            sub_in_place(&mut r, &self.m, N);
        }
        r
    }

    /// Montgomery product `a·b·R^-1 mod m` for `a, b < m` (CIOS).
    pub fn mul(&self, a: &[u64; N], b: &[u64; N]) -> [u64; N] {
        let mut t = [0u64; N];
        self.mul_into(a, b, &mut t);
        t
    }

    /// [`mul`](Self::mul) into `t` (which cannot alias `a` or `b`: the borrow rules see to
    /// it), so large callers keep a fixed set of buffers on the stack.
    pub fn mul_into(&self, a: &[u64; N], b: &[u64; N], t: &mut [u64; N]) {
        let s = self.len;
        let m = &self.m;
        t.fill(0);
        // t[s] and t[s+1] of the textbook algorithm.
        let mut t_s: u64 = 0;
        for &bi in &b[..s] {
            let mut c = 0;
            for j in 0..s {
                (t[j], c) = mac(t[j], a[j], bi, c);
            }
            let (sum, carry) = t_s.overflowing_add(c);
            t_s = sum;
            let t_s1 = carry as u64;
            let q = t[0].wrapping_mul(self.m0inv);
            let (_, mut c) = mac(t[0], q, m[0], 0);
            for j in 1..s {
                (t[j - 1], c) = mac(t[j], q, m[j], c);
            }
            let (sum, carry) = t_s.overflowing_add(c);
            t[s - 1] = sum;
            t_s = t_s1 + carry as u64;
        }
        // t < 2m: one conditional subtraction.
        if t_s != 0 || cmp(t, m) != Ordering::Less {
            sub_in_place(t, m, s);
        }
    }

    /// `a·R mod m` for `a < m`, into `out`.
    pub fn to_mont_into(&self, a: &[u64; N], out: &mut [u64; N]) {
        self.mul_into(a, &self.rr, out);
    }

    /// `a·R mod m` for `a < m`.
    pub fn to_mont(&self, a: &[u64; N]) -> [u64; N] {
        self.mul(a, &self.rr)
    }

    /// `a·R^-1 mod m`: out of the Montgomery domain.
    pub fn leave_mont(&self, a: &[u64; N]) -> [u64; N] {
        let mut one = [0u64; N];
        one[0] = 1;
        self.mul(a, &one)
    }

    /// `R mod m`: one in the Montgomery domain.
    pub fn one_mont(&self) -> [u64; N] {
        let mut one = [0u64; N];
        one[0] = 1;
        self.to_mont(&one)
    }

    /// `base^exp` in the Montgomery domain (`base` and the result are Montgomery forms),
    /// with `exp` given as little-endian limbs. Variable time in `exp`: public exponents only.
    pub fn pow_vartime(&self, base: &[u64; N], exp: &[u64]) -> [u64; N] {
        let mut r = [0u64; N];
        let mut tmp = [0u64; N];
        self.pow_into(base, exp, &mut r, &mut tmp);
        r
    }

    /// [`pow_vartime`](Self::pow_vartime) into `r`, with `tmp` as scratch.
    pub fn pow_into(&self, base: &[u64; N], exp: &[u64], r: &mut [u64; N], tmp: &mut [u64; N]) {
        let Some(top) = (0..64 * exp.len())
            .rev()
            .find(|&i| (exp[i / 64] >> (i % 64)) & 1 == 1)
        else {
            *r = self.one_mont();
            return;
        };
        *r = *base;
        for i in (0..top).rev() {
            self.mul_into(r, r, tmp);
            if (exp[i / 64] >> (i % 64)) & 1 == 1 {
                self.mul_into(tmp, base, r);
            } else {
                core::mem::swap(r, tmp);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_constants() {
        let x: [u64; 2] = limbs_from_be_hex("0102030405060708_090a0b0c0d0e0f10");
        assert_eq!(x, [0x090a0b0c0d0e0f10, 0x0102030405060708]);
        let y: [u64; 1] = limbs_from_be_hex("ff");
        assert_eq!(y, [0xff]);
    }

    #[test]
    fn bytes_roundtrip() {
        let b = [1u8, 2, 3, 4, 5, 6, 7, 8, 9];
        let x: [u64; 2] = from_be_bytes(&b).unwrap();
        assert_eq!(x, [0x0203040506070809, 0x01]);
        let mut out = [0u8; 9];
        assert!(to_be_bytes(&x, &mut out));
        assert_eq!(out, b);
        let mut short = [0u8; 8];
        assert!(!to_be_bytes(&x, &mut short));
        assert!(from_be_bytes::<1>(&b).is_none());
        // Leading zero bytes beyond the capacity are fine.
        assert_eq!(
            from_be_bytes::<1>(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 7]),
            Some([7])
        );
    }

    #[test]
    fn small_modulus() {
        let m = Modulus::<2>::new(&[97, 0]).unwrap();
        let a = m.to_mont(&[5, 0]);
        let b = m.to_mont(&[30, 0]);
        assert_eq!(m.leave_mont(&m.mul(&a, &b)), [150 % 97, 0]);
        // 5^96 = 1 mod 97 (Fermat).
        assert_eq!(m.leave_mont(&m.pow_vartime(&a, &[96])), [1, 0]);
        assert_eq!(m.add(&[96, 0], &[5, 0]), [4, 0]);
        assert_eq!(m.sub(&[3, 0], &[5, 0]), [95, 0]);
        assert!(Modulus::<2>::new(&[96, 0]).is_none());
        assert!(Modulus::<2>::new(&[1, 0]).is_none());
    }
}
