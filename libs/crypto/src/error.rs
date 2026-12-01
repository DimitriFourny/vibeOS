//! The crate's one error type.
//!
//! Variants are deliberately coarse: a failed MAC, AEAD tag or signature says only that it
//! failed, never why (no oracle for an attacker to probe).

use core::fmt;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    /// A buffer, key, tag or output length is not one the algorithm accepts.
    InvalidLength,
    /// A MAC or AEAD tag did not match. For AEAD decryption no plaintext was released.
    AuthenticationFailed,
    /// An Ed25519 signature did not verify (including malformed signatures).
    InvalidSignature,
    /// A public key is malformed or unacceptable (non-canonical, not on the curve, small order).
    InvalidPublicKey,
    /// X25519 produced the all-zero shared secret: the peer's key has small order.
    ZeroSharedSecret,
    /// A stream cipher's block counter would wrap (the key/nonce pair is used up).
    KeystreamExhausted,
    /// A sealing/opening key's sequence number would wrap (the key is used up), or an opening
    /// key refuses to continue after a failed open.
    NonceExhausted,
    /// An AEAD made with `unkeyed()` was used before `set_key`: it never runs with a
    /// placeholder (all-zero) key.
    NoKey,
    /// `SealingKey::set_key`/`OpeningKey::set_key` on a sequence key whose AEAD already has a
    /// key: refused, nothing changed (a sequence key is keyed once).
    AlreadyKeyed,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Error::InvalidLength => "invalid length",
            Error::AuthenticationFailed => "authentication failed",
            Error::InvalidSignature => "invalid signature",
            Error::InvalidPublicKey => "invalid public key",
            Error::ZeroSharedSecret => "all-zero shared secret",
            Error::KeystreamExhausted => "keystream exhausted",
            Error::NonceExhausted => "nonce space exhausted or key unusable",
            Error::NoKey => "no key set",
            Error::AlreadyKeyed => "key already set",
        })
    }
}

pub type Result<T> = core::result::Result<T, Error>;
