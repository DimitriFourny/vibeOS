//! GHASH (NIST SP 800-38D section 6.4), the universal hash of GCM, in constant time.
//!
//! Construction: BearSSL's `ghash_ctmul64` (Thomas Pornin; `src/hash/ghash_ctmul64.c`),
//! translated line by line. A carry-less 64x64 multiplication is done with ordinary integer
//! multiplications whose operands have "holes": each operand is split into four masks keeping
//! every fourth bit, so the carries of the 16 partial products land in the holes and are
//! masked away (`bmul64`). The 128x128 product uses Karatsuba (three multiplications for the
//! low halves, three for the bit-reversed operands, which give the high halves), then the
//! reduction modulo x^128 + x^7 + x^2 + x + 1 in GCM's reflected bit order is shifts and XORs.
//!
//! Constant time: no table, no branch on data; the only data-dependent instructions are the
//! 64-bit multiplications. On aarch64, `MUL`/`MADD` (and `UMULH`, unused here) are on Arm's
//! list of data-independent-timing instructions (FEAT_DIT, which vibeOS enables where it
//! exists), and Apple and Cortex cores have no early-terminating multiplier. The release
//! aarch64 code of `Ghash::update` was inspected: its only conditional branches are the loop
//! over 16-byte blocks and the partial-block length (public), and it does no loads at
//! computed indices.
//!
//! With caller-asserted `PMULL` support (`Features::arm_aes_pmull`) the six 64x64 products
//! become three `PMULL` (Karatsuba) and the shifts/reduction below are shared. `PMULL` has
//! data-independent timing. The hardware code needs NEON as a target feature (not enabled
//! on the kernel's soft-float target).
//!
//! Only GCM uses it, hence crate-private.

use crate::zeroize::Zeroize;

/// BearSSL `bmul64`: the low 64 bits of the carry-less product of `x` and `y`.
#[inline(always)]
fn bmul64(x: u64, y: u64) -> u64 {
    const M0: u64 = 0x1111_1111_1111_1111;
    const M1: u64 = 0x2222_2222_2222_2222;
    const M2: u64 = 0x4444_4444_4444_4444;
    const M3: u64 = 0x8888_8888_8888_8888;
    let (x0, x1, x2, x3) = (x & M0, x & M1, x & M2, x & M3);
    let (y0, y1, y2, y3) = (y & M0, y & M1, y & M2, y & M3);
    let m = u64::wrapping_mul;
    let z0 = m(x0, y0) ^ m(x1, y3) ^ m(x2, y2) ^ m(x3, y1);
    let z1 = m(x0, y1) ^ m(x1, y0) ^ m(x2, y3) ^ m(x3, y2);
    let z2 = m(x0, y2) ^ m(x1, y1) ^ m(x2, y0) ^ m(x3, y3);
    let z3 = m(x0, y3) ^ m(x1, y2) ^ m(x2, y1) ^ m(x3, y0);
    (z0 & M0) | (z1 & M1) | (z2 & M2) | (z3 & M3)
}

#[inline(always)]
fn rev64(x: u64) -> u64 {
    x.reverse_bits()
}

/// A GHASH key `H` with the values the multiplication reuses. It is never copied: each
/// message gets its own [`GhashState`] (the running `Y`), and the key is only read.
pub(crate) struct Ghash {
    h0: u64,
    h1: u64,
    h2: u64,
    h0r: u64,
    h1r: u64,
    h2r: u64,
    /// 1 to multiply with `PMULL` (a `u64` keeps the type free of padding bytes).
    hw: u64,
}

/// The running `Y` of one message, as BearSSL keeps it: `y1` = first 8 bytes (big-endian),
/// `y0` = last 8. Erased when dropped.
#[derive(Default)]
pub(crate) struct GhashState {
    y0: u64,
    y1: u64,
}

