//! Server certificate path building and validation (RFC 5280 section 6, the profile of
//! webpki/rustls and Go's `crypto/x509` for TLS servers).
//!
//! Order of the checks, and why:
//! 1. At most [`MAX_CHAIN_CERTS`] certificates. The leaf must parse ([`Cert::parse`]); any
//!    other certificate the server sent that does not parse is skipped as a candidate issuer
//!    (servers send stale or odd extras; webpki and Go ignore what they cannot use), the
//!    path being built through the rest; its error is reported only if no path exists and
//!    nothing more specific was met. Certificates that parse but cannot serve (v1
//!    intermediates, unknown critical extensions, unusable keys...) are refused where the
//!    path search tries them and the search backtracks past them. Every budget below still
//!    counts them.
//! 2. The leaf: the server name against its subjectAltName first (so a wrong-host
//!    certificate is reported as such, whoever issued it), then its validity at `now`, no
//!    unknown critical extension, keyUsage (if present) with digitalSignature (TLS 1.3 signs
//!    the handshake with it: RFC 8446 4.4.2.2), extKeyUsage (if present) with serverAuth,
//!    not a CA (webpki's `CaUsedAsEndEntity`) and a usable key.
//! 3. A leaf byte-identical to a trust anchor, or to a certificate the user pinned
//!    ([`TrustAnchors::is_pinned`]), is accepted there, after the checks of step 2. A pinned
//!    certificate is trusted for nothing else: it is never offered as an issuer (see
//!    [`crate::roots`]: a user-added certificate issues only if it has basicConstraints cA
//!    TRUE and, with keyUsage, keyCertSign).
//! 4. Depth-first search from the leaf towards an anchor: candidate issuers are the anchors
//!    whose subject equals the current certificate's issuer (tried first: shortest paths
//!    win), then the certificates the server sent with that subject. Backtracking makes
//!    cross-signed and alternative paths work (an expired cross-sign does not hide a good
//!    path). A certificate never appears twice in one path (loops); a path has at most
//!    [`MAX_PATH`] certificates including the anchor; at most [`MAX_SIGNATURES`] signature
//!    checks and [`MAX_CANDIDATES`] candidates per call (webpki bounds its search the same
//!    way): beyond that, [`CertError::ChainTooLong`].
//! 5. Each issuer, intermediate or anchor: valid at `now` (anchors too — an expired root is
//!    not trusted; Go and OpenSSL check root validity as well, RFC 5280 leaves it to the
//!    implementation), no unknown critical extension, basicConstraints with cA TRUE (a v1
//!    intermediate has none and is refused; a *system* anchor without basicConstraints — a
//!    v1 root — is accepted as a bare name and key, RFC 5280 6.1.1(d); a *user* certificate
//!    without cA TRUE is never offered as an anchor at all, see [`crate::roots`]), keyUsage (if present) with
//!    keyCertSign, for an intermediate extKeyUsage (if present) with serverAuth or
//!    anyExtendedKeyUsage (EKU chaining, as Go, Mozilla and Microsoft do; an anchor's own EKU
//!    is not enforced, as webpki and Mozilla do: the store is the trust decision), its pathLenConstraint (if any) at least the number of non-self-issued
//!    intermediates below it (RFC 5280 4.2.1.9), its nameConstraints (if any) satisfied by
//!    every certificate below it ([`super::name`]), and its signature on the certificate
//!    below (with a supported, non-weak algorithm and a large enough key).
//!
//! Not checked: revocation (no CRL or OCSP in this round), certificate policies (only a
//! critical policy extension matters: it is unknown, so refused), Certificate Transparency.
//! On the leaf, `anyExtendedKeyUsage` does not satisfy serverAuth (webpki and mozilla::pkix;
//! Go accepts it); on an intermediate it does. All inputs are public: the search is variable time.
//!
//! When no path exists the error reported is the most meaningful one met: a concrete failure
//! (expired, bad signature, not a CA, ...) of the deepest certificate reached beats
//! [`CertError::ChainTooLong`], which beats [`CertError::UnknownIssuer`].

use alloc::vec::Vec;

use super::alg::{self, ServerKey};
use super::cert::{Cert, KU_DIGITAL_SIGNATURE, KU_KEY_CERT_SIGN};
use super::name::{self, ServerName};
use super::{CertError, TrustAnchors};

/// Certificates accepted in a server's list.
pub const MAX_CHAIN_CERTS: usize = 10;
/// Longest path, leaf and anchor included.
pub const MAX_PATH: usize = 8;
/// Signature verifications per chain.
pub const MAX_SIGNATURES: usize = 32;
/// Issuer candidates examined per chain.
pub const MAX_CANDIDATES: usize = 64;

