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
//! ```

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
