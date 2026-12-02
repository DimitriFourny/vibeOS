//! The direct path's words: what a TLS failure means for a person, and which failures are
//! worth retrying. (The transport itself is the agent program's; this stays pure.)

use alloc::format;
use alloc::string::String;

/// Why an HTTPS exchange with the provider failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TlsFailure {
    /// No entropy source (QEMU without virtio-rng): no key exchange is possible.
    NoEntropy,
    /// No wall clock: certificate validity cannot be checked.
    NoTime,
    /// The chain does not lead to a root of the system trust store.
    Untrusted,
    HostMismatch,
    Expired,
    NotYetValid,
    BadCertificate,
    /// The server does not speak TLS 1.3.
    NoTls13,
    /// The server wants a key exchange group other than x25519.
    Group,
    Protocol,
    /// The connection ended without close_notify.
    Truncated,
    /// The transport (connect, read, write).
    Io,
}

/// The message for `f` talking to `host` (never anything secret: fixed words and the host).
pub fn tls_message(f: TlsFailure, host: &str) -> String {
    match f {
        TlsFailure::NoEntropy => String::from(
            "no entropy source (QEMU without virtio-rng): HTTPS cannot make keys, so the stored key cannot be used; use the relay (cargo xtask relay)",
        ),
        TlsFailure::NoTime => String::from(
            "no wall clock: certificates cannot be checked, so the stored key cannot be used; use the relay (cargo xtask relay)",
        ),
        TlsFailure::Untrusted => format!(
            "the certificate of {host} is not trusted by the system trust store (the image's roots come from the build host's CA bundle: rebuild with --ca-bundle FILE; or something intercepts the connection): the key was not sent"
        ),
        TlsFailure::HostMismatch => format!(
            "the certificate presented for {host} is for another name: refused, the key was not sent"
        ),
        TlsFailure::Expired => format!(
            "the certificate of {host} has expired (or the wall clock is wrong): refused, the key was not sent"
        ),
        TlsFailure::NotYetValid => format!(
            "the certificate of {host} is not valid yet (is the wall clock right?): refused, the key was not sent"
        ),
        TlsFailure::BadCertificate => {
            format!("the certificate of {host} was refused: the key was not sent")
        }
        TlsFailure::NoTls13 => {
            format!("{host} does not speak TLS 1.3 (required): the key was not sent")
        }
        TlsFailure::Group => format!(
            "{host} asks for a key exchange group other than x25519, which vibeOS does not offer: the key was not sent"
        ),
        TlsFailure::Protocol => format!("TLS with {host} failed (protocol error)"),
        TlsFailure::Truncated => format!(
            "the connection to {host} was cut without a TLS close (truncated): nothing was kept"
        ),
        TlsFailure::Io => format!("network error talking to {host}"),
    }
}

/// Whether the request may be tried again after `f` (the network can recover; a refused
/// certificate or a missing entropy source cannot).
pub fn retryable(f: TlsFailure) -> bool {
    matches!(
        f,
        TlsFailure::Io | TlsFailure::Truncated | TlsFailure::Protocol
    )
}

/// A redirect answered to a request carrying the key.
pub fn redirect_message(status: u16) -> String {
    format!(
        "the provider answered a redirect (HTTP {status}) to a request carrying the API key: refused, not followed"
    )
}
