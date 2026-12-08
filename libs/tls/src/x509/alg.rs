//! Signature and public-key algorithms: AlgorithmIdentifier and SubjectPublicKeyInfo
//! decoding, certificate signature checks, and the TLS 1.3 CertificateVerify check.
//!
//! Accepted certificate signatures (anything else: [`CertError::UnsupportedAlgorithm`]; SHA-1
//! and MD5 based: [`CertError::WeakAlgorithm`], CA/Browser Forum Baseline Requirements 7.1.3,
//! Mozilla Root Store Policy 5.1):
//! * `sha{256,384,512}WithRSAEncryption` with NULL or absent parameters (RFC 4055 section 5:
//!   implementations MUST accept both; RFC 8017 appendix A.2.4 likewise; OpenSSL and Go do).
//!   The outer and TBS AlgorithmIdentifiers must still be byte-identical ([`super::cert`]),
//!   and the PKCS#1 DigestInfo inside the signature stays NULL-only (vibe-crypto's policy);
//!   any other parameters are refused;
//! * `RSASSA-PSS` with explicit parameters: hash SHA-256/384/512 (its parameters NULL or
//!   absent, both of which RFC 4055 section 2.1 requires verifiers to accept), MGF1 with the
//!   same hash, salt length = hash length, trailer field absent (the DEFAULT 1) — the
//!   profile of RFC 8446 section 4.2.3 and webpki;
//! * `ecdsa-with-SHA{256,384,512}` with absent parameters (RFC 5758 section 3.2), any of
//!   them with a P-256 or P-384 key (the hash is truncated as FIPS 186 says);
//! * `Ed25519` with absent parameters (RFC 8410 section 3).
//!
//! Accepted keys: `rsaEncryption` (NULL parameters, 2048..=8192 bits, `3 <= e < 2^32` odd;
//! smaller moduli [`CertError::WeakKey`]), `id-ecPublicKey` with namedCurve P-256 or P-384
//! (uncompressed points; RFC 5480), `id-Ed25519`.
//!
//! All of this is public data: the code (and the vibe-crypto verifiers it calls) is variable
//! time by design.

use alloc::vec::Vec;

use vibe_crypto::ecdsa::{p256, p384};
use vibe_crypto::ed25519;
use vibe_crypto::hash::{Hash, Sha256, Sha384, Sha512};
use vibe_crypto::rsa::{self, RsaHash};

use super::CertError;
use crate::der::{self, Reader};

// OID contents (the bytes after tag and length).
const RSA_ENCRYPTION: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];
const MD2_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x02];
const MD5_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x04];
const SHA1_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x05];
const MGF1: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x08];
const RSA_PSS: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0a];
const SHA256_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b];
const SHA384_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0c];
const SHA512_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0d];
const SHA1_RSA_OIW: &[u8] = &[0x2b, 0x0e, 0x03, 0x02, 0x1d];
const EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
const P256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
const P384: &[u8] = &[0x2b, 0x81, 0x04, 0x00, 0x22];
const ECDSA_SHA1: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x01];
const ECDSA_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02];
const ECDSA_SHA384: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x03];
const ECDSA_SHA512: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x04];
const DSA_SHA1: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x38, 0x04, 0x03];
const ED25519: &[u8] = &[0x2b, 0x65, 0x70];
const SHA256: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01];
const SHA384: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x02];
const SHA512: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x03];

/// TLS 1.3 SignatureScheme code points (RFC 8446 section 4.2.3).
pub mod scheme {
    pub const RSA_PKCS1_SHA256: u16 = 0x0401;
    pub const RSA_PKCS1_SHA384: u16 = 0x0501;
    pub const RSA_PKCS1_SHA512: u16 = 0x0601;
    pub const ECDSA_SECP256R1_SHA256: u16 = 0x0403;
    pub const ECDSA_SECP384R1_SHA384: u16 = 0x0503;
    pub const RSA_PSS_RSAE_SHA256: u16 = 0x0804;
    pub const RSA_PSS_RSAE_SHA384: u16 = 0x0805;
    pub const RSA_PSS_RSAE_SHA512: u16 = 0x0806;
    pub const ED25519: u16 = 0x0807;

