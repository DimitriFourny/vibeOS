//! Certificate parsing (RFC 5280 section 4.1) into a borrowed view.
//!
//! What parsing enforces (beyond strict DER, see [`crate::der`]):
//! * at most [`MAX_CERT_LEN`] bytes, exactly one `Certificate` with nothing after it;
//! * version v1 or v3 (`[0] EXPLICIT`, the DEFAULT v1 never encoded explicitly; v2 is
//!   refused — it exists only for unique identifiers nobody uses), extensions only in v3
//!   (RFC 5280 4.1.2.1); the unique identifiers are skipped;
//! * the serial number a minimal INTEGER of at most 20 content octets plus a sign octet
//!   (RFC 5280 4.1.2.2 limits it to 20 octets; webpki allows the same). A negative or zero
//!   serial is tolerated as Go and OpenSSL do: CAs issued some, and nothing here depends on
//!   it;
//! * the outer signatureAlgorithm byte-identical to the TBS `signature` field (RFC 5280
//!   4.1.1.2; webpki, Go);
//! * validity times well-formed ([`super::time`]);
//! * extensions: a non-empty list of at most [`MAX_EXTENSIONS`], no extension twice (RFC 5280
//!   4.2), `critical` absent, TRUE or an explicit FALSE. An explicit FALSE is the DEFAULT,
//!   which DER forbids encoding (X.690 11.5), but real CAs issued such certificates and the
//!   value is unambiguous, so it is accepted as non-critical — the one tolerance of BER here,
//!   with basicConstraints' explicit `cA FALSE` (read as "not a CA"), as OpenSSL, Go and
//!   Chromium accept them (RFC 5280 4.2: the field means "not critical" either way). Every
//!   other DEFAULT (an explicit v1 version, a PSS trailerField of 1) stays refused. The
//!   recognised extensions are decoded:
//!   basicConstraints, keyUsage, extKeyUsage, subjectAltName, nameConstraints. Other known
//!   non-critical extensions (key identifiers, CRL distribution points, AIA, certificate
//!   policies, SCTs...) are ignored; any **critical** extension not in the recognised list
//!   is kept as a flag and refuses the certificate where it is used
//!   ([`super::CertError::UnknownCriticalExtension`], RFC 5280 4.2).
//!
//! The subject public key and the signature algorithm are kept undecoded until a path uses
//! them, so an unrelated certificate with an algorithm we do not implement does not break
//! parsing. Names (issuer, subject) are opaque DER and compared byte for byte, as webpki
//! and Go do (RFC 5280 7.1's normalisation is not attempted).

use super::CertError;
use super::time;
use crate::der::{self, Reader};

pub const MAX_CERT_LEN: usize = 16 * 1024;
/// A bound on work and memory, not a protocol rule (webpki, Go and Chromium have none; real
/// certificates carry about ten); certificates are also bounded by [`MAX_CERT_LEN`].
pub const MAX_EXTENSIONS: usize = 128;

const BASIC_CONSTRAINTS: &[u8] = &[0x55, 0x1d, 0x13];
const KEY_USAGE: &[u8] = &[0x55, 0x1d, 0x0f];
const EXT_KEY_USAGE: &[u8] = &[0x55, 0x1d, 0x25];
const SUBJECT_ALT_NAME: &[u8] = &[0x55, 0x1d, 0x11];
const NAME_CONSTRAINTS: &[u8] = &[0x55, 0x1d, 0x1e];
const SERVER_AUTH: &[u8] = &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01];
/// anyExtendedKeyUsage, 2.5.29.37.0 (RFC 5280 4.2.1.12).
const ANY_EKU: &[u8] = &[0x55, 0x1d, 0x25, 0x00];

/// keyUsage bits (RFC 5280 4.2.1.3).
pub const KU_DIGITAL_SIGNATURE: u16 = 1 << 0;
pub const KU_KEY_CERT_SIGN: u16 = 1 << 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BasicConstraints {
    pub ca: bool,
    pub path_len: Option<u64>,
}

