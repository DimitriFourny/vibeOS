//! Stream and block ciphers: ChaCha20 in both layouts.
//!
//! Round 2 slot: `aes` (the block cipher, constant-time bitsliced, for AES-GCM).

pub mod chacha20;

pub use chacha20::{ChaCha20, ChaCha20Legacy};