fn check_validity(c: &Cert<'_>, now: i64) -> Result<(), CertError> {
    if now < c.not_before {
        Err(CertError::NotYetValid)
    } else if now > c.not_after {
        Err(CertError::Expired)
    } else {
        Ok(())
    }
}

/// The checks on an issuer (intermediate or anchor) itself.
fn check_issuer(c: &Cert<'_>, now: i64, anchor: bool) -> Result<(), CertError> {
    check_validity(c, now)?;
    if c.unknown_critical {
        return Err(CertError::UnknownCriticalExtension);
    }
    match c.basic_constraints {
        Some(b) if !b.ca => return Err(CertError::NotCa),
        None if !anchor => return Err(CertError::NotCa),
        _ => {}
    }
    if c.key_usage.is_some_and(|k| k & KU_KEY_CERT_SIGN == 0) {
        return Err(CertError::BadKeyUsage);
    }
    // EKU chaining: an intermediate's extKeyUsage must allow serverAuth, which
    // anyExtendedKeyUsage does (RFC 5280 4.2.1.12; Go, OpenSSL, Chromium). A trust anchor's
    // own EKU is not enforced: trust comes from the store (webpki, Mozilla trust bits).
    if !anchor && c.eku_server_auth == Some(false) && !c.eku_any {
        return Err(CertError::BadExtendedKeyUsage);
    }
    Ok(())
}

struct Search<'c, 'a> {
    certs: &'c [Cert<'a>],
    now: i64,
    anchors: &'c dyn TrustAnchors,
    signatures: usize,
    candidates: usize,
    /// A budget ran out: the search stops and the answer is ChainTooLong.
    exhausted: bool,
    /// Best error so far and the depth it was met at.
    err: Option<(CertError, usize)>,
}

fn rank(e: CertError) -> u8 {
    match e {
        CertError::UnknownIssuer => 0,
        CertError::ChainTooLong => 1,
        _ => 2,
    }
}

impl<'c, 'a> Search<'c, 'a> {
    fn note(&mut self, e: CertError, depth: usize) {
        let better = match self.err {
            None => true,
            Some((old, d)) => (rank(e), depth) > (rank(old), d),
        };
        if better {
            self.err = Some((e, depth));
        }
    }

