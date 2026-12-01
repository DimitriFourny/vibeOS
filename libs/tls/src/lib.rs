//! # vibe-tls — a TLS 1.3 client and X.509 path validation as a pure library
//!
//! `no_std` + `alloc`, no syscalls, no globals: bytes, the time (Unix seconds, for certificate
//! validity) and randomness (a [`CryptoRng`](vibe_crypto::rand::CryptoRng)) in; bytes and
//! application data out. `vibe_rt::tls` does the I/O; everything here is tested on the host,
//! against OpenSSL too. The cryptography is `vibe-crypto`'s.
//!
//! | module | what |
//! |---|---|
//! | [`Client`] (`client`) | the RFC 8446 client state machine: handshake, record protection, KeyUpdate, alerts, closure |
//! | `record` | the record layer: one fixed receive buffer, length limits, AEAD before use |
//! | [`suite`] | cipher suites, the key schedule (HKDF-Expand-Label, Derive-Secret), transcript hash, record keys |
//! | [`x509`] | certificates: strict parsing, path building and validation, host names, name constraints |
//! | [`roots`] | the trust store: a compact file indexed by subject (`/etc/ssl/roots.bin`) + PEM roots |
//! | [`der`], [`pem`] | strict DER reader; PEM certificates (one linear pass) |
//! | [`error`] | [`Error`] (every failure is final) and the alert codes |
//!
//! ## What is spoken
//!
//! * **TLS 1.3 only** (RFC 8446). A server that answers with TLS 1.2 or older is refused
//!   ([`Error::ProtocolVersion`]; with the downgrade sentinel, [`Error::Downgrade`]).
//! * Suites: `TLS_CHACHA20_POLY1305_SHA256` (preferred), `TLS_AES_128_GCM_SHA256`,
//!   `TLS_AES_256_GCM_SHA384`. Key exchange: x25519 only (the all-zero shared secret is
//!   refused). A HelloRetryRequest with a cookie is followed; one asking for another group is
//!   [`Error::UnsupportedGroup`]: there is no P-256 key share, which would need a constant-time
//!   P-256 scalar multiplication (vibe-crypto's P-256 is verify-only and variable time).
//! * Extensions sent: server_name (DNS names only), supported_versions, supported_groups,
//!   key_share, signature_algorithms, ALPN (when configured), cookie (after an HRR). The
//!   legacy session id is random and a ChangeCipherSpec precedes our second flight
//!   (middlebox compatibility); the server's are dropped where the RFC allows them.
//! * Server authentication: the certificate chain must validate for the requested name
//!   ([`x509::verify_server_chain`]) and the CertificateVerify must verify with its key
//!   (`ecdsa_secp256r1_sha256`, `ecdsa_secp384r1_sha384`, `rsa_pss_rsae_sha256/384/512`,
//!   `ed25519`), then the Finished (compared in constant time).
//! * A CertificateRequest is answered with an empty Certificate (no client certificates).
//! * KeyUpdate both ways: answered when requested, sent before a key reaches its AEAD limit
//!   (2^24 records for AES-GCM), and the peer is asked to update when it reaches it.
//! * NewSessionTicket is checked and ignored.
//!
//! ## Trust
//!
//! * **System roots** (`/etc/ssl/roots.bin`, built from the build host's CA bundle): trust
//!   anchors in RFC 5280's name-and-key sense, v1 roots included (a bundle is a list of CAs;
//!   their own extKeyUsage is not enforced, the bundle being the trust decision);
//!   a root whose basicConstraints says cA=FALSE or whose keyUsage lacks keyCertSign is
//!   dropped when the file is built. The image trusts whatever the build host's bundle trusts,
//!   locally added corporate or development roots included (xtask lists them next to the image).
//! * **User certificates** (`/data/etc/ssl/certs/*.pem`, [`roots::RootStore::add_pem`]), each
//!   classified on its own (a file holding a device's leaf and its private CA trusts that CA
//!   for every name): one with basicConstraints cA=TRUE, keyCertSign when keyUsage is present
//!   and serverAuth or anyExtendedKeyUsage when extKeyUsage is present is a CA and may issue
//!   for any name (a user certificate has no store trust bits: its EKU is its only statement
//!   of purpose); any other is **pinned**: accepted only as the exact certificate a server
//!   presents, after the host name, validity and the other leaf checks, never as an issuer.
//!   Anything able to write `/data/etc/ssl/certs` controls HTTPS trust (vibeOS has no file
//!   permissions yet); `vibe_rt::tls` logs every certificate it loads (escaped subject and
//!   file name, CA or pinned and why, SHA-256) and every one it refuses, capped, with a
//!   summary of the counts.
//! * No revocation (CRL, OCSP) and no distrust-after dates: a revoked or distrusted certificate
//!   is accepted until it expires or its root leaves the bundle.
//!
//! ## Deliberately absent
//!
//! TLS 1.2 and older, PSK and session resumption, 0-RTT, client certificates, post-handshake
//! authentication, compression, renegotiation (not in 1.3), OCSP stapling and certificate
//! transparency, revocation checking (no CRL or OCSP: a revoked certificate is accepted until
//! it expires), record padding on send, P-256/P-384 key exchange, `record_size_limit`.
//!
//! ## Threat model
//!
//! The server and the network are hostile until the Finished verifies. Every length is
//! checked before anything is sliced or allocated; the receive buffer is fixed (two maximum
//! records), handshake messages are bounded ([`Limits::max_handshake_message`], 64 KiB) and so
//! is queued output ([`Limits::output_limit`]); the state machine accepts exactly one message
//! type in each state; a record that fails authentication is fatal and no plaintext of it is
//! used; every error is final and latched, with the alert the RFC asks for. An end of stream
//! without `close_notify` is an error ([`Error::Truncated`]), never a clean end, so a
//! truncation attack is visible to the caller. Secrets (the x25519 key, the key schedule's
//! secrets, record keys) live in types that erase themselves; the shared secret never leaves
//! `x25519::SecretKey::agree`'s scrubbed scope. Not protected: traffic analysis (record sizes
//! and timing are visible), denial of service, a compromised trust store or clock (the
//! validity check is only as good as the time fed in).
//!
//! ## Testing
//!
//! `cargo test -p vibe-tls` runs the state-machine tests against a scripted server (every
//! forbidden path), the RFC 8448 key-schedule values, a recorded OpenSSL session replayed byte
//! for byte, deterministic fuzzing of the server's byte stream, and the X.509 corpus and
//! fuzzing, x509-limbo (a filtered subset, `tests/x509_limbo.rs`), the RFC 8448 traces
//! extracted from the RFC's text (`src/tests/rfc8448.rs`) and three recorded OpenSSL sessions
//! replayed byte for byte (basic, a real HelloRetryRequest, AES-256-GCM with KeyUpdates both
//! ways). Feature `testing` adds the test-only `Config::probe_hello_retry` (see
//! `Cargo.toml` for what feature unification does with it).
//! `cargo test -p vibe-tls --release -- --ignored --test-threads 1` adds the live
//! runs against `openssl s_server` on 127.0.0.1 (each suite and key type, HelloRetryRequest,
//! KeyUpdate both ways, large transfers, TLS 1.2-only servers, bad chains) and regenerates
//! the X.509 corpus.

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

mod client;
mod codec;
pub mod der;
pub mod error;
pub mod pem;
mod record;
pub mod roots;
pub mod suite;
#[cfg(any(test, feature = "testing"))]
#[doc(hidden)]
pub mod testing;
pub mod x509;

#[cfg(test)]
mod tests;

pub use client::{Client, Config, Limits};
pub use error::{Error, Result};
pub use suite::CipherSuite;
