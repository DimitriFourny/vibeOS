//! Poly1305 one-time authenticator (Bernstein; RFC 8439 section 2.5).
//!
//! Construction: the 64-bit "donna" representation — the accumulator `h` and the clamped key
//! `r` in three unsaturated limbs of 44, 44 and 42 bits (radix 2^44), products accumulated in
//! `u128`, reduction by `2^130 = 5 (mod p)`, `p = 2^130 - 5`. All arithmetic is branch-free
//! and independent of the data; the final comparison with `p` is a masked select. The limb
//! bounds every step relies on are written next to it.
//!
//! The key must never be reused: one key per message (the AEADs derive it from ChaCha20
//! block 0).

use crate::ct::{self, Choice, CtSelect};
use crate::error::{Error, Result};
use crate::zeroize::Zeroize;

const M44: u64 = (1 << 44) - 1;
const M42: u64 = (1 << 42) - 1;

pub const KEY_LEN: usize = 32;
pub const TAG_LEN: usize = 16;

pub struct Poly1305 {
    /// Clamped `r`: r0, r1 < 2^44, r2 < 2^36 (clamping clears the top 4 bits).
    r: [u64; 3],
    /// `20 * r1`, `20 * r2`: a product landing at 2^132 is 2^2 * 2^130 = 4 * 5 = 20 (mod p).
    s: [u64; 2],
    /// The accumulator; between blocks h0 < 2^44, h1 < 2^44 + 2^7, h2 < 2^42.
    h: [u64; 3],
    /// The second key half, added at the end.
    pad: [u8; 16],
    buf: [u8; 16],
    buf_len: usize,
}

impl Poly1305 {
    pub fn new(key: &[u8; 32]) -> Self {
        let t0 = u64::from_le_bytes(key[0..8].try_into().unwrap()) & 0x0ffffffc0fffffff;
        let t1 = u64::from_le_bytes(key[8..16].try_into().unwrap()) & 0x0ffffffc0ffffffc;
        let r0 = t0 & M44;
        let r1 = ((t0 >> 44) | (t1 << 20)) & M44;
        let r2 = t1 >> 24; // < 2^36: bits 124..127 of r were cleared
        let mut pad = [0u8; 16];
        pad.copy_from_slice(&key[16..]);
        Poly1305 {
            r: [r0, r1, r2],
            s: [r1 * 20, r2 * 20],
            h: [0; 3],
            pad,
            buf: [0; 16],
            buf_len: 0,
        }
    }

    /// `h = (h + m) * r mod p` (partially reduced) for one 16-byte block; `hibit` is 2^128
    /// for full blocks and 0 for the padded final block (which carries its own `0x01`).
    fn block(&mut self, m: &[u8; 16], hibit: u64) {
        let [r0, r1, r2] = self.r;
        let [s1, s2] = self.s;
        let [mut h0, mut h1, mut h2] = self.h;
        let t0 = u64::from_le_bytes(m[0..8].try_into().unwrap());
        let t1 = u64::from_le_bytes(m[8..16].try_into().unwrap());
        // After adding: h0, h1 < 2^45 and h2 < 2^43 (m's limbs are < 2^44, 2^44, 2^41).
        h0 += t0 & M44;
        h1 += ((t0 >> 44) | (t1 << 20)) & M44;
        h2 += (t1 >> 24) | hibit;

        let m = |a: u64, b: u64| a as u128 * b as u128;
        // s1 < 2^48.4, s2 < 2^40.4:
        // d0 < 2^89 + 2^85.4 + 2^91.4 < 2^92, d1 < 2^90.1, d2 < 2^89.4 — far below 2^128.
        let d0 = m(h0, r0) + m(h1, s2) + m(h2, s1);
        let mut d1 = m(h0, r1) + m(h1, r0) + m(h2, s2);
        let mut d2 = m(h0, r2) + m(h1, r1) + m(h2, r0);

        // Carry chain: each carry out is < 2^48, so the u64 casts are exact.
        let c = (d0 >> 44) as u64;
        h0 = d0 as u64 & M44;
        d1 += c as u128;
        let c = (d1 >> 44) as u64;
        h1 = d1 as u64 & M44;
        d2 += c as u128;
        let c = (d2 >> 42) as u64; // < 2^47.5: the part at 2^130, worth 5
        h2 = d2 as u64 & M42;
        h0 += c * 5; // < 2^44 + 2^50
        let c = h0 >> 44; // < 2^7
        h0 &= M44;
        h1 += c; // < 2^44 + 2^7 (the bound kept between blocks, rounded up)
        self.h = [h0, h1, h2];
    }