impl Ghash {
    /// All zero: a placeholder until [`set_h`](Self::set_h).
    pub(crate) const fn zeroed() -> Ghash {
        Ghash {
            h0: 0,
            h1: 0,
            h2: 0,
            h0r: 0,
            h1r: 0,
            h2r: 0,
            hw: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn new(h: &[u8; 16], pmull: bool) -> Ghash {
        let mut g = Ghash::zeroed();
        g.set_h(h, pmull);
        g
    }

    /// Keys `self` with `H`, in place. `pmull` selects the hardware multiplication; only
    /// `Features::pmull` may pass `true`.
    pub(crate) fn set_h(&mut self, h: &[u8; 16], pmull: bool) {
        self.hw = u64::from(pmull);
        let mut hb = [0u8; 8];
        hb.copy_from_slice(&h[..8]);
        self.h1 = u64::from_be_bytes(hb);
        hb.copy_from_slice(&h[8..]);
        self.h0 = u64::from_be_bytes(hb);
        hb.zeroize();
        self.h2 = self.h0 ^ self.h1;
        self.h0r = rev64(self.h0);
        self.h1r = rev64(self.h1);
        self.h2r = self.h0r ^ self.h1r;
    }

    /// `Y = (Y ^ X) * H` for each 16-byte block `X` of `data`; a final partial block is padded
    /// with zeros (GCM's padding of the AAD and the ciphertext).
    pub(crate) fn update(&self, y: &mut GhashState, data: &[u8]) {
        let (blocks, rest) = data.as_chunks::<16>();
        for b in blocks {
            self.block(y, b);
        }
        if !rest.is_empty() {
            let mut tmp = [0u8; 16];
            tmp[..rest.len()].copy_from_slice(rest);
            self.block(y, &tmp);
            tmp.zeroize();
        }
    }

    #[inline(always)]
    fn block(&self, y: &mut GhashState, src: &[u8; 16]) {
        let y1 = y.y1 ^ u64::from_be_bytes(src[..8].try_into().unwrap());
        let y0 = y.y0 ^ u64::from_be_bytes(src[8..].try_into().unwrap());
        #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
        if self.hw != 0 {
            // SAFETY: `hw` is set only from `Features::pmull`, whose constructor makes the
            // caller assert AES/PMULL and NEON.
            let [v0, v1, v2, v3] = unsafe { arm::product(y0, y1, self.h0, self.h1, self.h2) };
            fold(y, v0, v1, v2, v3);
            return;
        }
        #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
        let _ = self.hw;
        let y0r = rev64(y0);
        let y1r = rev64(y1);
        let y2 = y0 ^ y1;
        let y2r = y0r ^ y1r;

        let z0 = bmul64(y0, self.h0);
        let z1 = bmul64(y1, self.h1);
        let mut z2 = bmul64(y2, self.h2);
        let mut z0h = bmul64(y0r, self.h0r);
        let mut z1h = bmul64(y1r, self.h1r);
        let mut z2h = bmul64(y2r, self.h2r);
        z2 ^= z0 ^ z1;
        z2h ^= z0h ^ z1h;
        z0h = rev64(z0h) >> 1;
        z1h = rev64(z1h) >> 1;
        z2h = rev64(z2h) >> 1;

        fold(y, z0, z0h ^ z2, z1 ^ z2h, z1h);
    }
}

/// Shifts the 256-bit product `v3:v2:v1:v0` left by one bit (GCM's reflected order) and
/// reduces it modulo x^128 + x^7 + x^2 + x + 1 into `y`. Shifts and XORs only.
#[inline(always)]
fn fold(y: &mut GhashState, mut v0: u64, mut v1: u64, mut v2: u64, mut v3: u64) {
    v3 = (v3 << 1) | (v2 >> 63);
    v2 = (v2 << 1) | (v1 >> 63);
    v1 = (v1 << 1) | (v0 >> 63);
    v0 <<= 1;

    v2 ^= v0 ^ (v0 >> 1) ^ (v0 >> 2) ^ (v0 >> 7);
    v1 ^= (v0 << 63) ^ (v0 << 62) ^ (v0 << 57);
    v3 ^= v1 ^ (v1 >> 1) ^ (v1 >> 2) ^ (v1 >> 7);
    v2 ^= (v1 << 63) ^ (v1 << 62) ^ (v1 << 57);

    y.y0 = v2;
    y.y1 = v3;
}

/// The 256-bit product of the two 128-bit operands with three `PMULL` (Karatsuba), as the
/// four words `fold` takes (the software path computes the same words).
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
mod arm {
    use core::arch::aarch64::vmull_p64;

    /// # Safety
    /// AES/PMULL and NEON must be supported.
    #[target_feature(enable = "aes")]
    pub(super) unsafe fn product(y0: u64, y1: u64, h0: u64, h1: u64, h2: u64) -> [u64; 4] {
        // Register-only instructions, safe to call here: this function enables their feature.
        let p0 = vmull_p64(y0, h0);
        let p1 = vmull_p64(y1, h1);
        let pm = vmull_p64(y0 ^ y1, h2) ^ p0 ^ p1;
        [
            p0 as u64,
            (p0 >> 64) as u64 ^ pm as u64,
            p1 as u64 ^ (pm >> 64) as u64,
            (p1 >> 64) as u64,
        ]
    }
}

impl GhashState {
    /// `Y` as 16 bytes; the state is erased when `self` drops.
    pub(crate) fn finalize(self) -> [u8; 16] {
        let mut out = [0u8; 16];
        out[..8].copy_from_slice(&self.y1.to_be_bytes());
        out[8..].copy_from_slice(&self.y0.to_be_bytes());
        out
    }
}

impl Drop for Ghash {
    fn drop(&mut self) {
        self.h0.zeroize();
        self.h1.zeroize();
        self.h2.zeroize();
        self.h0r.zeroize();
        self.h1r.zeroize();
        self.h2r.zeroize();
        self.hw = 0;
    }
}

impl Drop for GhashState {
    fn drop(&mut self) {
        self.y0.zeroize();
        self.y1.zeroize();
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    /// NIST SP 800-38D Algorithm 1, bit by bit: slow, obviously the specification.
    fn gf_mul_reference(x: u128, y: u128) -> u128 {
        const R: u128 = 0xe1 << 120;
        let mut z = 0u128;
        let mut v = y;
        for i in 0..128 {
            if (x >> (127 - i)) & 1 == 1 {
                z ^= v;
            }
            v = if v & 1 == 1 { (v >> 1) ^ R } else { v >> 1 };
        }
        z
    }

    /// The multiplication back-ends this host can run: software, plus `PMULL` where the CPU
    /// has it (only aarch64 builds with NEON compile the hardware path).
    fn pmull_paths() -> std::vec::Vec<bool> {
        #[allow(unused_mut)] // pushed to only on aarch64
        let mut v = std::vec![false];
        #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
        if std::arch::is_aarch64_feature_detected!("pmull") {
            v.push(true);
        }
        v
    }

    fn rng(s: &mut u64) -> u64 {
        *s = s.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = *s;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }

    #[test]
    fn bmul64_is_carryless() {
        let mut s = 1;
        for _ in 0..2000 {
            let (x, y) = (rng(&mut s), rng(&mut s));
            let mut want = 0u64;
            for i in 0..64 {
                if (y >> i) & 1 == 1 {
                    want ^= x << i;
                }
            }
            assert_eq!(bmul64(x, y), want);
        }
        assert_eq!(bmul64(u64::MAX, u64::MAX), 0x5555_5555_5555_5555);
    }

    /// GHASH over random multi-block messages equals the specification's iteration.
    #[test]
    fn matches_the_specification() {
        let mut s = 7;
        let edge = [0u128, 1, 1 << 127, u128::MAX, 0xe1 << 120];
        for case in 0..600 {
            let h = if case < edge.len() * edge.len() {
                edge[case % edge.len()]
            } else {
                ((rng(&mut s) as u128) << 64) | rng(&mut s) as u128
            };
            let n = (rng(&mut s) % 70) as usize;
            let mut data = std::vec![0u8; n];
            for b in data.iter_mut() {
                *b = rng(&mut s) as u8;
            }
            if case < edge.len() * edge.len() {
                let x = edge[case / edge.len()].to_be_bytes();
                data = x.to_vec();
            }
            let gots: std::vec::Vec<u128> = pmull_paths()
                .into_iter()
                .map(|pmull| {
                    let g = Ghash::new(&h.to_be_bytes(), pmull);
                    let mut st = GhashState::default();
                    g.update(&mut st, &data);
                    u128::from_be_bytes(st.finalize())
                })
                .collect();
            let mut y = 0u128;
            for c in data.chunks(16) {
                let mut b = [0u8; 16];
                b[..c.len()].copy_from_slice(c);
                y = gf_mul_reference(y ^ u128::from_be_bytes(b), h);
            }
            for got in gots {
                assert_eq!(got, y, "case {case} len {n}");
            }
        }
    }

    /// The per-message accumulator (it depends on `H` and the data) and the key are erased
    /// when dropped.
    #[test]
    fn states_are_erased_on_drop() {
        fn bytes_after_drop<T>(v: T) -> std::vec::Vec<u8> {
            let mut slot = core::mem::MaybeUninit::new(v);
            let p = slot.as_mut_ptr();
            // SAFETY: `slot` holds an initialized `T`, dropped exactly once here and never
            // used as a `T` again (MaybeUninit does not drop its contents).
            unsafe { core::ptr::drop_in_place(p) };
            let base = p as *const u8;
            // SAFETY: the storage is still owned by `slot`; both types are plain `u64`
            // fields (no padding), so every byte is initialized. Volatile: the memory belongs
            // to a dropped value.
            (0..core::mem::size_of::<T>())
                .map(|i| unsafe { core::ptr::read_volatile(base.add(i)) })
                .collect()
        }
        let mut h = [0u8; 16];
        for (i, b) in h.iter_mut().enumerate() {
            *b = 0x11u8.wrapping_mul(i as u8 + 1);
        }
        let g = Ghash::new(&h, false);
        assert!(g.h2 != 0 && g.h2r != 0);
        let mut y = GhashState::default();
        g.update(&mut y, b"some data to hash, more than one block long");
        assert!(y.y0 != 0 || y.y1 != 0);
        assert!(bytes_after_drop(y).iter().all(|&b| b == 0));
        assert!(bytes_after_drop(g).iter().all(|&b| b == 0));
    }
}