    /// Adds `issuer` above `path` (whose last element it must have signed), checking it and
    /// everything that depends on the path. `path` lists certificates from the leaf up.
    fn link(
        &mut self,
        path: &[&Cert<'_>],
        issuer: &Cert<'_>,
        anchor: bool,
    ) -> Result<(), CertError> {
        check_issuer(issuer, self.now, anchor)?;
        if let Some(b) = issuer.basic_constraints
            && let Some(max) = b.path_len
        {
            // Non-self-issued intermediates below this CA (the leaf, path[0], excluded).
            let below = path[1..].iter().filter(|c| !c.self_issued()).count() as u64;
            if below > max {
                return Err(CertError::PathLenExceeded);
            }
        }
        if let Some(nc) = issuer.name_constraints {
            // RFC 5280 4.2.1.10: "Name constraints are not applied to self-issued
            // certificates (unless the certificate is the final certificate in the path)"
            // (a CA's key rollover certificate keeps its own names). The leaf, path[0], is
            // always checked.
            for (i, c) in path.iter().enumerate() {
                if i > 0 && c.self_issued() {
                    continue;
                }
                name::check_name_constraints(nc, c.san)?;
            }
        }
        let key = alg::public_key(issuer.spki)?;
        let child = path[path.len() - 1];
        let sig_alg = alg::signature_algorithm(child.sig_alg)?;
        if self.signatures == MAX_SIGNATURES {
            self.exhausted = true;
            return Err(CertError::ChainTooLong);
        }
        self.signatures += 1;
        alg::verify_signature(&key, sig_alg, child.tbs, child.signature)
    }

    /// Finds a path from `path` (leaf first) to an anchor. `used` marks the server's
    /// certificates already in the path.
    fn extend(&mut self, path: &mut Vec<&'c Cert<'a>>, used: &mut [bool]) -> bool {
        let depth = path.len();
        let issuer_name = path[depth - 1].issuer;
        // Anchors first.
        let mut found = false;
        {
            let anchors = self.anchors;
            let mut try_anchor = |der: &[u8]| -> bool {
                if self.candidates == MAX_CANDIDATES {
                    self.exhausted = true;
                }
                if self.exhausted {
                    return true;
                }
                self.candidates += 1;
                let r = Cert::parse(der).and_then(|a| {
                    if a.subject != issuer_name {
                        return Err(CertError::UnknownIssuer);
                    }
                    self.link(path, &a, true)
                });
                match r {
                    Ok(()) => found = true,
                    Err(e) => self.note(e, depth),
                }
                found
            };
            anchors.find(issuer_name, &mut try_anchor);
        }
        if found {
            return true;
        }
        if self.exhausted {
            return false;
        }
        let certs = self.certs;
        for (i, c) in certs.iter().enumerate() {
            if used[i] || c.subject != issuer_name {
                continue;
            }
            if depth + 1 >= MAX_PATH {
                // Room is needed for this intermediate and an anchor above it.
                self.note(CertError::ChainTooLong, depth);
                return false;
            }
            if self.candidates == MAX_CANDIDATES {
                self.exhausted = true;
                return false;
            }
            self.candidates += 1;
            if let Err(e) = self.link(path, c, false) {
                if self.exhausted {
                    return false;
                }
                self.note(e, depth);
                continue;
            }
            used[i] = true;
            path.push(c);
            if self.extend(path, used) {
                return true;
            }
            if self.exhausted {
                return false;
            }
            path.pop();
            used[i] = false;
        }
        self.note(CertError::UnknownIssuer, depth);
        false
    }
}

/// Validates the chain a server sent (`chain[0]` its certificate, then the rest in any
/// order) for `name` at `now_unix` against `anchors` (see the module docs). Returns the
/// server's public key for the CertificateVerify check.
pub fn verify_server_chain(
    chain: &[&[u8]],
    name: &ServerName,
    now_unix: u64,
    anchors: &dyn TrustAnchors,
) -> Result<ServerKey, CertError> {
    if chain.is_empty() {
        return Err(CertError::BadEncoding);
    }
    if chain.len() > MAX_CHAIN_CERTS {
        return Err(CertError::ChainTooLong);
    }
    let now = i64::try_from(now_unix).map_err(|_| CertError::Expired)?;
    let mut certs: Vec<Cert<'_>> = Vec::with_capacity(chain.len());
    certs.push(Cert::parse(chain[0])?);
    // Extras that do not parse are skipped; the first such error is kept as a last resort.
    let mut skipped = None;
    for d in &chain[1..] {
        match Cert::parse(d) {
            Ok(c) => certs.push(c),
            Err(e) => {
                skipped.get_or_insert(e);
            }
        }
    }
    let leaf = &certs[0];
    if !name::san_matches(leaf.san, name)? {
        return Err(CertError::HostnameMismatch);
    }
    check_validity(leaf, now)?;
    if leaf.unknown_critical {
        return Err(CertError::UnknownCriticalExtension);
    }
    if leaf
        .key_usage
        .is_some_and(|k| k & KU_DIGITAL_SIGNATURE == 0)
    {
        return Err(CertError::BadKeyUsage);
    }
    if leaf.eku_server_auth == Some(false) {
        return Err(CertError::BadExtendedKeyUsage);
    }
    let key = ServerKey::from_key(&alg::public_key(leaf.spki)?);

    let mut is_anchor = anchors.is_pinned(leaf.der);
    if !is_anchor {
        anchors.find(leaf.subject, &mut |der| {
            is_anchor = der == leaf.der;
            is_anchor
        });
    }
    if is_anchor {
        return Ok(key);
    }
    if leaf.is_ca() {
        return Err(CertError::CaUsedAsLeaf);
    }

    let mut s = Search {
        certs: &certs[1..],
        now,
        anchors,
        signatures: 0,
        candidates: 0,
        exhausted: false,
        err: None,
    };
    let mut path = Vec::with_capacity(MAX_PATH);
    path.push(leaf);
    let mut used = [false; MAX_CHAIN_CERTS];
    // The leaf itself never serves as its own issuer: exclude identical copies.
    for (i, c) in certs[1..].iter().enumerate() {
        used[i] = c.der == leaf.der;
    }
    if s.extend(&mut path, &mut used[..certs.len() - 1]) {
        Ok(key)
    } else if s.exhausted {
        Err(CertError::ChainTooLong)
    } else {
        match (s.err, skipped) {
            // Nothing more specific than "no issuer": the certificate that could not be
            // read is the likeliest explanation.
            (None | Some((CertError::UnknownIssuer, _)), Some(e)) => Err(e),
            (e, _) => Err(e.map_or(CertError::UnknownIssuer, |(e, _)| e)),
        }
    }
}