    /// Accepted in a TLS 1.3 CertificateVerify, in preference order.
    pub const CERTIFICATE_VERIFY: &[u16] = &[
        ECDSA_SECP256R1_SHA256,
        ECDSA_SECP384R1_SHA384,
        ED25519,
        RSA_PSS_RSAE_SHA256,
        RSA_PSS_RSAE_SHA384,
        RSA_PSS_RSAE_SHA512,
    ];

    /// What the client advertises in `signature_algorithms`: the CertificateVerify schemes
    /// plus `rsa_pkcs1_*`, which in TLS 1.3 refer to certificate signatures only (RFC 8446
    /// section 4.2.3) and which most of the Web PKI still uses.
    pub const SIGNATURE_ALGORITHMS: &[u16] = &[
        ECDSA_SECP256R1_SHA256,
        ECDSA_SECP384R1_SHA384,
        ED25519,
        RSA_PSS_RSAE_SHA256,
        RSA_PSS_RSAE_SHA384,
        RSA_PSS_RSAE_SHA512,
        RSA_PKCS1_SHA256,
        RSA_PKCS1_SHA384,
        RSA_PKCS1_SHA512,
    ];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HashAlg {
    Sha256,
    Sha384,
    Sha512,
}

impl HashAlg {
    fn rsa(self) -> RsaHash {
        match self {
            HashAlg::Sha256 => RsaHash::Sha256,
            HashAlg::Sha384 => RsaHash::Sha384,
            HashAlg::Sha512 => RsaHash::Sha512,
        }
    }

    /// Digest of `msg` in a 64-byte buffer and its length.
    fn digest(self, msg: &[u8]) -> ([u8; 64], usize) {
        let mut out = [0u8; 64];
        let n = match self {
            HashAlg::Sha256 => {
                out[..32].copy_from_slice(&Sha256::digest(msg));
                32
            }
            HashAlg::Sha384 => {
                out[..48].copy_from_slice(&Sha384::digest(msg));
                48
            }
            HashAlg::Sha512 => {
                out.copy_from_slice(&Sha512::digest(msg));
                64
            }
        };
        (out, n)
    }

    fn from_oid(oid: &[u8]) -> Option<HashAlg> {
        match oid {
            SHA256 => Some(HashAlg::Sha256),
            SHA384 => Some(HashAlg::Sha384),
            SHA512 => Some(HashAlg::Sha512),
            _ => None,
        }
    }
}

/// A certificate signature algorithm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SigAlg {
    RsaPkcs1(HashAlg),
    RsaPss(HashAlg),
    Ecdsa(HashAlg),
    Ed25519,
}

/// `AlgorithmIdentifier ::= SEQUENCE { algorithm OID, parameters ANY OPTIONAL }` contents.
fn algorithm_identifier(contents: &[u8]) -> Result<(&[u8], Option<der::Tlv<'_>>), CertError> {
    let mut r = Reader::new(contents);
    let oid = r.read(der::OID).map_err(|_| CertError::BadEncoding)?;
    let params = if r.is_empty() {
        None
    } else {
        Some(r.any().map_err(|_| CertError::BadEncoding)?)
    };
    r.finish().map_err(|_| CertError::BadEncoding)?;
    Ok((oid, params))
}

fn is_null(p: Option<der::Tlv<'_>>) -> bool {
    matches!(p, Some(t) if t.tag == der::NULL && t.value.is_empty())
}

/// A hash AlgorithmIdentifier inside PSS parameters: NULL or absent parameters.
fn pss_hash(contents: &[u8]) -> Result<HashAlg, CertError> {
    let (oid, params) = algorithm_identifier(contents)?;
    if params.is_some() && !is_null(params) {
        return Err(CertError::BadEncoding);
    }
    HashAlg::from_oid(oid).ok_or(CertError::UnsupportedAlgorithm)
}

