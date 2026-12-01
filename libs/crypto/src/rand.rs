//! A deterministic cryptographic random generator: ChaCha20 with fast key erasure.
//!
//! Construction (Bernstein, "Fast-key-erasure random-number generators", 2017; the design of
//! OpenBSD's `arc4random`, Linux's `crng` and libsodium's internal generator): the state is a
//! single 256-bit key. To produce output, run ChaCha20 under the key (nonce 0, counter 0)
//! and **immediately replace the key with the first 32 keystream bytes**; the rest is output.
//! Bytes already handed out cannot be recomputed from a later state (backtracking
//! resistance), and every keystream block is used once. Buffered output is erased as it is
//! handed out.
//!
//! Large requests take the key-replacement step once and stream the rest straight into the
//! caller's buffer (one key per 1 GiB), so filling megabytes costs about one ChaCha20 pass.
//!
//! [`Csprng`] is a pure value: it is seeded with 32 bytes the caller supplies (from a real
//! entropy source) and can be reseeded with more; `reseed` hashes the old key and the new
//! input together with SHA-256, so a reseed with bad or attacker-chosen input never makes the
//! state weaker than it was. The kernel wraps one in a lock and feeds it from virtio-rng.

use crate::cipher::chacha20::keystream_zero_nonce;
use crate::hash::{Hash, Sha256};
use crate::zeroize::Zeroize;

/// Anything that fills buffers with cryptographically secure random bytes.
pub trait CryptoRng {
    fn fill_bytes(&mut self, out: &mut [u8]);
}

/// Output bytes kept between calls (one refill = 4 ChaCha20 blocks: 32 key + 224 output).
const BUF: usize = 224;
/// Largest stretch generated under one key on the direct path.
const DIRECT_MAX: usize = 1 << 30;

pub struct Csprng {
    key: [u8; 32],
    buf: [u8; BUF],
    /// Unused bytes at the end of `buf`.
    avail: usize,
    /// False for [`Csprng::unkeyed`] until [`Csprng::rekey`]: such a generator refuses to
    /// produce output, so a forgotten `rekey` cannot hand out a public keystream.
    keyed: bool,
}

impl Csprng {
    /// A generator whose whole future output is determined by `seed`, which must come from a
    /// real entropy source (32 uniformly random bytes).
    pub fn new(seed: &[u8; 32]) -> Csprng {
        Csprng {
            key: *seed,
            buf: [0; BUF],
            avail: 0,
            keyed: true,
        }
    }

    /// A generator with no key yet, to be keyed in place with [`rekey`](Self::rekey) (so no
    /// copy of the key travels through a moved value). Until then [`fill`](Self::fill)
    /// panics: an unkeyed generator never produces output.
    pub const fn unkeyed() -> Csprng {
        Csprng {
            key: [0; 32],
            buf: [0; BUF],
            avail: 0,
            keyed: false,
        }
    }

    /// Whether the generator has a key (it was made by `new` or has been rekeyed).
    pub fn is_keyed(&self) -> bool {
        self.keyed
    }

    /// Replaces the whole state with a fresh `seed`, in place (no copy of the key is left in a
    /// moved-from value, as constructing a new generator and assigning it would).
    pub fn rekey(&mut self, seed: &[u8; 32]) {
        self.key = *seed;
        self.buf.zeroize();
        self.avail = 0;
        self.keyed = true;
    }

    /// Mixes `entropy` into the state (an [unkeyed](Self::unkeyed) generator stays unkeyed:
    /// only `rekey` gives it a key): `key = SHA-256(label || key || entropy)`. Buffered
    /// output from the old key is discarded.
    pub fn reseed(&mut self, entropy: &[u8]) {
        let mut h = Sha256::new();
        h.update(b"vibeOS csprng reseed");
        h.update(&self.key);
        h.update(entropy);
        let mut k = h.finalize();
        self.key = k;
        k.zeroize();
        self.buf.zeroize();
        self.avail = 0;
    }

    fn refill(&mut self) {
        let mut block = [0u8; 32 + BUF];
        keystream_zero_nonce(&self.key, 0, &mut block);
        self.key.copy_from_slice(&block[..32]);
        self.buf.copy_from_slice(&block[32..]);
        self.avail = BUF;
        block.zeroize();
    }

    /// Fills `out` with fresh output.
    ///
    /// # Panics
    /// If the generator is [unkeyed](Self::unkeyed): that is a broken invariant of the caller,
    /// and failing is the only safe answer.
    pub fn fill(&mut self, mut out: &mut [u8]) {
        assert!(self.keyed, "Csprng used before it was keyed");
        // Serve what is buffered.
        let n = self.avail.min(out.len());
        let start = BUF - self.avail;
        out[..n].copy_from_slice(&self.buf[start..start + n]);
        self.buf[start..start + n].zeroize();
        self.avail -= n;
        out = &mut out[n..];

        // Large requests: per chunk, block 0 gives the next key and its second half, blocks
        // 1.. go straight to the output.
        while out.len() > BUF {
            let len = out.len().min(DIRECT_MAX);
            let (chunk, rest) = out.split_at_mut(len);
            let mut first = [0u8; 64];
            keystream_zero_nonce(&self.key, 0, &mut first);
            chunk[..32].copy_from_slice(&first[32..]);
            keystream_zero_nonce(&self.key, 1, &mut chunk[32..]);
            self.key.copy_from_slice(&first[..32]);
            first.zeroize();
            out = rest;
        }

        // Small requests (and the tail): from the buffer.
        while !out.is_empty() {
            if self.avail == 0 {
                self.refill();
            }
            let n = self.avail.min(out.len());
            let start = BUF - self.avail;
            out[..n].copy_from_slice(&self.buf[start..start + n]);
            self.buf[start..start + n].zeroize();
            self.avail -= n;
            out = &mut out[n..];
        }
    }
}

impl CryptoRng for Csprng {
    fn fill_bytes(&mut self, out: &mut [u8]) {
        self.fill(out);
    }
}

impl Drop for Csprng {
    fn drop(&mut self) {
        self.key.zeroize();
        self.buf.zeroize();
    }
}

impl core::fmt::Debug for Csprng {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Csprng(..)")
    }
}
