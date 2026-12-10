//! Message authentication: HMAC (any [`crate::hash::Hash`]), AES-128-CMAC and Poly1305.
//!
//! GHASH lives with AES-GCM in `aead`, not here (it is not a standalone MAC).

pub mod cmac;
pub mod hmac;
pub mod poly1305;
pub mod tag;

pub use cmac::Cmac;
pub use hmac::{Hmac, HmacSha256, HmacSha384, HmacSha512};
pub use poly1305::Poly1305;
pub use tag::{Tag, Tag16};
