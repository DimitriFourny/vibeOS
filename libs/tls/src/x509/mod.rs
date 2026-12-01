//! X.509 certificates for TLS servers: parsing ([`cert`]), algorithms and keys ([`alg`]),
//! host names and name constraints ([`name`]), path building and validation ([`verify`]).
//!
//! The entry point is [`verify_server_chain`]: the certificates a server sent, the name the
//! client asked for, the time and the trust anchors in; the server's validated public key
//! (for the CertificateVerify signature, [`ServerKey::verify_tls13`]) or a [`CertError`] out.
//! Policies, with the references they follow, are in each module's docs. Relaxed on purpose
//! (each sound, the rule that allows it cited where it is applied): an explicit `critical
//! FALSE` / `cA FALSE` ([`cert`]), RSA signature AlgorithmIdentifiers with absent parameters
//! ([`alg`]), anyExtendedKeyUsage on intermediates and no EKU check on anchors ([`verify`]),
//! name-constraint forms we do not implement when no name of that form is below ([`name`]). Everything handled
//! here is public data: no secrets, variable time throughout. There is no revocation
//! checking in this round.

pub mod alg;
pub mod cert;
mod error;
pub mod name;
pub mod time;
pub mod verify;

pub use alg::{ServerKey, scheme};
pub use error::CertError;
pub use name::ServerName;
pub use verify::verify_server_chain;

/// A source of trust anchors (the root store).
pub trait TrustAnchors {
    /// Calls `f` with the DER of each *issuing* anchor certificate whose subject (the DER
    /// `Name`, tag and length included) equals `subject`; stops early when `f` returns true.
    /// Pinned end-entity certificates are never offered here.
    fn find(&self, subject: &[u8], f: &mut dyn FnMut(&[u8]) -> bool);

    /// Whether `der` is a pinned end-entity certificate: trusted only as the very leaf a
    /// server sends (byte for byte), never as an issuer (see [`crate::roots`]).
    fn is_pinned(&self, der: &[u8]) -> bool {
        let _ = der;
        false
    }
}