    pub fn update(&mut self, mut data: &[u8]) {
        if self.buf_len > 0 {
            let take = (16 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len < 16 {
                return;
            }
            let b = self.buf;
            self.block(&b, 1 << 40);
            self.buf_len = 0;
        }
        let mut blocks = data.chunks_exact(16);
        for b in &mut blocks {
            self.block(b.try_into().unwrap(), 1 << 40);
        }
        let rest = blocks.remainder();
        self.buf[..rest.len()].copy_from_slice(rest);
        self.buf_len = rest.len();
    }

    /// Absorbs zero bytes up to the next 16-byte boundary (RFC 8439's AEAD padding).
    pub fn pad16(&mut self) {
        if self.buf_len > 0 {
            let zeros = [0u8; 16];
            self.update(&zeros[..16 - self.buf_len]);
        }
    }

    pub fn finalize(mut self) -> [u8; 16] {
        if self.buf_len > 0 {
            let mut b = [0u8; 16];
            b[..self.buf_len].copy_from_slice(&self.buf[..self.buf_len]);
            b[self.buf_len] = 1;
            self.block(&b, 0);
        }
        let [mut h0, mut h1, mut h2] = self.h;
        // One carry pass: h0 < 2^44, h1 <= 2^44, h2 < 2^42, so h < 2^130 + 2^88 < 2p.
        let c = h1 >> 44;
        h1 &= M44;
        h2 += c;
        let c = h2 >> 42;
        h2 &= M42;
        h0 += c * 5;
        let c = h0 >> 44;
        h0 &= M44;
        h1 += c;
        // g = h + 5 - 2^130 = h - p, computed exactly in limbs (g2 as a signed word). Since
        // h < 2p, the canonical value is g when g >= 0 (h >= p) and h otherwise. This holds
        // for any limb values that represent h, canonical or not.
        let mut g0 = h0 + 5;
        let c = g0 >> 44;
        g0 &= M44;
        let mut g1 = h1 + c;
        let c = g1 >> 44;
        g1 &= M44;
        let g2 = h2.wrapping_add(c).wrapping_sub(1 << 42);
        let h_ge_p = Choice::from_bit(((g2 >> 63) ^ 1) as u8);
        let r0 = u64::ct_select(h_ge_p, &g0, &h0);
        let r1 = u64::ct_select(h_ge_p, &g1, &h1);
        let r2 = u64::ct_select(h_ge_p, &g2, &h2);
        // tag = (h mod p + s) mod 2^128.
        let v = (r0 as u128)
            .wrapping_add((r1 as u128) << 44)
            .wrapping_add((r2 as u128) << 88);
        let tag = v.wrapping_add(u128::from_le_bytes(self.pad));
        tag.to_le_bytes()
    }

    /// Checks `tag` in constant time.
    pub fn verify(self, tag: &[u8; 16]) -> Result<()> {
        let mine = self.finalize();
        if ct::eq_bytes(&mine, tag).into_bool() {
            Ok(())
        } else {
            Err(Error::AuthenticationFailed)
        }
    }

    /// One-shot tag.
    pub fn mac(key: &[u8; 32], data: &[u8]) -> [u8; 16] {
        let mut p = Poly1305::new(key);
        p.update(data);
        p.finalize()
    }
}

impl Drop for Poly1305 {
    fn drop(&mut self) {
        self.r.zeroize();
        self.s.zeroize();
        self.h.zeroize();
        self.pad.zeroize();
        self.buf.zeroize();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `((h mod p) + s) mod 2^128` for `h = h0 + h1·2^44 + h2·2^88 < 2^132`, computed exactly
    /// as (bits 128.., bits 0..128) without the limb code under test.
    fn expected(h: [u64; 3], s: u128) -> [u8; 16] {
        let mut lo = h[0] as u128;
        let mut hi = 0u128;
        let (v, c) = lo.overflowing_add((h[1] as u128) << 44);
        lo = v;
        hi += c as u128;
        let (v, c) = lo.overflowing_add(((h[2] & ((1 << 40) - 1)) as u128) << 88);
        lo = v;
        hi += c as u128 + (h[2] >> 40) as u128;
        // p = 3·2^128 + (2^128 - 5); h < 2p here, so at most one subtraction.
        let (p_hi, p_lo) = (3u128, u128::MAX - 4);
        if (hi, lo) >= (p_hi, p_lo) {
            let (v, b) = lo.overflowing_sub(p_lo);
            lo = v;
            hi = hi - p_hi - b as u128;
        }
        assert!(hi < 4);
        lo.wrapping_add(s).to_le_bytes()
    }

    /// The final reduction from every edge-case accumulator allowed by the invariant kept
    /// between blocks (h0 < 2^44, h1 < 2^44 + 2^7, h2 < 2^42). Some of these states (h1 at or
    /// above 2^44 together with h2 = 2^42 - 1 and h0 near 2^44) are not reachable with the
    /// simple keys a test message can steer, so they are set directly.
    #[test]
    fn final_reduction_edge_states() {
        let h0s = [0, 1, 4, 5, (1 << 44) - 6, (1 << 44) - 5, (1 << 44) - 1];
        let h1s = [0, 1, (1 << 44) - 1, 1 << 44, (1 << 44) + 1, (1 << 44) + 127];
        let h2s = [0, 1, (1 << 42) - 2, (1 << 42) - 1];
        let pads = [0u128, 1, u128::MAX, 5, u128::MAX - 4];
        let mut n = 0;
        for h0 in h0s {
            for h1 in h1s {
                for h2 in h2s {
                    for s in pads {
                        let mut p = Poly1305::new(&[0; 32]);
                        p.h = [h0, h1, h2];
                        p.pad = s.to_le_bytes();
                        assert_eq!(
                            p.finalize(),
                            expected([h0, h1, h2], s),
                            "{h0} {h1} {h2} {s}"
                        );
                        n += 1;
                    }
                }
            }
        }
        assert_eq!(n, 7 * 6 * 4 * 5);
    }
}
