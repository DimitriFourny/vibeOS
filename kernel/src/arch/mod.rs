//! Architecture support. vibeOS only targets aarch64; the indirection keeps arch code in one place.

pub mod aarch64;
pub use aarch64::*;
