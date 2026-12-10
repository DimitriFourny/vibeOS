//! AES-128-CMAC (RFC 4493), a streaming MAC over the crate's constant-time AES-128.
//!
//! CBC-MAC under two derived subkeys: `K1`/`K2` come from doubling `L = AES(K, 0^128)` (with
//! a conditional XOR of the constant 0x87 per RFC 4493 2.3, evaluated through [`ct::Choice`]
//! masks, since the doubled bits are key bits). The last message block is XORed with `K1`
//! when whole and with `K2` after 10* padding when partial, so every message length MACs
//! uniquely. The subkeys and the chaining state erase when dropped; the key never leaves the
//! [`Aes128`].

use crate::cipher::Aes128;
use crate::ct;
use crate::error::{Error, Result};
use crate::mac::tag::{Tag, Tag16};
use crate::zeroize::Zeroize;

pub struct Cmac {
    cipher: Aes128,
    k1: [u8; 16],
    k2: [u8; 16],
    /// The CBC chaining register (`X` in RFC 4493's figure).
    state: [u8; 16],
    /// The pending (candidate final) block; consumed into `state` only when more data
    /// arrives, so the final block keeps its subkey treatment.
    buf: [u8; 16],
    buf_len: usize,
}

/// Doubling of a 128-bit block over GF(2^128): shift left one bit and XOR 0x87 into the
/// last byte when the dropped top bit was 1 (RFC 4493 2.3, steps 2-4). The conditional is a
/// mask, not a branch: the dropped bit is a key bit.
fn shift_key(block: &[u8; 16]) -> [u8; 16] {
    let top = ct::Choice::from_bit(block[0] >> 7);
    let mut out = [0u8; 16];
    for i in 0..16 {
        let high = if i + 1 < 16 { block[i + 1] >> 7 } else { 0 };
        out[i] = block[i] << 1 | high;
    }
    let mask = top.mask_u8();
    out[15] ^= mask & 0x87;
    out
}

impl Cmac {
    /// Any 16-byte AES key.
    pub fn new(key: &[u8; 16]) -> Self {
        let cipher = Aes128::new(key);
        // Generate_Subkey (RFC 4493 2.3): K1 = d(L), K2 = d(K1).
        let mut l = [0u8; 16];
        cipher.encrypt_block(&mut l);
        let k1 = shift_key(&l);
        let k2 = shift_key(&k1);
        l.zeroize();
        Cmac {
            cipher,
            k1,
            k2,
            state: [0; 16],
            buf: [0; 16],
            buf_len: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let take = (16 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            // Only consume a whole block when another one follows: the last block is
            // subkey-treated in `finalize`.
            if self.buf_len == 16 && !data.is_empty() {
                for (x, y) in self.state.iter_mut().zip(&self.buf) {
                    *x ^= *y;
                }
                self.cipher.encrypt_block(&mut self.state);
                self.buf_len = 0;
            }
        }
    }

    /// The 128-bit tag (compare it with `==`, which is constant time).
    pub fn finalize(mut self) -> Tag16 {
        // M_last = M_n XOR K1 (whole block) or M_n || 10*  XOR K2 (partial or empty). The
        // buffer's tail past a partial block still holds the previous block's bytes, so the
        // 10* padding must zero it.
        let subkey = if self.buf_len == 16 {
            &self.k1
        } else {
            &self.k2
        };
        let mut pad = [0u8; 16];
        if self.buf_len != 16 {
            self.buf[self.buf_len] = 0x80;
            self.buf[self.buf_len + 1..].fill(0);
        }
        pad.copy_from_slice(&self.buf);
        for (x, y) in pad.iter_mut().zip(subkey) {
            *x ^= *y;
        }
        for (x, y) in self.state.iter_mut().zip(&pad) {
            *x ^= *y;
        }
        self.cipher.encrypt_block(&mut self.state);
        self.k1.zeroize();
        self.k2.zeroize();
        self.buf.zeroize();
        Tag::new(core::mem::take(&mut self.state))
    }

    /// Checks a full-length tag in constant time.
    pub fn verify(self, tag: &[u8]) -> Result<()> {
        if tag.len() != 16 {
            return Err(Error::InvalidLength);
        }
        if self.finalize().ct_eq(tag) {
            Ok(())
        } else {
            Err(Error::AuthenticationFailed)
        }
    }

    /// One-shot MAC.
    pub fn mac(key: &[u8; 16], data: &[u8]) -> Tag16 {
        let mut c = Self::new(key);
        c.update(data);
        c.finalize()
    }
}

impl Drop for Cmac {
    fn drop(&mut self) {
        self.k1.zeroize();
        self.k2.zeroize();
        self.state.zeroize();
        self.buf.zeroize();
    }
}