/// `RSASSA-PSS-params` (RFC 4055 section 3.1) restricted to the TLS 1.3 profile.
fn pss_params(p: Option<der::Tlv<'_>>) -> Result<HashAlg, CertError> {
    let p = p.ok_or(CertError::UnsupportedAlgorithm)?; // all defaults: SHA-1
    if p.tag != der::SEQUENCE {
        return Err(CertError::BadEncoding);
    }
    let bad = |_| CertError::BadEncoding;
    let mut r = Reader::new(p.value);
    let mut h = Reader::new(r.read(der::context(0)).map_err(bad)?);
    let hash_ai = h.read(der::SEQUENCE).map_err(bad)?;
    h.finish().map_err(bad)?;
    let hash = pss_hash(hash_ai)?;
    let mut m = Reader::new(r.read(der::context(1)).map_err(bad)?);
    let mgf_ai = m.read(der::SEQUENCE).map_err(bad)?;
    m.finish().map_err(bad)?;
    let (mgf, mgf_params) = algorithm_identifier(mgf_ai)?;
    if mgf != MGF1 {
        return Err(CertError::UnsupportedAlgorithm);
    }
    let mgf_params = mgf_params.ok_or(CertError::BadEncoding)?;
    if mgf_params.tag != der::SEQUENCE || pss_hash(mgf_params.value)? != hash {
        return Err(CertError::UnsupportedAlgorithm);
    }
    let mut salt = Reader::new(r.read(der::context(2)).map_err(bad)?);
    let salt_len = salt.small_unsigned().map_err(bad)?;
    salt.finish().map_err(bad)?;
    if salt_len as usize != hash.rsa().output_len() {
        return Err(CertError::UnsupportedAlgorithm);
    }
    // trailerField: DEFAULT 1 must be absent in DER; anything else is not RFC 4055's.
    r.finish().map_err(bad)?;
    Ok(hash)
}

/// Classifies a certificate's signature AlgorithmIdentifier (the SEQUENCE contents).
pub fn signature_algorithm(contents: &[u8]) -> Result<SigAlg, CertError> {
    let (oid, params) = algorithm_identifier(contents)?;
    let rsa = |h| {
        // NULL or absent (RFC 4055 section 5, module docs).
        if params.is_none() || is_null(params) {
            Ok(SigAlg::RsaPkcs1(h))
        } else {
            Err(CertError::BadEncoding)
        }
    };
    let ec = |h| {
        if params.is_none() {
            Ok(SigAlg::Ecdsa(h))
        } else {
            Err(CertError::BadEncoding)
        }
    };
    match oid {
        SHA256_RSA => rsa(HashAlg::Sha256),
        SHA384_RSA => rsa(HashAlg::Sha384),
        SHA512_RSA => rsa(HashAlg::Sha512),
        RSA_PSS => Ok(SigAlg::RsaPss(pss_params(params)?)),
        ECDSA_SHA256 => ec(HashAlg::Sha256),
        ECDSA_SHA384 => ec(HashAlg::Sha384),
        ECDSA_SHA512 => ec(HashAlg::Sha512),
        ED25519 if params.is_none() => Ok(SigAlg::Ed25519),
        ED25519 => Err(CertError::BadEncoding),
        MD2_RSA | MD5_RSA | SHA1_RSA | SHA1_RSA_OIW | ECDSA_SHA1 | DSA_SHA1 => {
            Err(CertError::WeakAlgorithm)
        }
        _ => Err(CertError::UnsupportedAlgorithm),
    }
}

