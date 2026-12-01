//! Why a certificate or chain was refused.

use core::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CertError {
    /// Not the strict DER this parser accepts, or a structure X.509 does not allow.
    BadEncoding,
    /// No path from the leaf to a trust anchor.
    UnknownIssuer,
    /// A certificate of the path is past its notAfter.
    Expired,
    /// A certificate of the path is before its notBefore.
    NotYetValid,
    /// The leaf's subjectAltName does not cover the server name.
    HostnameMismatch,
    /// A signature in the chain (or the CertificateVerify) does not verify.
    BadSignature,
    /// A signature or key algorithm this library does not implement.
    UnsupportedAlgorithm,
    /// A signature made with SHA-1 or MD5.
    WeakAlgorithm,
    /// An RSA key below 2048 bits.
    WeakKey,
    /// An issuer that is not a CA (no basicConstraints, or cA false; v1 intermediates).
    NotCa,
    /// A CA's pathLenConstraint is exceeded.
    PathLenExceeded,
    /// keyUsage does not allow the use (keyCertSign on issuers, digitalSignature on the leaf).
    BadKeyUsage,
    /// extKeyUsage present without serverAuth.
    BadExtendedKeyUsage,
    /// A critical extension this library does not process.
    UnknownCriticalExtension,
    /// A name outside a CA's permitted subtrees or inside its excluded ones.
    NameConstraintViolation,
    /// A CA constrains a name form this library does not check (fails closed).
    UnsupportedNameConstraint,
    /// Too many certificates, too long a path, or too much work to find one.
    ChainTooLong,
    /// The server name is not a valid host name or IPv4 address.
    BadServerName,
    /// A CertificateVerify scheme that is not allowed for the leaf's key.
    SchemeMismatch,
    /// A CA certificate presented as the server's own (unless it is itself a trust anchor).
    CaUsedAsLeaf,
    /// The same certificate twice (building a root store).
    DuplicateCertificate,
}

impl CertError {
    /// The TLS alert (RFC 8446 section 6.2) a client sends for this error.
    pub fn alert(self) -> u8 {
        const BAD_CERTIFICATE: u8 = 42;
        const UNSUPPORTED_CERTIFICATE: u8 = 43;
        const CERTIFICATE_EXPIRED: u8 = 45;
        const CERTIFICATE_UNKNOWN: u8 = 46;
        const ILLEGAL_PARAMETER: u8 = 47;
        const UNKNOWN_CA: u8 = 48;
        const INTERNAL_ERROR: u8 = 80;
        match self {
            CertError::UnknownIssuer => UNKNOWN_CA,
            CertError::Expired | CertError::NotYetValid => CERTIFICATE_EXPIRED,
            CertError::UnsupportedAlgorithm
            | CertError::WeakAlgorithm
            | CertError::WeakKey
            | CertError::BadKeyUsage
            | CertError::BadExtendedKeyUsage
            | CertError::UnknownCriticalExtension
            | CertError::UnsupportedNameConstraint => UNSUPPORTED_CERTIFICATE,
            CertError::ChainTooLong => CERTIFICATE_UNKNOWN,
            CertError::SchemeMismatch => ILLEGAL_PARAMETER,
            CertError::BadServerName => INTERNAL_ERROR,
            CertError::BadEncoding
            | CertError::HostnameMismatch
            | CertError::BadSignature
            | CertError::NotCa
            | CertError::PathLenExceeded
            | CertError::NameConstraintViolation
            | CertError::CaUsedAsLeaf
            | CertError::DuplicateCertificate => BAD_CERTIFICATE,
        }
    }
}

impl fmt::Display for CertError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            CertError::BadEncoding => "malformed certificate",
            CertError::UnknownIssuer => "certificate is not trusted (unknown issuer)",
            CertError::Expired => "certificate has expired",
            CertError::NotYetValid => "certificate is not yet valid",
            CertError::HostnameMismatch => "host name does not match the certificate",
            CertError::BadSignature => "invalid certificate signature",
            CertError::UnsupportedAlgorithm => "unsupported certificate algorithm",
            CertError::WeakAlgorithm => "certificate signed with a weak algorithm (SHA-1/MD5)",
            CertError::WeakKey => "certificate key too weak",
            CertError::NotCa => "certificate issuer is not a CA",
            CertError::PathLenExceeded => "certificate path length constraint exceeded",
            CertError::BadKeyUsage => "certificate key usage does not allow this use",
            CertError::BadExtendedKeyUsage => "certificate is not valid for server authentication",
            CertError::UnknownCriticalExtension => "certificate has an unknown critical extension",
            CertError::NameConstraintViolation => "certificate violates a CA's name constraints",
            CertError::UnsupportedNameConstraint => {
                "certificate chain has unsupported name constraints"
            }
            CertError::ChainTooLong => "certificate chain too long or too complex",
            CertError::BadServerName => "invalid server name",
            CertError::SchemeMismatch => "signature scheme does not match the certificate key",
            CertError::CaUsedAsLeaf => "a CA certificate used as the server certificate",
            CertError::DuplicateCertificate => "duplicate certificate",
        })
    }
}
