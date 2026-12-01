//! The root store: trust anchors in a compact file built at image-build time, plus the
//! roots a user adds.
//!
//! # File format (`/etc/ssl/roots.bin`), version 1, little-endian
//!
//! ```text
//! 0   magic    "VIBEROOT"
//! 8   version  u32 = 1
//! 12  count    u32 (at most MAX_ROOTS)
//! 16  index    count x { subject_off u32, subject_len u32, cert_off u32, cert_len u32 }
//!              sorted by the subject bytes (ties: by certificate bytes)
//! ..  blobs    the certificates' DER, back to back
//! ```
//!
//! Offsets are from the start of the file; each subject (the DER `Name`, tag and length
//! included) lies inside its certificate. Loading ([`RootStore::from_static`]) checks the
//! header, every range and the index order in one pass without parsing a certificate, so a
//! process pays nothing for the roots it never uses; a lookup is a binary search on the
//! subject, and only the matching certificates are parsed (by the path builder). The image's
//! file is mapped zero-copy. [`build_file`] (run by `xtask` on the host) keeps only
//! certificates this library parses and whose key it can use, drops duplicates, and sorts.
//!
//! # What may issue
//!
//! * **System roots** (the file, built from the build host's CA bundle): every entry is an
//!   anchor, RFC 5280's trust anchor model (a name and a key; section 6.1.1(d)). A bundle is
//!   by definition a list of CAs, and old ones hold v1 roots (no extensions at all), which
//!   stay usable — Go and OpenSSL accept them too; webpki has no certificate-level rule
//!   (its anchors are bare name+key). An entry that *says* it is not a CA — basicConstraints
//!   with cA FALSE, or a keyUsage without keyCertSign — can never issue, so [`build_file`]
//!   leaves it out ([`CertError::NotCa`] / [`CertError::BadKeyUsage`]) and the path
//!   builder refuses it anyway if a file holds one. The image therefore trusts whatever the
//!   build host's bundle trusts, locally added corporate or development roots included.
//! * **User certificates** ([`RootStore::add_der`], [`RootStore::add_pem`]; the runtime
//!   loads `/data/etc/ssl/certs/*.pem`) are classified when added ([`UserCert`]): one with
//!   basicConstraints cA TRUE, keyCertSign when keyUsage is present, and an extKeyUsage that
//!   is absent or lists serverAuth or anyExtendedKeyUsage is a CA anchor and may issue for
//!   any name. (A user certificate carries no store trust bits: its own EKU is the only
//!   statement of purpose there is, so a clientAuth-only or S/MIME-only company CA is not
//!   trusted to issue server certificates — unlike a system root, whose EKU is not
//!   enforced.) **Any other is a pinned end-entity certificate**: trusted only
//!   when a server presents exactly it (byte for byte) as its own certificate, still
//!   subject to the host name, validity, critical-extension, keyUsage and key checks of a
//!   leaf, and never used as an issuer. This is what a user who trusts a device's
//!   self-signed certificate (a NAS, a printer: typically no basicConstraints, sometimes
//!   v1) means; without the rule, whoever holds that device's key could issue a
//!   certificate for any host. (Browsers' "exception for this site" works the same way.)
//!   Each certificate of a file is classified on its own: a device's `fullchain.pem` (its
//!   certificate and the private CA that issued it) gives a pinned certificate *and* a CA,
//!   and that CA then validates every name it signs.
//!
//! Anything able to write `/data/etc/ssl/certs` controls HTTPS trust: a CA certificate
//! dropped there makes every name it signs trusted. vibeOS has no file permissions yet, so
//! that is any program.

use alloc::vec::Vec;
use core::cmp::Ordering;
use core::fmt;
use core::ops::Range;

use crate::pem;
use crate::x509::cert::{Cert, KU_KEY_CERT_SIGN, MAX_CERT_LEN};
use crate::x509::{CertError, TrustAnchors, alg};

const MAGIC: &[u8; 8] = b"VIBEROOT";
const VERSION: u32 = 1;
const HEADER: usize = 16;
const ENTRY: usize = 16;
/// More roots than any public store has (Mozilla's has about 150).
pub const MAX_ROOTS: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RootsError {
    BadMagic,
    UnsupportedVersion,
    Truncated,
    TooMany,
    /// An index entry points outside the file or its certificate, or is too large.
    BadEntry,
    /// The index is not sorted by subject.
    Unsorted,
}

impl fmt::Display for RootsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            RootsError::BadMagic => "not a root store file",
            RootsError::UnsupportedVersion => "unsupported root store version",
            RootsError::Truncated => "root store file truncated",
            RootsError::TooMany => "too many roots",
            RootsError::BadEntry => "root store index entry out of range",
            RootsError::Unsorted => "root store index not sorted",
        })
    }
}