/// A decoded, validated public key (borrowing the certificate's bytes).
#[derive(Clone, Copy, Debug)]
pub enum PublicKey<'a> {
    /// Magnitudes of n and e (no sign byte).
    Rsa {
        n: &'a [u8],
        e: &'a [u8],
    },
    P256(&'a [u8]),
    P384(&'a [u8]),
    Ed25519(&'a [u8; 32]),
}

fn bit_len(m: &[u8]) -> usize {
    match m.first() {
        Some(&b) => m.len() * 8 - b.leading_zeros() as usize,
        None => 0,
    }
}

/// Decodes `SubjectPublicKeyInfo` (the whole TLV) and validates the key: RSA size and
/// exponent, the point on its curve, the Ed25519 encoding.
pub fn public_key(spki: &[u8]) -> Result<PublicKey<'_>, CertError> {
    let bad = |_| CertError::BadEncoding;
    let mut outer = Reader::new(spki);
    let mut r = outer.sequence().map_err(bad)?;
    outer.finish().map_err(bad)?;
    let (oid, params) = algorithm_identifier(r.read(der::SEQUENCE).map_err(bad)?)?;
    let key = r.bit_string_octets().map_err(bad)?;
    r.finish().map_err(bad)?;
    match oid {
        RSA_ENCRYPTION => {
            if !is_null(params) {
                return Err(CertError::BadEncoding);
            }
            let mut kr = Reader::new(key);
            let mut seq = kr.sequence().map_err(bad)?;
            kr.finish().map_err(bad)?;
            let n = seq.unsigned_integer().map_err(bad)?;
            let e = seq.unsigned_integer().map_err(bad)?;
            seq.finish().map_err(bad)?;
            let bits = bit_len(n);
            if bits < rsa::MIN_BITS {
                return Err(CertError::WeakKey);
            }
            if bits > rsa::MAX_BITS {
                return Err(CertError::UnsupportedAlgorithm);
            }
            // The cheap checks of rsa::PublicKey::from_components, without building the
            // 2 KiB key here (that happens when it verifies).
            let e_ok = !e.is_empty()
                && e.len() <= 4
                && e[e.len() - 1] & 1 == 1
                && e.iter().fold(0u64, |a, &b| (a << 8) | b as u64) >= 3;
            if !e_ok || n[n.len() - 1] & 1 == 0 {
                return Err(CertError::BadEncoding);
            }
            Ok(PublicKey::Rsa { n, e })
        }
        EC_PUBLIC_KEY => {
            let curve = match params {
                Some(t) if t.tag == der::OID => t.value,
                _ => return Err(CertError::UnsupportedAlgorithm), // implicit/explicit curves
            };
            match curve {
                P256 => {
                    p256::VerifyingKey::from_sec1_bytes(key).map_err(|_| CertError::BadEncoding)?;
                    Ok(PublicKey::P256(key))
                }
                P384 => {
                    p384::VerifyingKey::from_sec1_bytes(key).map_err(|_| CertError::BadEncoding)?;
                    Ok(PublicKey::P384(key))
                }
                _ => Err(CertError::UnsupportedAlgorithm),
            }
        }
        ED25519 => {
            if params.is_some() {
                return Err(CertError::BadEncoding);
            }
            let k: &[u8; 32] = key.try_into().map_err(|_| CertError::BadEncoding)?;
            ed25519::VerifyingKey::from_bytes(k).map_err(|_| CertError::BadEncoding)?;
            Ok(PublicKey::Ed25519(k))
        }
        _ => Err(CertError::UnsupportedAlgorithm),
    }
}

fn rsa_key(n: &[u8], e: &[u8]) -> Result<rsa::PublicKey, CertError> {
    rsa::PublicKey::from_components(n, e).map_err(|_| CertError::BadEncoding)
}

fn ecdsa(key: &PublicKey<'_>, h: HashAlg, msg: &[u8], sig: &[u8]) -> Result<(), CertError> {
    let (d, n) = h.digest(msg);
    let ok = match *key {
        PublicKey::P256(k) => {
            let k = p256::VerifyingKey::from_sec1_bytes(k).map_err(|_| CertError::BadEncoding)?;
            p256::Signature::from_der(sig).and_then(|s| k.verify_digest_vartime(&d[..n], &s))
        }
        PublicKey::P384(k) => {
            let k = p384::VerifyingKey::from_sec1_bytes(k).map_err(|_| CertError::BadEncoding)?;
            p384::Signature::from_der(sig).and_then(|s| k.verify_digest_vartime(&d[..n], &s))
        }
        _ => return Err(CertError::BadSignature),
    };
    ok.map_err(|_| CertError::BadSignature)
}

fn ed25519_verify(key: &[u8; 32], msg: &[u8], sig: &[u8]) -> Result<(), CertError> {
    let k = ed25519::VerifyingKey::from_bytes(key).map_err(|_| CertError::BadEncoding)?;
    let s: &[u8; 64] = sig.try_into().map_err(|_| CertError::BadSignature)?;
    k.verify_vartime(msg, &ed25519::Signature::from_bytes(s))
        .map_err(|_| CertError::BadSignature)
}

/// Checks a certificate signature: `sig` by `key` over `msg` with `alg`. A key of the wrong
/// type for the algorithm cannot have made the signature: [`CertError::BadSignature`].
pub fn verify_signature(
    key: &PublicKey<'_>,
    alg: SigAlg,
    msg: &[u8],
    sig: &[u8],
) -> Result<(), CertError> {
    match (alg, key) {
        (SigAlg::RsaPkcs1(h), PublicKey::Rsa { n, e }) => {
            let (d, len) = h.digest(msg);
            rsa_key(n, e)?
                .verify_pkcs1v15_vartime(h.rsa(), &d[..len], sig)
                .map_err(|_| CertError::BadSignature)
        }
        (SigAlg::RsaPss(h), PublicKey::Rsa { n, e }) => {
            let (d, len) = h.digest(msg);
            rsa_key(n, e)?
                .verify_pss_vartime(h.rsa(), &d[..len], sig)
                .map_err(|_| CertError::BadSignature)
        }
        (SigAlg::Ecdsa(h), _) => ecdsa(key, h, msg, sig),
        (SigAlg::Ed25519, PublicKey::Ed25519(k)) => ed25519_verify(k, msg, sig),
        _ => Err(CertError::BadSignature),
    }
}

/// The server's validated public key (owned: it outlives the Certificate message).
#[derive(Clone, Debug)]
pub struct ServerKey {
    kind: KeyKind,
    /// The key bytes: the SEC 1 point, the Ed25519 key, or n then e for RSA.
    bytes: Vec<u8>,
    rsa_n_len: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyKind {
    Rsa,
    P256,
    P384,
    Ed25519,
}

impl ServerKey {
    pub(crate) fn from_key(k: &PublicKey<'_>) -> ServerKey {
        let (kind, bytes, rsa_n_len) = match *k {
            PublicKey::Rsa { n, e } => {
                let mut b = Vec::with_capacity(n.len() + e.len());
                b.extend_from_slice(n);
                b.extend_from_slice(e);
                (KeyKind::Rsa, b, n.len())
            }
            PublicKey::P256(p) => (KeyKind::P256, p.to_vec(), 0),
            PublicKey::P384(p) => (KeyKind::P384, p.to_vec(), 0),
            PublicKey::Ed25519(p) => (KeyKind::Ed25519, p.to_vec(), 0),
        };
        ServerKey {
            kind,
            bytes,
            rsa_n_len,
        }
    }

    /// TLS 1.3 CertificateVerify check (RFC 8446 section 4.4.3): `scheme` must be one of
    /// [`scheme::CERTIFICATE_VERIFY`] and match the key (P-256 with
    /// `ecdsa_secp256r1_sha256` only, P-384 with `ecdsa_secp384r1_sha384` only, an
    /// `rsaEncryption` key with `rsa_pss_rsae_*`, Ed25519 with `ed25519`), else
    /// [`CertError::SchemeMismatch`]; a signature that does not verify is
    /// [`CertError::BadSignature`].
    pub fn verify_tls13(
        &self,
        scheme: u16,
        message: &[u8],
        signature: &[u8],
    ) -> Result<(), CertError> {
        let key = match self.kind {
            KeyKind::Rsa => {
                let (n, e) = self.bytes.split_at(self.rsa_n_len);
                PublicKey::Rsa { n, e }
            }
            KeyKind::P256 => PublicKey::P256(&self.bytes),
            KeyKind::P384 => PublicKey::P384(&self.bytes),
            KeyKind::Ed25519 => PublicKey::Ed25519(
                self.bytes
                    .as_slice()
                    .try_into()
                    .map_err(|_| CertError::BadEncoding)?,
            ),
        };
        let alg = match (scheme, self.kind) {
            (scheme::ECDSA_SECP256R1_SHA256, KeyKind::P256) => SigAlg::Ecdsa(HashAlg::Sha256),
            (scheme::ECDSA_SECP384R1_SHA384, KeyKind::P384) => SigAlg::Ecdsa(HashAlg::Sha384),
            (scheme::RSA_PSS_RSAE_SHA256, KeyKind::Rsa) => SigAlg::RsaPss(HashAlg::Sha256),
            (scheme::RSA_PSS_RSAE_SHA384, KeyKind::Rsa) => SigAlg::RsaPss(HashAlg::Sha384),
            (scheme::RSA_PSS_RSAE_SHA512, KeyKind::Rsa) => SigAlg::RsaPss(HashAlg::Sha512),
            (scheme::ED25519, KeyKind::Ed25519) => SigAlg::Ed25519,
            _ => return Err(CertError::SchemeMismatch),
        };
        verify_signature(&key, alg, message, signature)
    }

    /// The key type, for logs (`"RSA-2048"`, `"P-256"`, ...).
    pub fn describe(&self) -> (&'static str, usize) {
        match self.kind {
            KeyKind::Rsa => ("RSA", bit_len(&self.bytes[..self.rsa_n_len])),
            KeyKind::P256 => ("P-256", 256),
            KeyKind::P384 => ("P-384", 384),
            KeyKind::Ed25519 => ("Ed25519", 255),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn tlv(tag: u8, v: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        if v.len() < 128 {
            out.push(v.len() as u8);
        } else if v.len() < 256 {
            out.extend_from_slice(&[0x81, v.len() as u8]);
        } else {
            out.extend_from_slice(&[0x82, (v.len() >> 8) as u8, v.len() as u8]);
        }
        out.extend_from_slice(v);
        out
    }

    fn seq(parts: &[&[u8]]) -> Vec<u8> {
        tlv(der::SEQUENCE, &parts.concat())
    }

    fn spki(alg: &[u8], key: &[u8]) -> Vec<u8> {
        let mut bits = vec![0u8];
        bits.extend_from_slice(key);
        seq(&[alg, &tlv(der::BIT_STRING, &bits)])
    }

    fn rsa_spki(n: &[u8], e: &[u8], params: &[u8]) -> Vec<u8> {
        let alg = seq(&[&tlv(der::OID, RSA_ENCRYPTION), params]);
        let key = seq(&[&tlv(der::INTEGER, n), &tlv(der::INTEGER, e)]);
        spki(&alg, &key)
    }

    /// A modulus of `bits` bits (odd), as a DER INTEGER's contents.
    fn modulus(bits: usize, odd: bool) -> Vec<u8> {
        let mut n = vec![0xffu8; bits.div_ceil(8)];
        let top = bits % 8;
        if top != 0 {
            n[0] = (1u8 << top) - 1;
        }
        let last = n.len() - 1;
        n[last] = if odd { 0x01 } else { 0x02 };
        if n[0] & 0x80 != 0 {
            n.insert(0, 0);
        }
        n
    }

    const NULL: &[u8] = &[0x05, 0x00];

    #[test]
    fn rsa_keys() {
        let ok = rsa_spki(&modulus(2048, true), &[1, 0, 1], NULL);
        assert!(matches!(public_key(&ok), Ok(PublicKey::Rsa { .. })));
        let check = |n: &[u8], e: &[u8], p: &[u8]| public_key(&rsa_spki(n, e, p)).err();
        assert_eq!(
            check(&modulus(2047, true), &[1, 0, 1], NULL),
            Some(CertError::WeakKey)
        );
        assert_eq!(check(&modulus(8192, true), &[3], NULL), None);
        assert_eq!(
            check(&modulus(8200, true), &[3], NULL),
            Some(CertError::UnsupportedAlgorithm)
        );
        assert_eq!(
            check(&modulus(2048, false), &[3], NULL),
            Some(CertError::BadEncoding)
        );
        for bad_e in [&[1u8][..], &[2], &[1, 0, 0], &[1, 0, 0, 0, 1], &[0]] {
            assert_eq!(
                check(&modulus(2048, true), bad_e, NULL),
                Some(CertError::BadEncoding),
                "{bad_e:?}"
            );
        }
        // Parameters must be NULL.
        assert_eq!(
            check(&modulus(2048, true), &[3], &[]),
            Some(CertError::BadEncoding)
        );
        // Negative modulus, non-minimal exponent.
        let mut neg = modulus(2048, true);
        neg.remove(0);
        assert_eq!(check(&neg, &[3], NULL), Some(CertError::BadEncoding));
        assert_eq!(
            check(&modulus(2048, true), &[0, 3], NULL),
            Some(CertError::BadEncoding)
        );
        // Trailing data after the key, a non-zero unused-bits count.
        let mut t = rsa_spki(&modulus(2048, true), &[3], NULL);
        t.push(0);
        assert_eq!(public_key(&t).err(), Some(CertError::BadEncoding));
    }

    #[test]
    fn ec_and_ed25519_keys() {
        let gen256 = [
            "046b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296",
            "4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5",
        ]
        .concat();
        let g: Vec<u8> = (0..gen256.len() / 2)
            .map(|i| u8::from_str_radix(&gen256[2 * i..2 * i + 2], 16).unwrap())
            .collect();
        let ec_alg = |curve: &[u8]| seq(&[&tlv(der::OID, EC_PUBLIC_KEY), &tlv(der::OID, curve)]);
        assert!(matches!(
            public_key(&spki(&ec_alg(P256), &g)),
            Ok(PublicKey::P256(_))
        ));
        // The P-256 generator is not a P-384 point; an off-curve point; compressed form.
        assert_eq!(
            public_key(&spki(&ec_alg(P384), &g)).err(),
            Some(CertError::BadEncoding)
        );
        let mut off = g.clone();
        off[64] ^= 1;
        assert_eq!(
            public_key(&spki(&ec_alg(P256), &off)).err(),
            Some(CertError::BadEncoding)
        );
        let mut comp = g[..33].to_vec();
        comp[0] = 0x03;
        assert_eq!(
            public_key(&spki(&ec_alg(P256), &comp)).err(),
            Some(CertError::BadEncoding)
        );
        // P-521, explicit parameters.
        let p521 = [0x2b, 0x81, 0x04, 0x00, 0x23];
        assert_eq!(
            public_key(&spki(&ec_alg(&p521), &g)).err(),
            Some(CertError::UnsupportedAlgorithm)
        );
        let explicit = seq(&[&tlv(der::OID, EC_PUBLIC_KEY), &seq(&[&[2, 1, 1]])]);
        assert_eq!(
            public_key(&spki(&explicit, &g)).err(),
            Some(CertError::UnsupportedAlgorithm)
        );
        // Ed25519: 32 bytes, no parameters, a valid point (the base point's encoding).
        let mut b = [0x66u8; 32];
        b[0] = 0x58;
        let ed = seq(&[&tlv(der::OID, ED25519)]);
        assert!(matches!(
            public_key(&spki(&ed, &b)),
            Ok(PublicKey::Ed25519(_))
        ));
        assert_eq!(
            public_key(&spki(&ed, &b[..31])).err(),
            Some(CertError::BadEncoding)
        );
        let ed_null = seq(&[&tlv(der::OID, ED25519), NULL]);
        assert_eq!(
            public_key(&spki(&ed_null, &b)).err(),
            Some(CertError::BadEncoding)
        );
        // A small-order point (the identity) is refused by vibe-crypto.
        let mut id = [0u8; 32];
        id[0] = 1;
        assert_eq!(
            public_key(&spki(&ed, &id)).err(),
            Some(CertError::BadEncoding)
        );
        // Unknown key algorithm (DSA).
        let dsa = seq(&[&tlv(der::OID, &[0x2a, 0x86, 0x48, 0xce, 0x38, 0x04, 0x01])]);
        assert_eq!(
            public_key(&spki(&dsa, &b)).err(),
            Some(CertError::UnsupportedAlgorithm)
        );
    }

    #[test]
    fn signature_algorithms() {
        let ai = |oid: &[u8], p: &[u8]| [tlv(der::OID, oid), p.to_vec()].concat();
        assert_eq!(
            signature_algorithm(&ai(SHA256_RSA, NULL)),
            Ok(SigAlg::RsaPkcs1(HashAlg::Sha256))
        );
        // Absent parameters are accepted (RFC 4055 section 5); anything but NULL is not.
        for oid in [SHA256_RSA, SHA384_RSA, SHA512_RSA] {
            assert!(matches!(
                signature_algorithm(&ai(oid, &[])),
                Ok(SigAlg::RsaPkcs1(_))
            ));
            for bad in [&[0x02, 0x01, 0x00][..], &[0x05, 0x01, 0x00], &[0x30, 0x00]] {
                assert_eq!(
                    signature_algorithm(&ai(oid, bad)),
                    Err(CertError::BadEncoding)
                );
            }
            assert_eq!(
                signature_algorithm(&[ai(oid, NULL), NULL.to_vec()].concat()),
                Err(CertError::BadEncoding)
            );
        }
        assert_eq!(
            signature_algorithm(&ai(SHA1_RSA, NULL)),
            Err(CertError::WeakAlgorithm)
        );
        assert_eq!(
            signature_algorithm(&ai(SHA1_RSA_OIW, NULL)),
            Err(CertError::WeakAlgorithm)
        );
        assert_eq!(
            signature_algorithm(&ai(DSA_SHA1, &[])),
            Err(CertError::WeakAlgorithm)
        );
        assert_eq!(
            signature_algorithm(&ai(MD2_RSA, NULL)),
            Err(CertError::WeakAlgorithm)
        );
        assert_eq!(
            signature_algorithm(&ai(ECDSA_SHA512, &[])),
            Ok(SigAlg::Ecdsa(HashAlg::Sha512))
        );
        assert_eq!(
            signature_algorithm(&ai(ECDSA_SHA256, NULL)),
            Err(CertError::BadEncoding)
        );
        assert_eq!(signature_algorithm(&ai(ED25519, &[])), Ok(SigAlg::Ed25519));
        // Two parameters, trailing garbage.
        assert_eq!(
            signature_algorithm(&[ai(SHA256_RSA, NULL), NULL.to_vec()].concat()),
            Err(CertError::BadEncoding)
        );
        // PSS with SHA-512 and its exact parameters; MGF1 parameters missing.
        let h = seq(&[&tlv(der::OID, SHA512), NULL]);
        let mgf = seq(&[&tlv(der::OID, MGF1), &h]);
        let params = |mgf: &[u8], salt: u8| {
            seq(&[
                &tlv(der::context(0), &h),
                &tlv(der::context(1), mgf),
                &tlv(der::context(2), &[2, 1, salt]),
            ])
        };
        assert_eq!(
            signature_algorithm(&ai(RSA_PSS, &params(&mgf, 64))),
            Ok(SigAlg::RsaPss(HashAlg::Sha512))
        );
        assert_eq!(
            signature_algorithm(&ai(RSA_PSS, &params(&mgf, 32))),
            Err(CertError::UnsupportedAlgorithm)
        );
        let bare_mgf = seq(&[&tlv(der::OID, MGF1)]);
        assert_eq!(
            signature_algorithm(&ai(RSA_PSS, &params(&bare_mgf, 64))),
            Err(CertError::BadEncoding)
        );
        let not_mgf1 = seq(&[&tlv(der::OID, SHA512), &h]);
        assert_eq!(
            signature_algorithm(&ai(RSA_PSS, &params(&not_mgf1, 64))),
            Err(CertError::UnsupportedAlgorithm)
        );
        // Hash parameters other than NULL/absent.
        let h_bad = seq(&[&tlv(der::OID, SHA512), &[2, 1, 0]]);
        let p = seq(&[
            &tlv(der::context(0), &h_bad),
            &tlv(der::context(1), &mgf),
            &tlv(der::context(2), &[2, 1, 64]),
        ]);
        assert_eq!(
            signature_algorithm(&ai(RSA_PSS, &p)),
            Err(CertError::BadEncoding)
        );
    }

    #[test]
    fn key_type_mismatch_is_a_bad_signature() {
        let b = [0x66u8; 32];
        let ed = PublicKey::Ed25519(&b);
        for alg in [
            SigAlg::RsaPkcs1(HashAlg::Sha256),
            SigAlg::RsaPss(HashAlg::Sha256),
            SigAlg::Ecdsa(HashAlg::Sha256),
        ] {
            assert_eq!(
                verify_signature(&ed, alg, b"m", &[0; 64]),
                Err(CertError::BadSignature)
            );
        }
    }
}