/// A parsed certificate borrowing its DER.
#[derive(Clone, Copy, Debug)]
pub struct Cert<'a> {
    pub der: &'a [u8],
    /// The signed bytes (the whole TBSCertificate TLV).
    pub tbs: &'a [u8],
    /// Contents of the signature AlgorithmIdentifier SEQUENCE.
    pub sig_alg: &'a [u8],
    /// The signature value (BIT STRING contents after the unused-bits byte).
    pub signature: &'a [u8],
    pub version: u8,
    /// Issuer and subject Names as whole TLVs.
    pub issuer: &'a [u8],
    pub subject: &'a [u8],
    pub not_before: i64,
    pub not_after: i64,
    /// The whole SubjectPublicKeyInfo TLV.
    pub spki: &'a [u8],
    pub basic_constraints: Option<BasicConstraints>,
    pub key_usage: Option<u16>,
    /// extKeyUsage present: whether it lists id-kp-serverAuth.
    pub eku_server_auth: Option<bool>,
    /// The extKeyUsage list contains anyExtendedKeyUsage.
    pub eku_any: bool,
    /// Contents of the subjectAltName GeneralNames SEQUENCE.
    pub san: Option<&'a [u8]>,
    /// Contents of the NameConstraints SEQUENCE.
    pub name_constraints: Option<&'a [u8]>,
    pub unknown_critical: bool,
}

fn bad<T>(_: T) -> CertError {
    CertError::BadEncoding
}

