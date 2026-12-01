//! Curve25519 arithmetic shared by X25519 and Ed25519: the field GF(2^255 - 19), scalars
//! modulo the group order, and the Edwards form of the curve.
//!
//! These are low-level building blocks ("hazmat"): public so the test suite can check them
//! against an independent big-integer reference, but protocol code should use
//! [`crate::x25519`] and [`crate::ed25519`].
//!
//! Round 2 slot: P-256 gets its own sibling module (`p256`) with the same split.

pub mod edwards;
pub mod field;
pub mod scalar;

pub use edwards::EdwardsPoint;
pub use field::FieldElement;
pub use scalar::Scalar;
