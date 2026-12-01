//! ChaCha20 (Bernstein; RFC 8439 section 2.3–2.4), in both state layouts:
//!
//! * [`ChaCha20`] — the IETF layout of RFC 8439: 32-bit block counter (word 12), 96-bit
//!   nonce (words 13–15). Used by the RFC 8439 AEAD and TLS.
//! * [`ChaCha20Legacy`] — Bernstein's original layout: 64-bit counter (words 12–13), 64-bit
//!   nonce (words 14–15). Used by OpenSSH's `chacha20-poly1305@openssh.com`, which encrypts
//!   the packet length with one key at counter 0 and the payload with another at counter 1,
//!   the nonce being the packet sequence number.
//!
//! The core is 20 rounds (10 column + diagonal double rounds) of add-rotate-xor on 32-bit
//! words: no tables, no data-dependent branches, constant time by construction. Streaming:
//! keystream bytes left over from a partial block are used by the next call. The counter
//! never wraps: a call that would need a block past the last counter value fails with
//! [`Error::KeystreamExhausted`] and changes nothing. (NEON could run four blocks at once in
//! a later round.)

use crate::error::{Error, Result};
use crate::zeroize::Zeroize;

const SIGMA: [u32; 4] = [0x61707865, 0x3320646e, 0x79622d32, 0x6b206574]; // "expand 32-byte k"

#[inline(always)]
fn quarter_round(x: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    x[a] = x[a].wrapping_add(x[b]);
    x[d] = (x[d] ^ x[a]).rotate_left(16);
    x[c] = x[c].wrapping_add(x[d]);
    x[b] = (x[b] ^ x[c]).rotate_left(12);
    x[a] = x[a].wrapping_add(x[b]);
    x[d] = (x[d] ^ x[a]).rotate_left(8);
    x[c] = x[c].wrapping_add(x[d]);
    x[b] = (x[b] ^ x[c]).rotate_left(7);
}

/// The ChaCha20 block function: 20 rounds, then the input added back. Returns 64 bytes.
pub(crate) fn block(input: &[u32; 16], out: &mut [u8; 64]) {
    let mut x = *input;
    for _ in 0..10 {
        quarter_round(&mut x, 0, 4, 8, 12);
        quarter_round(&mut x, 1, 5, 9, 13);
        quarter_round(&mut x, 2, 6, 10, 14);
        quarter_round(&mut x, 3, 7, 11, 15);
        quarter_round(&mut x, 0, 5, 10, 15);
        quarter_round(&mut x, 1, 6, 11, 12);
        quarter_round(&mut x, 2, 7, 8, 13);
        quarter_round(&mut x, 3, 4, 9, 14);
    }
    for (i, o) in out.chunks_exact_mut(4).enumerate() {
        o.copy_from_slice(&x[i].wrapping_add(input[i]).to_le_bytes());
    }
    x.zeroize();
}

fn key_words(key: &[u8; 32], state: &mut [u32; 16]) {
    state[..4].copy_from_slice(&SIGMA);
    for (i, c) in key.chunks_exact(4).enumerate() {
        state[4 + i] = u32::from_le_bytes(c.try_into().unwrap());
    }
}

/// Keystream engine shared by both layouts. `wide` selects the 64-bit counter.
struct Core {
    state: [u32; 16],
    ks: [u8; 64],
    /// Bytes of `ks` already used (64 = none left).
    used: usize,
    /// Blocks that can still be generated, counting the one at `state`'s counter (up to
    /// 2^64 for the 64-bit counter, hence `u128`). At 0 the counter is not advanced again.
    blocks_left: u128,
    wide: bool,
}

impl Core {
    fn counter(&self) -> u64 {
        if self.wide {
            self.state[12] as u64 | (self.state[13] as u64) << 32
        } else {
            self.state[12] as u64
        }
    }

    fn set_counter(&mut self, c: u64) {
        self.state[12] = c as u32;
        if self.wide {
            self.state[13] = (c >> 32) as u32;
        }
    }

    fn next_block(&mut self, out: &mut [u8; 64]) {
        debug_assert!(self.blocks_left > 0);
        block(&self.state, out);
        self.blocks_left -= 1;
        if self.blocks_left > 0 {
            let c = self.counter().wrapping_add(1);
            self.set_counter(c);
        }
    }

