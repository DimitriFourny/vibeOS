//! SHA-1 (FIPS 180-4, section 6.1).
//!
//! Straight from the standard: 64-byte blocks, a 16-word rolling message schedule, the
//! standard padding (`0x80`, zeros, 64-bit big-endian bit length). Data-independent control
//! flow and no tables indexed by data, so it is constant time in the message contents.
//!
//! **Legacy only.** SHA-1 exists here for protocols that are pinned to it by the wire format
//! (WPA2's PBKDF2-HMAC-SHA1 pass-phrase mapping and 802.11 PRF, PBKDF2-SHA1 of RFC 8018):
//! it must never be used for signatures or certificates. TLS refuses SHA-1 (and stays that
//! way: nothing in `libs/tls` registers this hash); new protocols use SHA-256 or stronger.

use super::{Hash, absorb};
use crate::zeroize::Zeroize;

const IV: [u32; 5] = [
    0x6745_2301,
    0xefcd_ab89,
    0x98ba_dcfe,
    0x1032_5476,
    0xc3d2_e1f0,
];

const K: [u32; 4] = [0x5a82_7999, 0x6ed9_eba1, 0x8f1b_bcdc, 0xca62_c1d6];

#[derive(Clone)]
pub struct Sha1 {
    state: [u32; 5],
    buf: [u8; 64],
    buf_len: usize,
    /// Bytes hashed so far (the bit length is this times 8, modulo 2^64 as the standard says).
    total: u64,
}

impl Sha1 {
    pub const OUTPUT_LEN: usize = 20;
    pub const BLOCK_LEN: usize = 64;
}

fn compress(state: &mut [u32; 5], block: &[u8; 64]) {
    let mut w = [0u32; 16];
    for (i, c) in block.as_chunks::<4>().0.iter().enumerate() {
        w[i] = u32::from_be_bytes(*c);
    }
    let [mut a, mut b, mut c, mut d, mut e] = *state;
    for t in 0..80 {
        let wt = if t < 16 {
            w[t]
        } else {
            // W[t] = rot1(W[t-3] ^ W[t-8] ^ W[t-14] ^ W[t-16]), kept in a 16-word ring.
            let f = w[(t + 13) & 15] ^ w[(t + 8) & 15] ^ w[(t + 2) & 15] ^ w[t & 15];
            let v = f.rotate_left(1);
            w[t & 15] = v;
            v
        };
        let k = K[t / 20];
        let f = match t / 20 {
            0 => (b & c) | (!b & d),
            1 | 3 => b ^ c ^ d,
            _ => (b & c) | (b & d) | (c & d),
        };
        let tmp = a
            .rotate_left(5)
            .wrapping_add(f)
            .wrapping_add(e)
            .wrapping_add(k)
            .wrapping_add(wt);
        e = d;
        d = c;
        c = b.rotate_left(30);
        b = a;
        a = tmp;
    }
    for (s, v) in state.iter_mut().zip([a, b, c, d, e]) {
        *s = s.wrapping_add(v);
    }
    w.zeroize();
}

impl Hash for Sha1 {
    type Output = [u8; 20];
    type Block = [u8; 64];
    const OUTPUT_LEN: usize = 20;
    const BLOCK_LEN: usize = 64;

    fn new() -> Self {
        Sha1 {
            state: IV,
            buf: [0; 64],
            buf_len: 0,
            total: 0,
        }
    }

    fn update(&mut self, data: &[u8]) {
        self.total = self.total.wrapping_add(data.len() as u64);
        let state = &mut self.state;
        self.buf_len = absorb(&mut self.buf, self.buf_len, data, |b| compress(state, b));
    }

    fn finalize(mut self) -> [u8; 20] {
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
        let mut out = [0u8; 20];
        for (o, s) in out.as_chunks_mut::<4>().0.iter_mut().zip(self.state) {
            o.copy_from_slice(&s.to_be_bytes());
        }
        out
    }
}

impl Drop for Sha1 {
    fn drop(&mut self) {
        self.state.zeroize();
        self.buf.zeroize();
    }
}