impl<'a> Cert<'a> {
    pub fn parse(input: &'a [u8]) -> Result<Cert<'a>, CertError> {
        if input.len() > MAX_CERT_LEN {
            return Err(CertError::BadEncoding);
        }
        let mut top = Reader::new(input);
        let mut cert = top.sequence().map_err(bad)?;
        top.finish().map_err(bad)?;
        let tbs = cert.tlv(der::SEQUENCE).map_err(bad)?;
        let sig_alg = cert.read(der::SEQUENCE).map_err(bad)?;
        let signature = cert.bit_string_octets().map_err(bad)?;
        cert.finish().map_err(bad)?;

        let mut t = Reader::new(tbs.value);
        let version = match t.optional(der::context(0)).map_err(bad)? {
            None => 1,
            Some(v) => {
                let mut vr = Reader::new(v);
                let n = vr.small_unsigned().map_err(bad)?;
                vr.finish().map_err(bad)?;
                if n != 2 {
                    return Err(CertError::BadEncoding); // explicit v1 (a DEFAULT) or v2
                }
                3
            }
        };
        let serial = t.read(der::INTEGER).map_err(bad)?;
        let serial_ok = der::integer_is_minimal(serial)
            && (serial.len() <= 20 || (serial.len() == 21 && serial[0] == 0));
        if !serial_ok {
            return Err(CertError::BadEncoding);
        }
        if t.read(der::SEQUENCE).map_err(bad)? != sig_alg {
            return Err(CertError::BadEncoding);
        }
        let issuer = t.tlv(der::SEQUENCE).map_err(bad)?.raw;
        let mut validity = t.sequence().map_err(bad)?;
        let nb = validity.any().map_err(bad)?;
        let na = validity.any().map_err(bad)?;
        validity.finish().map_err(bad)?;
        let not_before = time::parse(nb.tag, nb.value).map_err(bad)?;
        let not_after = time::parse(na.tag, na.value).map_err(bad)?;
        let subject = t.tlv(der::SEQUENCE).map_err(bad)?.raw;
        let spki = t.tlv(der::SEQUENCE).map_err(bad)?.raw;
        let mut c = Cert {
            der: input,
            tbs: tbs.raw,
            sig_alg,
            signature,
            version,
            issuer,
            subject,
            not_before,
            not_after,
            spki,
            basic_constraints: None,
            key_usage: None,
            eku_server_auth: None,
            eku_any: false,
            san: None,
            name_constraints: None,
            unknown_critical: false,
        };
        // issuerUniqueID [1], subjectUniqueID [2] (IMPLICIT BIT STRING): skipped.
        for n in [1, 2] {
            if t.peek_tag() == Some(der::context_primitive(n)) {
                if version != 3 {
                    return Err(CertError::BadEncoding);
                }
                t.any().map_err(bad)?;
            }
        }
        if let Some(exts) = t.optional(der::context(3)).map_err(bad)? {
            if version != 3 {
                return Err(CertError::BadEncoding);
            }
            let mut er = Reader::new(exts);
            let list = er.read(der::SEQUENCE).map_err(bad)?;
            er.finish().map_err(bad)?;
            c.extensions(list)?;
        }
        t.finish().map_err(bad)?;
        Ok(c)
    }

    fn extensions(&mut self, list: &'a [u8]) -> Result<(), CertError> {
        let mut r = Reader::new(list);
        let mut seen: [&[u8]; MAX_EXTENSIONS] = [&[]; MAX_EXTENSIONS];
        let mut count = 0;
        if r.is_empty() {
            return Err(CertError::BadEncoding); // SIZE (1..MAX)
        }
        while !r.is_empty() {
            let mut e = r.sequence().map_err(bad)?;
            let oid = e.read(der::OID).map_err(bad)?;
            // `critical BOOLEAN DEFAULT FALSE`: an explicit FALSE is tolerated (module docs).
            let critical = if e.peek_tag() == Some(der::BOOLEAN) {
                e.boolean().map_err(bad)?
            } else {
                false
            };
            let value = e.read(der::OCTET_STRING).map_err(bad)?;
            e.finish().map_err(bad)?;
            if count == MAX_EXTENSIONS || oid.is_empty() {
                return Err(CertError::BadEncoding);
            }
            if seen[..count].contains(&oid) {
                return Err(CertError::BadEncoding);
            }
            seen[count] = oid;
            count += 1;
            match oid {
                BASIC_CONSTRAINTS => self.basic_constraints = Some(basic_constraints(value)?),
                KEY_USAGE => {
                    let bits = der::named_bits(single(value, der::BIT_STRING)?).map_err(bad)?;
                    if bits == 0 {
                        return Err(CertError::BadEncoding);
                    }
                    self.key_usage = Some(bits);
                }
                EXT_KEY_USAGE => {
                    let mut l = Reader::new(single(value, der::SEQUENCE)?);
                    if l.is_empty() {
                        return Err(CertError::BadEncoding);
                    }
                    let mut server = false;
                    while !l.is_empty() {
                        let purpose = l.read(der::OID).map_err(bad)?;
                        server |= purpose == SERVER_AUTH;
                        self.eku_any |= purpose == ANY_EKU;
                    }
                    self.eku_server_auth = Some(server);
                }
                SUBJECT_ALT_NAME => {
                    let names = single(value, der::SEQUENCE)?;
                    if names.is_empty() {
                        return Err(CertError::BadEncoding);
                    }
                    super::name::check_general_names(names)?;
                    self.san = Some(names);
                }
                NAME_CONSTRAINTS => self.name_constraints = Some(single(value, der::SEQUENCE)?),
                _ if critical => self.unknown_critical = true,
                _ => {}
            }
        }
        Ok(())
    }

    /// Issued by itself (issuer = subject), for pathLenConstraint counting.
    pub fn self_issued(&self) -> bool {
        self.issuer == self.subject
    }

    /// Whether this certificate may issue others when a user trusts it: basicConstraints
    /// with cA TRUE, keyCertSign if keyUsage is present, and an extKeyUsage that is absent
    /// or allows serverAuth (serverAuth or anyExtendedKeyUsage) — see [`crate::roots`].
    pub fn may_issue(&self) -> bool {
        self.is_ca()
            && self.key_usage.is_none_or(|k| k & KU_KEY_CERT_SIGN != 0)
            && (self.eku_server_auth != Some(false) || self.eku_any)
    }

    pub fn is_ca(&self) -> bool {
        matches!(
            self.basic_constraints,
            Some(BasicConstraints { ca: true, .. })
        )
    }
}

/// An extension value that is exactly one TLV with `tag`: its contents.
fn single(value: &[u8], tag: u8) -> Result<&[u8], CertError> {
    let mut r = Reader::new(value);
    let v = r.read(tag).map_err(bad)?;
    r.finish().map_err(bad)?;
    Ok(v)
}

fn basic_constraints(value: &[u8]) -> Result<BasicConstraints, CertError> {
    let mut r = Reader::new(single(value, der::SEQUENCE)?);
    // `cA BOOLEAN DEFAULT FALSE`: an explicit FALSE is tolerated as "not a CA" (module docs).
    let ca = if r.peek_tag() == Some(der::BOOLEAN) {
        r.boolean().map_err(bad)?
    } else {
        false
    };
    let path_len = if r.is_empty() {
        None
    } else {
        Some(r.small_unsigned().map_err(bad)?)
    };
    r.finish().map_err(bad)?;
    Ok(BasicConstraints { ca, path_len })
}

/// The subject Name (whole DER TLV) of a certificate, if it parses.
pub fn subject_of(der: &[u8]) -> Option<&[u8]> {
    Cert::parse(der).ok().map(|c| c.subject)
}
