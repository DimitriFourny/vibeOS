//! Authenticated encryption with associated data.
//!
//! Every AEAD here follows the same rules: fixed-size key/nonce/tag arrays; decryption
//! authenticates the whole ciphertext *before* decrypting anything, so a bad tag releases no
//! plaintext (the in-place buffer is left as ciphertext, an output buffer is zero-filled).
//!
//! Round 2 slot: `aes_gcm` (AES-128/256-GCM for TLS 1.3), with the same API shape.

pub mod chacha20poly1305;

pub use chacha20poly1305::ChaCha20Poly1305;
