//! # vibe-tls — a TLS 1.3 client and X.509 path validation as a pure library
//!
//! (crate docs: written at the end)

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod der;
pub mod pem;
pub mod roots;
pub mod x509;
