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
//! User roots ([`RootStore::add_pem`], `/data/etc/ssl/certs/*.pem`) are parsed once when added
//! and kept in memory beside the file.

use alloc::vec::Vec;
use core::cmp::Ordering;
use core::fmt;
use core::ops::Range;

use crate::pem;
use crate::x509::cert::{Cert, MAX_CERT_LEN};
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

/// Trust anchors: the store file and the user's additions.
pub struct RootStore {
    data: Data,
    count: usize,
    /// User roots: DER and the subject's range in it.
    extra: Vec<(Vec<u8>, Range<usize>)>,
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

    /// Adds a user root. It must parse and carry a key this library can use.
    pub fn add_der(&mut self, der: Vec<u8>) -> Result<(), CertError> {
        let subject = {
            let c = Cert::parse(&der)?;
            alg::public_key(c.spki)?;
            let start = c.subject.as_ptr() as usize - der.as_ptr() as usize;
            start..start + c.subject.len()
        };
        if self.extra.iter().any(|(d, _)| *d == der) {
            return Err(CertError::DuplicateCertificate);
        }
        self.extra.push((der, subject));
        Ok(())
    }

    /// Adds every certificate of a PEM text: `(added, rejected)`.
    pub fn add_pem(&mut self, text: &[u8]) -> (usize, usize) {
        let (mut ok, mut bad) = (0, 0);
        for der in pem::certificates(text) {
            match self.add_der(der) {
                Ok(()) => ok += 1,
                Err(_) => bad += 1,
            }
        }
        (ok, bad)
    }

    /// Number of anchors (file and user roots).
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
        for (der, s) in &self.extra {
            if der[s.clone()] == *subject && f(der) {
                return;
            }
        }
    }
}

/// Builds a store file from candidate roots (DER). Returns the file and, for each input that
/// was left out, its index and why (unparsable, unusable key, duplicate).
pub fn build_file(certs: &[Vec<u8>]) -> (Vec<u8>, Vec<(usize, CertError)>) {
    let mut skipped = Vec::new();
    // (subject range within the cert, input index)
    let mut kept: Vec<(Range<usize>, usize)> = Vec::new();
    for (i, der) in certs.iter().enumerate() {
        let r = Cert::parse(der).and_then(|c| {
            alg::public_key(c.spki)?;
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
