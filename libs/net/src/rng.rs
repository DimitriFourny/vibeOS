//! Randomness for the stack, fed in by the caller (the kernel draws it from its CSPRNG; tests
//! feed fixed bytes). Two independent inputs, never derived from or mixed into each other:
//!
//! * a 128-bit **SipHash-2-4 key**, used only as the keyed hash behind TCP initial sequence
//!   numbers (RFC 6528) and connection port selection (RFC 6056 algorithm 3). Nothing that
//!   leaves the machine is computed from it except those hash outputs, which a PRF keeps
//!   unrelated to the key and to each other;
//! * a 32-byte **stream seed** for a ChaCha20 fast-key-erasure generator
//!   (`vibe_crypto::rand::Csprng`) that supplies every random value sent in the clear: DHCP
//!   transaction ids, ephemeral UDP and ping ports and identifiers, retransmission jitter.
//!   Its outputs reveal nothing about the key or about its own future (or past) outputs.
//!
//! (The previous design derived the key from a xorshift64* stream whose next outputs were the
//! DHCP transaction ids: two observed ids recovered the stream and the key. The regression
//! test `tests/isn_key.rs` replays that attack.)

use vibe_crypto::rand::Csprng;
use vibe_crypto::zeroize::Zeroize;

/// The caller's randomness for one stack.
pub struct Seed {
    /// SipHash key for ISNs and connection ports.
    pub isn_key: [u8; 16],
    /// Seed of the generator for values sent in the clear.
    pub stream: [u8; 32],
}

impl Drop for Seed {
    fn drop(&mut self) {
        self.isn_key.zeroize();
        self.stream.zeroize();
    }
}

pub struct Rng {
    key: (u64, u64),
    stream: Csprng,
}

impl Rng {
    pub fn new(seed: &Seed) -> Self {
        Rng {
            key: (
                u64::from_le_bytes(seed.isn_key[..8].try_into().unwrap()),
                u64::from_le_bytes(seed.isn_key[8..].try_into().unwrap()),
            ),
            stream: Csprng::new(&seed.stream),
        }
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut b = [0u8; 8];
        self.stream.fill(&mut b);
        u64::from_le_bytes(b)
    }

    pub fn next_u32(&mut self) -> u32 {
        (self.next_u64() >> 32) as u32
    }

    /// Value in `0..n` (`n > 0`); the modulo bias is below 2^-32 for the ranges used here.
    pub fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n.max(1)
    }

    /// Keyed hash of `data` (SipHash-2-4 under the ISN key).
    pub fn hash(&self, data: &[u8]) -> u64 {
        siphash24(self.key, data)
    }
}

impl Drop for Rng {
    fn drop(&mut self) {
        self.key.0.zeroize();
        self.key.1.zeroize();
    }
}

/// SipHash-2-4 (Aumasson, Bernstein), the PRF Linux uses for the same purpose.
pub fn siphash24(key: (u64, u64), data: &[u8]) -> u64 {
    let mut v0 = 0x736f_6d65_7073_6575 ^ key.0;
    let mut v1 = 0x646f_7261_6e64_6f6d ^ key.1;
    let mut v2 = 0x6c79_6765_6e65_7261 ^ key.0;
    let mut v3 = 0x7465_6462_7974_6573 ^ key.1;
    macro_rules! round {
        () => {
            v0 = v0.wrapping_add(v1);
            v1 = v1.rotate_left(13) ^ v0;
            v0 = v0.rotate_left(32);
            v2 = v2.wrapping_add(v3);
            v3 = v3.rotate_left(16) ^ v2;
            v0 = v0.wrapping_add(v3);
            v3 = v3.rotate_left(21) ^ v0;
            v2 = v2.wrapping_add(v1);
            v1 = v1.rotate_left(17) ^ v2;
            v2 = v2.rotate_left(32);
        };
    }
    let (chunks, rem) = data.as_chunks::<8>();
    for c in chunks {
        let m = u64::from_le_bytes(*c);
        v3 ^= m;
        round!();
        round!();
        v0 ^= m;
    }
    let mut last = [0u8; 8];
    last[..rem.len()].copy_from_slice(rem);
    last[7] = data.len() as u8;
    let m = u64::from_le_bytes(last);
    v3 ^= m;
    round!();
    round!();
    v0 ^= m;
    v2 ^= 0xff;
    round!();
    round!();
    round!();
    round!();
    v0 ^ v1 ^ v2 ^ v3
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The reference vector of the SipHash paper (appendix A): key 00..0f, message 00..0e.
    #[test]
    fn siphash24_paper_vector() {
        let k = (0x0706050403020100, 0x0f0e0d0c0b0a0908);
        let m: [u8; 15] = core::array::from_fn(|i| i as u8);
        assert_eq!(siphash24(k, &m), 0xa129ca6149be45e5);
    }
}