enum Data {
    Static(&'static [u8]),
    Owned(Vec<u8>),
}

/// What a user-added certificate became (see the module docs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserCert {
    /// A CA anchor: may issue for any name.
    Ca,
    /// A pinned end-entity certificate: trusted only as the server's own certificate.
    Pinned,
}

/// One certificate of [`RootStore::add_pem`]: its DER (as decoded from the PEM text) and
/// what became of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Added {
    pub der: Vec<u8>,
    pub outcome: Result<UserCert, CertError>,
    /// Why a certificate was pinned rather than made a CA (for the log); `None` for a CA or
    /// a refused certificate.
    pub why: Option<&'static str>,
}

/// Whether a user certificate may be a CA anchor (module docs; [`Cert::may_issue`] is the
/// same rule as a boolean); `Err` says why not.
fn user_ca(c: &Cert<'_>) -> Result<(), &'static str> {
    if !c.is_ca() {
        return Err("no basicConstraints cA=TRUE");
    }
    if c.key_usage.is_some_and(|k| k & KU_KEY_CERT_SIGN == 0) {
        return Err("keyUsage without keyCertSign");
    }
    if c.eku_server_auth == Some(false) && !c.eku_any {
        return Err("extKeyUsage without serverAuth");
    }
    Ok(())
}

struct UserEntry {
    der: Vec<u8>,
    /// The subject's range in `der`.
    subject: Range<usize>,
    kind: UserCert,
}

/// Trust anchors: the store file and the user's additions.
pub struct RootStore {
    data: Data,
    count: usize,
    /// User certificates (CA anchors and pinned end-entity certificates).
    extra: Vec<UserEntry>,
}

impl Default for RootStore {
    fn default() -> Self {
        Self::new()
    }
}

fn u32_at(b: &[u8], at: usize) -> usize {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]) as usize
}

/// `(subject range, certificate range)` of entry `i` (the file is validated).
fn entry(file: &[u8], i: usize) -> (Range<usize>, Range<usize>) {
    let e = HEADER + i * ENTRY;
    let (so, sl, co, cl) = (
        u32_at(file, e),
        u32_at(file, e + 4),
        u32_at(file, e + 8),
        u32_at(file, e + 12),
    );
    (so..so + sl, co..co + cl)
}

/// Validates a store file; returns the entry count.
fn validate(file: &[u8]) -> Result<usize, RootsError> {
    if file.len() < HEADER {
        return Err(if file.len() < 8 || &file[..8] == MAGIC {
            RootsError::Truncated
        } else {
            RootsError::BadMagic
        });
    }
    if &file[..8] != MAGIC {
        return Err(RootsError::BadMagic);
    }
    if u32_at(file, 8) != VERSION as usize {
        return Err(RootsError::UnsupportedVersion);
    }
    let count = u32_at(file, 12);
    if count > MAX_ROOTS {
        return Err(RootsError::TooMany);
    }
    let index_end = HEADER + count * ENTRY;
    if file.len() < index_end {
        return Err(RootsError::Truncated);
    }
    let mut prev: Option<Range<usize>> = None;
    for i in 0..count {
        let e = HEADER + i * ENTRY;
        let (so, sl, co, cl) = (
            u32_at(file, e) as u64,
            u32_at(file, e + 4) as u64,
            u32_at(file, e + 8) as u64,
            u32_at(file, e + 12) as u64,
        );
        let ok = co >= index_end as u64
            && cl > 0
            && cl <= MAX_CERT_LEN as u64
            && co + cl <= file.len() as u64
            && sl > 0
            && so >= co
            && so + sl <= co + cl;
        if !ok {
            return Err(RootsError::BadEntry);
        }
        let s = so as usize..(so + sl) as usize;
        if let Some(p) = prev
            && file[p].cmp(&file[s.clone()]) == Ordering::Greater
        {
            return Err(RootsError::Unsorted);
        }
        prev = Some(s);
    }
    Ok(count)
}

impl RootStore {
    /// An empty store (HTTPS then fails closed: nothing is trusted).
    pub fn new() -> RootStore {
        RootStore {
            data: Data::Static(&[]),
            count: 0,
            extra: Vec::new(),
        }
    }

    /// The store file, zero-copy (e.g. mapped from the system image).
    pub fn from_static(file: &'static [u8]) -> Result<RootStore, RootsError> {
        let count = validate(file)?;
        Ok(RootStore {
            data: Data::Static(file),
            count,
            extra: Vec::new(),
        })
    }

    pub fn from_vec(file: Vec<u8>) -> Result<RootStore, RootsError> {
        let count = validate(&file)?;
        Ok(RootStore {
            data: Data::Owned(file),
            count,
            extra: Vec::new(),
        })
    }

    fn file(&self) -> &[u8] {
        match &self.data {
            Data::Static(s) => s,
            Data::Owned(v) => v,
        }
    }