    fn available(&self) -> u128 {
        (64 - self.used) as u128 + self.blocks_left * 64
    }

    fn apply(&mut self, mut data: &mut [u8]) -> Result<()> {
        if data.len() as u128 > self.available() {
            return Err(Error::KeystreamExhausted);
        }
        if self.used < 64 {
            let n = (64 - self.used).min(data.len());
            for (d, k) in data[..n].iter_mut().zip(&self.ks[self.used..]) {
                *d ^= k;
            }
            self.used += n;
            data = &mut data[n..];
        }
        let mut ks = [0u8; 64];
        let mut blocks = data.chunks_exact_mut(64);
        for b in &mut blocks {
            self.next_block(&mut ks);
            for (d, k) in b.iter_mut().zip(&ks) {
                *d ^= k;
            }
        }
        ks.zeroize();
        let rest = blocks.into_remainder();
        if !rest.is_empty() {
            let mut ks = [0u8; 64];
            self.next_block(&mut ks);
            self.ks = ks;
            ks.zeroize();
            for (d, k) in rest.iter_mut().zip(&self.ks) {
                *d ^= k;
            }
            self.used = rest.len();
        }
        Ok(())
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        self.state.zeroize();
        self.ks.zeroize();
    }
}

/// ChaCha20 with the RFC 8439 layout (32-bit counter, 96-bit nonce).
pub struct ChaCha20(Core);

impl ChaCha20 {
    pub const KEY_LEN: usize = 32;
    pub const NONCE_LEN: usize = 12;

    /// Starts the keystream at block `counter` (RFC 8439 encryption starts at 1; the AEAD
    /// uses block 0 for the Poly1305 key).
    pub fn new(key: &[u8; 32], nonce: &[u8; 12], counter: u32) -> Self {
        let mut state = [0u32; 16];
        key_words(key, &mut state);
        state[12] = counter;
        for (i, c) in nonce.chunks_exact(4).enumerate() {
            state[13 + i] = u32::from_le_bytes(c.try_into().unwrap());
        }
        ChaCha20(Core {
            state,
            ks: [0; 64],
            used: 64,
            blocks_left: (1u128 << 32) - counter as u128,
            wide: false,
        })
    }

    /// XORs the next `data.len()` keystream bytes into `data` (encrypts or decrypts).
    pub fn apply_keystream(&mut self, data: &mut [u8]) -> Result<()> {
        self.0.apply(data)
    }
}

/// ChaCha20 with Bernstein's original layout (64-bit counter, 64-bit nonce).
pub struct ChaCha20Legacy(Core);

impl ChaCha20Legacy {
    pub const KEY_LEN: usize = 32;
    pub const NONCE_LEN: usize = 8;

    pub fn new(key: &[u8; 32], nonce: &[u8; 8], counter: u64) -> Self {
        let mut state = [0u32; 16];
        key_words(key, &mut state);
        state[12] = counter as u32;
        state[13] = (counter >> 32) as u32;
        state[14] = u32::from_le_bytes(nonce[..4].try_into().unwrap());
        state[15] = u32::from_le_bytes(nonce[4..].try_into().unwrap());
        ChaCha20Legacy(Core {
            state,
            ks: [0; 64],
            used: 64,
            blocks_left: (1u128 << 64) - counter as u128,
            wide: true,
        })
    }

    pub fn apply_keystream(&mut self, data: &mut [u8]) -> Result<()> {
        self.0.apply(data)
    }
}

/// Writes raw keystream (key, all-zero 96-bit nonce, blocks from `first_block`) into `out`,
/// which must fit in the remaining counter space. For the CSPRNG, whose keys are used once.
pub(crate) fn keystream_zero_nonce(key: &[u8; 32], first_block: u32, out: &mut [u8]) {
    debug_assert!(out.len() as u128 <= ((1u128 << 32) - first_block as u128) * 64);
    let mut state = [0u32; 16];
    key_words(key, &mut state);
    let mut ks = [0u8; 64];
    for (i, chunk) in out.chunks_mut(64).enumerate() {
        state[12] = first_block.wrapping_add(i as u32);
        block(&state, &mut ks);
        chunk.copy_from_slice(&ks[..chunk.len()]);
    }
    ks.zeroize();
    state.zeroize();
}
