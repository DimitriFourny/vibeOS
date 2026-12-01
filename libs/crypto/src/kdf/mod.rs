//! Key derivation: HKDF (RFC 5869).

pub mod hkdf;

pub use hkdf::{Hkdf, HkdfSha256, HkdfSha384, HkdfSha512};
