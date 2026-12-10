//! SHA-256 (FIPS 180-4, section 6.2).
//!
//! Straight from the standard: 64-byte blocks, a 16-word rolling message schedule, the
//! standard padding (`0x80`, zeros, 64-bit big-endian bit length). Data-independent control
//! flow and no tables indexed by data, so it is constant time in the message contents.
//! ARMv8 SHA2 acceleration is opt-in through caller-verified [`Features`]. Unknown CPU
//! capabilities use the software path; this module performs no hardware discovery.

use super::{Hash, absorb};
use crate::zeroize::Zeroize;

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

const IV: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

/// Caller-supplied CPU capabilities. The default uses software on every architecture.
/// Keep this value in platform configuration and pass it to each new hash state.
#[derive(Clone, Copy, Default)]
pub struct Features {
    sha2: bool,
}

impl Features {
    /// Select the portable software implementation explicitly.
    pub const SOFTWARE: Self = Self { sha2: false };

    /// Assert that ARMv8 SHA2 and NEON instructions are available.
    ///
    /// # Safety
    /// The caller must establish that SHA2 and NEON are supported and enabled wherever
    /// this value or a hash constructed with it can execute, including after migration.
    /// Kernel callers must also arrange SIMD register ownership and preservation.
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    pub const unsafe fn arm_sha2() -> Self {
        Self { sha2: true }
    }
}

#[derive(Clone)]
pub struct Sha256 {
    features: Features,
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    /// Bytes hashed so far (the bit length is this times 8, modulo 2^64 as the standard says).
    total: u64,
}

impl Sha256 {
    pub const OUTPUT_LEN: usize = 32;
    pub const BLOCK_LEN: usize = 64;

    /// Start a hash with capabilities established by the caller; no syscalls are made.
    pub fn with_features(features: Features) -> Self {
        Self {
            features,
            state: IV,
            buf: [0; 64],
            buf_len: 0,
            total: 0,
        }
    }
}

fn compress(features: Features, state: &mut [u32; 8], block: &[u8; 64]) {
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    if features.sha2 {
        // SAFETY: Features::arm_sha2 requires SHA2/NEON on every executing CPU.
        unsafe { compress_arm(state, block) };
        return;
    }
    // Read the flag on all architectures without compiling any ARM code elsewhere.
    let _ = features.sha2;
    compress_soft(state, block);
}

fn compress_soft(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 16];
    for (i, c) in block.as_chunks::<4>().0.iter().enumerate() {
        w[i] = u32::from_be_bytes(*c);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for (t, k) in K.iter().enumerate() {
        let wt = if t < 16 {
            w[t]
        } else {
            // W[t] = σ1(W[t-2]) + W[t-7] + σ0(W[t-15]) + W[t-16], kept in a 16-word ring.
            let w15 = w[(t + 1) & 15];
            let w2 = w[(t + 14) & 15];
            let s0 = w15.rotate_right(7) ^ w15.rotate_right(18) ^ (w15 >> 3);
            let s1 = w2.rotate_right(17) ^ w2.rotate_right(19) ^ (w2 >> 10);
            let v = s1
                .wrapping_add(w[(t + 9) & 15])
                .wrapping_add(s0)
                .wrapping_add(w[t & 15]);
            w[t & 15] = v;
            v
        };
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ (!e & g);
        let t1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(*k)
            .wrapping_add(wt);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let t2 = s0.wrapping_add(maj);
        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }
    for (s, v) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
        *s = s.wrapping_add(v);
    }
    w.zeroize();
}

impl Hash for Sha256 {
    type Output = [u8; 32];
    type Block = [u8; 64];
    const OUTPUT_LEN: usize = 32;
    const BLOCK_LEN: usize = 64;

    fn new() -> Self {
        Self::with_features(Features::SOFTWARE)
    }

    fn update(&mut self, data: &[u8]) {
        self.total = self.total.wrapping_add(data.len() as u64);
        let features = self.features;
        let state = &mut self.state;
        self.buf_len = absorb(&mut self.buf, self.buf_len, data, |b| {
            compress(features, state, b)
        });
    }

    fn finalize(mut self) -> [u8; 32] {
        let bits = self.total.wrapping_mul(8);
        let mut pad = [0u8; 72];
        pad[0] = 0x80;
        // Pad so that the length lands in the last 8 bytes of a block.
        let zeros = (55usize.wrapping_sub(self.buf_len)) & 63;
        pad[1 + zeros..9 + zeros].copy_from_slice(&bits.to_be_bytes());
        let total = self.total;
        self.update(&pad[..9 + zeros]);
        self.total = total;
        debug_assert_eq!(self.buf_len, 0);
        let mut out = [0u8; 32];
        for (o, s) in out.as_chunks_mut::<4>().0.iter_mut().zip(self.state) {
            o.copy_from_slice(&s.to_be_bytes());
        }
        out
    }
}

impl Drop for Sha256 {
    fn drop(&mut self) {
        self.state.zeroize();
        self.buf.zeroize();
    }
}

/// Four rounds per SHA2 instruction pair, with a four-vector rolling schedule.
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "sha2")]
unsafe fn compress_arm(state: &mut [u32; 8], block: &[u8; 64]) {
    use core::arch::aarch64::*;

    // SAFETY: All loads/stores cover initialized arrays of the indicated lane count;
    // unaligned accesses are supported. The caller guarantees SHA2 and NEON support.
    unsafe {
        let mut words = [0u32; 16];
        for (word, bytes) in words.iter_mut().zip(block.as_chunks::<4>().0) {
            *word = u32::from_be_bytes(*bytes);
        }
        let mut w = [
            vld1q_u32(words.as_ptr()),
            vld1q_u32(words.as_ptr().add(4)),
            vld1q_u32(words.as_ptr().add(8)),
            vld1q_u32(words.as_ptr().add(12)),
        ];
        let initial_abcd = vld1q_u32(state.as_ptr());
        let initial_efgh = vld1q_u32(state.as_ptr().add(4));
        let mut abcd = initial_abcd;
        let mut efgh = initial_efgh;
        for round in 0..16 {
            let i = round & 3;
            let wk = vaddq_u32(w[i], vld1q_u32(K.as_ptr().add(4 * round)));
            // H2 consumes ABCD from before H, not the newly updated first half.
            let previous_abcd = abcd;
            abcd = vsha256hq_u32(abcd, efgh, wk);
            efgh = vsha256h2q_u32(efgh, previous_abcd, wk);
            if round < 12 {
                w[i] = vsha256su1q_u32(
                    vsha256su0q_u32(w[i], w[(i + 1) & 3]),
                    w[(i + 2) & 3],
                    w[(i + 3) & 3],
                );
            }
        }
        vst1q_u32(state.as_mut_ptr(), vaddq_u32(abcd, initial_abcd));
        vst1q_u32(state.as_mut_ptr().add(4), vaddq_u32(efgh, initial_efgh));
        words.zeroize();
        // Volatile erasure also covers the message schedule's addressable SIMD storage.
        for vector in &mut w {
            core::ptr::write_volatile(vector, vdupq_n_u32(0));
        }
    }
}