    /// Adds a user certificate (see the module docs: a CA anchor, or a pinned end-entity
    /// certificate). It must parse and carry a key this library can use.
    pub fn add_der(&mut self, der: Vec<u8>) -> Result<UserCert, CertError> {
        self.add_der_why(der).map(|(k, _)| k)
    }

    fn add_der_why(&mut self, der: Vec<u8>) -> Result<(UserCert, Option<&'static str>), CertError> {
        let (subject, kind, why) = {
            let c = Cert::parse(&der)?;
            alg::public_key(c.spki)?;
            let start = c.subject.as_ptr() as usize - der.as_ptr() as usize;
            let (kind, why) = match user_ca(&c) {
                Ok(()) => (UserCert::Ca, None),
                Err(why) => (UserCert::Pinned, Some(why)),
            };
            (start..start + c.subject.len(), kind, why)
        };
        if self.extra.iter().any(|e| e.der == der) {
            return Err(CertError::DuplicateCertificate);
        }
        self.extra.push(UserEntry { der, subject, kind });
        Ok((kind, why))
    }

    /// Adds every certificate of a PEM text; one [`Added`] per certificate block, in order
    /// (malformed blocks are not certificates and do not appear).
    pub fn add_pem(&mut self, text: &[u8]) -> Vec<Added> {
        pem::certificates(text)
            .into_iter()
            .map(|der| match self.add_der_why(der.clone()) {
                Ok((kind, why)) => Added {
                    der,
                    outcome: Ok(kind),
                    why,
                },
                Err(e) => Added {
                    der,
                    outcome: Err(e),
                    why: None,
                },
            })
            .collect()
    }

    /// Number of certificates (the file's roots and every user certificate, pinned ones
    /// included).
    pub fn len(&self) -> usize {
        self.count + self.extra.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl TrustAnchors for RootStore {
    fn find(&self, subject: &[u8], f: &mut dyn FnMut(&[u8]) -> bool) {
        let file = self.file();
        // Lower bound: the first entry whose subject is not below `subject`.
        let (mut lo, mut hi) = (0, self.count);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if file[entry(file, mid).0] < *subject {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        for i in lo..self.count {
            let (s, c) = entry(file, i);
            if file[s] != *subject {
                break;
            }
            if f(&file[c]) {
                return;
            }
        }
        for e in &self.extra {
            if e.kind == UserCert::Ca && e.der[e.subject.clone()] == *subject && f(&e.der) {
                return;
            }
        }
    }

    fn is_pinned(&self, der: &[u8]) -> bool {
        self.extra
            .iter()
            .any(|e| e.kind == UserCert::Pinned && e.der == der)
    }
}

/// Builds a store file from candidate roots (DER). Returns the file and, for each input that
/// was left out, its index and why: unparsable, unusable key, a certificate that says it
/// cannot issue (basicConstraints cA FALSE: [`CertError::NotCa`]; keyUsage without
/// keyCertSign: [`CertError::BadKeyUsage`]), duplicate. v1 roots and roots without
/// basicConstraints are kept (see the module docs).
pub fn build_file(certs: &[Vec<u8>]) -> (Vec<u8>, Vec<(usize, CertError)>) {
    let mut skipped = Vec::new();
    // (subject range within the cert, input index)
    let mut kept: Vec<(Range<usize>, usize)> = Vec::new();
    for (i, der) in certs.iter().enumerate() {
        let r = Cert::parse(der).and_then(|c| {
            alg::public_key(c.spki)?;
            if c.basic_constraints.is_some_and(|b| !b.ca) {
                return Err(CertError::NotCa);
            }
            if c.key_usage.is_some_and(|k| k & KU_KEY_CERT_SIGN == 0) {
                return Err(CertError::BadKeyUsage);
            }
            let start = c.subject.as_ptr() as usize - der.as_ptr() as usize;
            Ok(start..start + c.subject.len())
        });
        match r {
            Ok(_) if kept.len() == MAX_ROOTS => skipped.push((i, CertError::ChainTooLong)),
            Ok(_) if kept.iter().any(|&(_, j)| certs[j] == *der) => {
                skipped.push((i, CertError::DuplicateCertificate))
            }
            Ok(s) => kept.push((s, i)),
            Err(e) => skipped.push((i, e)),
        }
    }
    kept.sort_by(|(sa, a), (sb, b)| {
        certs[*a][sa.clone()]
            .cmp(&certs[*b][sb.clone()])
            .then_with(|| certs[*a].cmp(&certs[*b]))
    });
    let mut out = Vec::new();
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&(kept.len() as u32).to_le_bytes());
    let mut at = HEADER + kept.len() * ENTRY;
    for (s, i) in &kept {
        for v in [at + s.start, s.len(), at, certs[*i].len()] {
            out.extend_from_slice(&(v as u32).to_le_bytes());
        }
        at += certs[*i].len();
    }
    for (_, i) in &kept {
        out.extend_from_slice(&certs[*i]);
    }
    (out, skipped)
}
