//! Cryptographically secure random bytes from the kernel CSPRNG (`sys::RANDOM`).
//!
//! The kernel generator is ChaCha20 with fast key erasure, seeded from the machine's entropy
//! source. It **fails closed**: on a machine without an entropy source every call returns
//! `Error::UNSUPPORTED` instead of weak bytes — callers that need keys must not fall back
//! to anything else.
//!
//! ```ignore
//! let mut seed = [0u8; 32];
//! vibe_rt::random::fill(&mut seed)?;
//! // or, where vibe-crypto wants a generator:
//! let key = vibe_crypto::ed25519::SigningKey::generate(&mut vibe_rt::random::OsRng);
//! ```

use vibe_crypto::rand::CryptoRng;

use crate::error::Result;
use crate::sys;

/// Fills `buf` entirely with random bytes.
pub fn fill(buf: &mut [u8]) -> Result<()> {
    sys::random(buf).map(|_| ())
}

/// A random `u64`.
pub fn u64() -> Result<u64> {
    let mut b = [0u8; 8];
    fill(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

/// Whether the machine can produce random bytes (has an entropy source).
pub fn available() -> bool {
    fill(&mut []).is_ok()
}

/// The kernel CSPRNG as a [`CryptoRng`], for `vibe-crypto`'s `generate` functions. Its
/// `fill_bytes` cannot return an error, so on a machine without an entropy source it **stops
/// the program** (panics, exit code `EXIT_PANIC`) instead of handing out bytes it does not
/// have. Programs that can carry on without randomness check [`available`] first or call
/// [`fill`].
#[derive(Clone, Copy, Debug, Default)]
pub struct OsRng;

impl CryptoRng for OsRng {
    fn fill_bytes(&mut self, out: &mut [u8]) {
        if fill(out).is_err() {
            panic!("no entropy source: refusing to continue without random bytes");
        }
    }
}
