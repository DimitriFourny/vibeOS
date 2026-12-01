//! Authenticated encryption with associated data.
//!
//! * [`chacha20poly1305`] — RFC 8439, the building block; [`sequence`] wraps it in
//!   [`SealingKey`] / [`OpeningKey`], which own the record counter (TLS 1.3 nonces), so a
//!   nonce cannot be reused by accident. Prefer those.
//! * [`openssh`] — `chacha20-poly1305@openssh.com`, SSH's packet cipher.
//!
//! Every AEAD here follows the same rules: fixed-size key/nonce/tag arrays; decryption
//! authenticates the whole ciphertext *before* decrypting anything, so a bad tag releases no
//! plaintext (the in-place buffer is left as ciphertext, an output buffer is zero-filled).
//!
//! Round 2 slot: `aes_gcm` (AES-128/256-GCM for TLS 1.3), with the same API shape.

pub mod chacha20poly1305;
pub mod openssh;
pub mod sequence;

pub use chacha20poly1305::ChaCha20Poly1305;
pub use openssh::ChaCha20Poly1305OpenSsh;
pub use sequence::{Aead, OpeningKey, SealingKey};
