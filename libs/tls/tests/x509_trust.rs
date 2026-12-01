//! Trust rules for user-added certificates, skipped extras, constraint bases, PEM cost,
//! iPAddress SAN lengths and `name::describe` (the review's proofs of concept, now passing
//! in the safe direction). Certificates are built here (Ed25519, in memory, throw-away keys).

use std::time::Instant;

use vibe_crypto::ed25519::SigningKey;
use vibe_tls::roots::{RootStore, UserCert};
use vibe_tls::x509::cert::Cert;
use vibe_tls::x509::name::{self, check_name_constraints};
use vibe_tls::x509::{CertError, ServerName, verify_server_chain};

const NOW: u64 = 1_893_456_000; // 2030-01-01

fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut v = vec![tag];
    let n = content.len();
    if n < 128 {
        v.push(n as u8);
    } else if n < 256 {
        v.extend_from_slice(&[0x81, n as u8]);
    } else {
        v.extend_from_slice(&[0x82, (n >> 8) as u8, n as u8]);
    }
    v.extend_from_slice(content);
    v
}

fn seq(parts: &[&[u8]]) -> Vec<u8> {
    tlv(0x30, &parts.concat())
}

fn dn(cn: &str) -> Vec<u8> {
    let atv = seq(&[&[0x06, 0x03, 0x55, 0x04, 0x03], &tlv(0x0c, cn.as_bytes())]);
    seq(&[&tlv(0x31, &atv)])
}

const ED: [u8; 7] = [0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70];

fn ext(oid: &[u8], critical: bool, value: &[u8]) -> Vec<u8> {
    let o = tlv(0x06, oid);
    if critical {
        seq(&[&o, &[0x01, 0x01, 0xff], &tlv(0x04, value)])
    } else {
        seq(&[&o, &tlv(0x04, value)])
    }
}

fn san_dns(host: &str) -> Vec<u8> {
    ext(
        &[0x55, 0x1d, 0x11],
        false,
        &seq(&[&tlv(0x82, host.as_bytes())]),
    )
}

fn san_ip(ip: &[u8]) -> Vec<u8> {
    ext(&[0x55, 0x1d, 0x11], false, &seq(&[&tlv(0x87, ip)]))
}

/// basicConstraints: `Some(true)` cA TRUE, `Some(false)` present without cA.
fn bc(ca: bool) -> Vec<u8> {
    let inner = if ca {
        seq(&[&[0x01, 0x01, 0xff]])
    } else {
        seq(&[])
    };
    ext(&[0x55, 0x1d, 0x13], true, &inner)
}

/// keyUsage with the named bits (0 digitalSignature ... 5 keyCertSign).
fn ku(bits: &[u8]) -> Vec<u8> {
    let mut v: u8 = 0;
    for &b in bits {
        v |= 0x80 >> b;
    }
    let unused = v.trailing_zeros().min(7) as u8;
    ext(&[0x55, 0x1d, 0x0f], true, &tlv(0x03, &[unused, v]))
}

/// An Ed25519 certificate: v3 with `exts` (or v1 when `None`), valid 2020..2039 unless
/// `not_after` says otherwise.
fn cert_with(
    issuer: &str,
    subject: &str,
    key: &SigningKey,
    exts: Option<&[Vec<u8>]>,
    signer: &SigningKey,
    not_after: &[u8],
) -> Vec<u8> {
    let mut bits = vec![0u8];
    bits.extend_from_slice(key.verifying_key().as_bytes());
    let spki = seq(&[&ED, &tlv(0x03, &bits)]);
    let validity = seq(&[&tlv(0x17, b"200101000000Z"), &tlv(0x17, not_after)]);
    let mut parts: Vec<Vec<u8>> = Vec::new();
    if exts.is_some() {
        parts.push(vec![0xa0, 0x03, 0x02, 0x01, 0x02]);
    }
    parts.push(vec![0x02, 0x01, 0x05]);
    parts.push(ED.to_vec());
    parts.push(dn(issuer));
    parts.push(validity);
    parts.push(dn(subject));
    parts.push(spki);
    if let Some(e) = exts {
        let refs: Vec<&[u8]> = e.iter().map(|x| x.as_slice()).collect();
        parts.push(tlv(0xa3, &seq(&refs)));
    }
    let refs: Vec<&[u8]> = parts.iter().map(|p| p.as_slice()).collect();
    let tbs = seq(&refs);
    let sig = signer.sign(&tbs).to_bytes();
    let mut sbits = vec![0u8];
    sbits.extend_from_slice(&sig);
    seq(&[&tbs, &ED, &tlv(0x03, &sbits)])
}

fn cert(
    issuer: &str,
    subject: &str,
    key: &SigningKey,
    exts: Option<&[Vec<u8>]>,
    signer: &SigningKey,
) -> Vec<u8> {
    cert_with(issuer, subject, key, exts, signer, b"391231235959Z")
}

fn key(n: u8) -> SigningKey {
    SigningKey::from_seed(&[n; 32])
}

fn host(h: &str) -> ServerName {
    ServerName::parse(h).unwrap()
}

/// `user` added to an empty store as a user certificate; then `chain` checked for `h`.
fn check(user: &[&Vec<u8>], chain: &[&Vec<u8>], h: &str) -> Result<(), CertError> {
    let mut store = RootStore::new();
    for u in user {
        store.add_der((*u).clone()).unwrap();
    }
    let refs: Vec<&[u8]> = chain.iter().map(|c| c.as_slice()).collect();
    verify_server_chain(&refs, &host(h), NOW, &store).map(|_| ())
}

// ---- item 1: user certificates ------------------------------------------------------------

/// The review's PoC: a user trusts a device's self-signed server certificate (v3, a SAN, no
/// basicConstraints). It is pinned: good for that device, never an issuer.
#[test]
fn user_server_cert_is_pinned_not_a_ca() {
    let k = key(7);
    let device = cert(
        "intranet",
        "intranet",
        &k,
        Some(&[san_dns("intranet.test")]),
        &k,
    );
    let mut store = RootStore::new();
    assert_eq!(store.add_der(device.clone()), Ok(UserCert::Pinned));
    assert!(vibe_tls::x509::TrustAnchors::is_pinned(&store, &device));
    // Its own name: accepted.
    assert_eq!(check(&[&device], &[&device], "intranet.test"), Ok(()));
    // The device's key issues for bank.example: refused.
    let forged = cert(
        "intranet",
        "bank",
        &key(8),
        Some(&[san_dns("bank.example")]),
        &k,
    );
    assert_eq!(
        check(&[&device], &[&forged], "bank.example"),
        Err(CertError::UnknownIssuer)
    );
    // Even when the server sends the pinned certificate as the intermediate.
    assert_eq!(
        check(&[&device], &[&forged, &device], "bank.example"),
        Err(CertError::NotCa)
    );
    // A pinned certificate is still checked as a leaf: host name and validity.
    assert_eq!(
        check(&[&device], &[&device], "other.test"),
        Err(CertError::HostnameMismatch)
    );
    let old = cert_with(
        "old",
        "old",
        &k,
        Some(&[san_dns("intranet.test")]),
        &k,
        b"251231235959Z",
    );
    assert_eq!(
        check(&[&old], &[&old], "intranet.test"),
        Err(CertError::Expired)
    );
}

/// The review's PoC with a v1 certificate (no extensions at all).
#[test]
fn user_v1_cert_is_pinned_not_a_ca() {
    let k = key(9);
    let v1 = cert("box", "box", &k, None, &k);
    let mut store = RootStore::new();
    assert_eq!(store.add_der(v1.clone()), Ok(UserCert::Pinned));
    let forged = cert(
        "box",
        "bank",
        &key(10),
        Some(&[san_dns("bank.example")]),
        &k,
    );
    assert_eq!(
        check(&[&v1], &[&forged], "bank.example"),
        Err(CertError::UnknownIssuer)
    );
    // As its own leaf it has no SAN: no name can match.
    assert_eq!(
        check(&[&v1], &[&v1], "box"),
        Err(CertError::HostnameMismatch)
    );
}

#[test]
fn user_ca_rules() {
    let ck = key(20);
    let leaf_for = |issuer_key: &SigningKey, issuer: &str| {
        cert(
            issuer,
            "leaf",
            &key(21),
            Some(&[san_dns("svc.test"), ku(&[0])]),
            issuer_key,
        )
    };
    // cA TRUE, no keyUsage: a CA.
    let ca = cert("ca1", "ca1", &ck, Some(&[bc(true)]), &ck);
    let mut s = RootStore::new();
    assert_eq!(s.add_der(ca.clone()), Ok(UserCert::Ca));
    assert_eq!(check(&[&ca], &[&leaf_for(&ck, "ca1")], "svc.test"), Ok(()));
    // cA TRUE with keyCertSign: a CA.
    let ca2 = cert("ca2", "ca2", &ck, Some(&[bc(true), ku(&[5, 6])]), &ck);
    assert_eq!(RootStore::new().add_der(ca2.clone()), Ok(UserCert::Ca));
    assert_eq!(check(&[&ca2], &[&leaf_for(&ck, "ca2")], "svc.test"), Ok(()));
    // cA TRUE but keyUsage without keyCertSign: pinned.
    let ca3 = cert("ca3", "ca3", &ck, Some(&[bc(true), ku(&[0])]), &ck);
    assert_eq!(RootStore::new().add_der(ca3.clone()), Ok(UserCert::Pinned));
    assert_eq!(
        check(&[&ca3], &[&leaf_for(&ck, "ca3")], "svc.test"),
        Err(CertError::UnknownIssuer)
    );
    // basicConstraints without cA (cA FALSE): pinned.
    let ca4 = cert("ca4", "ca4", &ck, Some(&[bc(false)]), &ck);
    assert_eq!(RootStore::new().add_der(ca4.clone()), Ok(UserCert::Pinned));
    assert_eq!(
        check(&[&ca4], &[&leaf_for(&ck, "ca4")], "svc.test"),
        Err(CertError::UnknownIssuer)
    );
    // A user CA used directly as the server's certificate (a self-signed `openssl req
    // -x509` one carries cA TRUE): accepted as the identical leaf, for its own name only.
    let ss = cert(
        "dev",
        "dev",
        &ck,
        Some(&[bc(true), san_dns("dev.test")]),
        &ck,
    );
    assert_eq!(check(&[&ss], &[&ss], "dev.test"), Ok(()));
    assert_eq!(
        check(&[&ss], &[&ss], "bank.example"),
        Err(CertError::HostnameMismatch)
    );
}

/// A user certificate must carry a key this library can use (here RSA-1024, from the
/// corpus): refused when added, whatever it would have been.
#[test]
fn user_cert_with_unusable_key_is_refused() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/x509/certs");
    for f in ["l_1024.der", "int1024.der"] {
        let der = std::fs::read(dir.join(f)).unwrap();
        assert!(Cert::parse(&der).is_ok());
        assert_eq!(
            RootStore::new().add_der(der),
            Err(CertError::WeakKey),
            "{f}"
        );
    }
}

#[test]
fn add_pem_reports_each_certificate() {
    let k = key(30);
    let ca = cert("ca", "ca", &k, Some(&[bc(true)]), &k);
    let dev = cert("dev", "dev", &k, Some(&[san_dns("dev.test")]), &k);
    let pem = |d: &[u8]| {
        let b = base64(d);
        let mut s = String::from("-----BEGIN CERTIFICATE-----\n");
        for line in b.as_bytes().chunks(64) {
            s.push_str(std::str::from_utf8(line).unwrap());
            s.push('\n');
        }
        s.push_str("-----END CERTIFICATE-----\n");
        s
    };
    let text = [
        "comment\n".to_string(),
        pem(&ca),
        pem(&dev),
        pem(b"\x30\x03\x02\x01\x01"),
        pem(&ca),
    ]
    .concat();
    let mut s = RootStore::new();
    let out = s.add_pem(text.as_bytes());
    let outcomes: Vec<_> = out.iter().map(|a| a.outcome).collect();
    assert_eq!(
        outcomes,
        [
            Ok(UserCert::Ca),
            Ok(UserCert::Pinned),
            Err(CertError::BadEncoding),
            Err(CertError::DuplicateCertificate)
        ]
    );
    assert_eq!(out[1].der, dev);
    assert_eq!(s.len(), 2);
}

fn base64(d: &[u8]) -> String {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for c in d.chunks(3) {
        let v = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                s.push(A[(v >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                s.push('=');
            }
        }
    }
    s
}

// ---- item 9: extras that cannot serve are skipped -----------------------------------------

#[test]
fn unusable_extras_are_skipped() {
    let rk = key(40);
    let ik = key(41);
    let root = cert("root", "root", &rk, Some(&[bc(true)]), &rk);
    let int = cert("root", "int", &ik, Some(&[bc(true)]), &rk);
    let leaf = cert("int", "leaf", &key(42), Some(&[san_dns("a.test")]), &ik);
    let garbage = b"\x30\x03\x02\x01\x01".to_vec();
    let mut oversized = int.clone();
    oversized.resize(20 * 1024, 0);
    // A v1 certificate with the intermediate's name and key (parses, refused: not a CA).
    let int_v1 = cert("root", "int", &ik, None, &rk);
    // Same name, an unknown critical extension.
    let unk = ext(
        &[0x2b, 0x06, 0x01, 0x04, 0x01, 0x82, 0x37, 0x01],
        true,
        &[0x05, 0x00],
    );
    let int_unk = cert("root", "int", &ik, Some(&[bc(true), unk]), &rk);
    for extra in [&garbage, &oversized, &int_v1, &int_unk] {
        assert_eq!(check(&[&root], &[&leaf, extra, &int], "a.test"), Ok(()));
        assert_eq!(check(&[&root], &[&leaf, &int, extra], "a.test"), Ok(()));
    }
    // When the only candidate cannot serve, its problem is the answer.
    assert_eq!(
        check(&[&root], &[&leaf, &garbage], "a.test"),
        Err(CertError::BadEncoding)
    );
    assert_eq!(
        check(&[&root], &[&leaf, &int_v1], "a.test"),
        Err(CertError::NotCa)
    );
    assert_eq!(
        check(&[&root], &[&leaf, &int_unk], "a.test"),
        Err(CertError::UnknownCriticalExtension)
    );
    // A more specific error than "unknown issuer" still wins over an unreadable extra.
    let int_old = cert_with("root", "int", &ik, Some(&[bc(true)]), &rk, b"251231235959Z");
    assert_eq!(
        check(&[&root], &[&leaf, &garbage, &int_old], "a.test"),
        Err(CertError::Expired)
    );
    // The leaf itself must parse; and the list limit counts every certificate.
    assert_eq!(
        check(&[&root], &[&garbage, &int], "a.test"),
        Err(CertError::BadEncoding)
    );
    let mut many: Vec<&Vec<u8>> = vec![&leaf, &int];
    many.extend(std::iter::repeat_n(&garbage, 9));
    assert_eq!(
        check(&[&root], &many, "a.test"),
        Err(CertError::ChainTooLong)
    );
    many.truncate(10);
    assert_eq!(check(&[&root], &many, "a.test"), Ok(()));
}

// ---- item 3: name-constraint bases --------------------------------------------------------

fn nc(tag: u8, base: &[u8]) -> Vec<u8> {
    tlv(tag, &seq(&[&tlv(0x82, base)]))
}

#[test]
fn malformed_dns_constraint_bases_fail_closed() {
    let leaf_san = tlv(0x82, b"www.evil.com");
    for base in [
        &b"*.evil.com"[..],
        b"evil.com.",
        b"evil.com\\",
        b"_evil.com",
        b"evil..com",
        b".",
        b"..evil.com",
        b"ev il.com",
        b"a.\xc3\xa9.com",
        &[b'a'; 64],
    ] {
        for tag in [0xa0, 0xa1] {
            assert_eq!(
                check_name_constraints(&nc(tag, base), Some(&leaf_san)),
                Err(CertError::UnsupportedNameConstraint),
                "{:?} in {}",
                String::from_utf8_lossy(base),
                if tag == 0xa0 { "permitted" } else { "excluded" }
            );
            // Even for a certificate without names: the constraint itself is refused.
            assert_eq!(
                check_name_constraints(&nc(tag, base), None),
                Err(CertError::UnsupportedNameConstraint)
            );
        }
    }
    // Well-formed bases work as before.
    let excl = |b: &[u8]| check_name_constraints(&nc(0xa1, b), Some(&leaf_san));
    assert_eq!(excl(b"evil.com"), Err(CertError::NameConstraintViolation));
    assert_eq!(excl(b".evil.com"), Err(CertError::NameConstraintViolation));
    assert_eq!(excl(b"EVIL.com"), Err(CertError::NameConstraintViolation));
    assert_eq!(excl(b"good.com"), Ok(()));
    assert_eq!(excl(b""), Err(CertError::NameConstraintViolation));
    let perm = |b: &[u8]| check_name_constraints(&nc(0xa0, b), Some(&leaf_san));
    assert_eq!(perm(b"evil.com"), Ok(()));
    assert_eq!(
        perm(b"xn--bcher-kva.example"),
        Err(CertError::NameConstraintViolation)
    );
}

// ---- found by x509-limbo -------------------------------------------------------------------

/// limbo `rfc5280::nc::nc-permits-invalid-dns-san`: under DNS constraints, a dNSName SAN that
/// is not a host name cannot be placed inside or outside a subtree: it fails closed (it used
/// to pass by suffix matching).
#[test]
fn malformed_dns_san_under_constraints_fails_closed() {
    let permitted = nc(0xa0, b"example.com");
    let excluded = nc(0xa1, b"evil.com");
    let sans = |names: &[&[u8]]| -> Vec<u8> {
        names
            .iter()
            .map(|n| tlv(0x82, n))
            .collect::<Vec<_>>()
            .concat()
    };
    for bad in [
        &b".example.com"[..],
        b"a..example.com",
        b"a_b.example.com",
        b"example.com.",
        b"*.",
        b"*.*.example.com",
    ] {
        let san = sans(&[b"foo.example.com", bad]);
        for c in [&permitted, &excluded] {
            assert_eq!(
                check_name_constraints(c, Some(&san)),
                Err(CertError::NameConstraintViolation),
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
    }
    // Well-formed names, wildcards included, still pass; IP-only constraints ignore DNS SANs.
    let good = sans(&[b"foo.example.com", b"*.example.com"]);
    assert_eq!(check_name_constraints(&permitted, Some(&good)), Ok(()));
    let ip_only = tlv(0xa0, &seq(&[&tlv(0x87, &[10, 0, 0, 0, 255, 0, 0, 0])]));
    assert_eq!(
        check_name_constraints(&ip_only, Some(&sans(&[b".odd.example"]))),
        Ok(())
    );
}

/// limbo `rfc5280::nc::permitted-self-issued`: name constraints are not applied to a
/// self-issued intermediate (a CA's own rollover certificate, RFC 5280 4.2.1.10) but still to
/// the leaf.
#[test]
fn name_constraints_skip_self_issued_intermediates() {
    let (rk, ik, lk) = (key(70), key(71), key(72));
    let ncx = ext(
        &[0x55, 0x1d, 0x1e],
        true,
        &seq(&[&nc(0xa0, b"example.com")]),
    );
    let root = cert("ca", "ca", &rk, Some(&[bc(true), ncx]), &rk);
    // Self-issued (issuer = subject = "ca"), signed by the root's key, with an outside name.
    let rollover = cert(
        "ca",
        "ca",
        &ik,
        Some(&[bc(true), san_dns("not-example.com")]),
        &rk,
    );
    let mut store = RootStore::new();
    store.add_der(root).unwrap();
    let ok_leaf = cert("ca", "leaf", &lk, Some(&[san_dns("example.com")]), &ik);
    let r = verify_server_chain(&[&ok_leaf, &rollover], &host("example.com"), NOW, &store);
    assert!(r.is_ok(), "{r:?}");
    // The leaf itself is still constrained.
    let bad_leaf = cert("ca", "leaf", &lk, Some(&[san_dns("other.com")]), &ik);
    let r = verify_server_chain(&[&bad_leaf, &rollover], &host("other.com"), NOW, &store);
    assert_eq!(r.err(), Some(CertError::NameConstraintViolation));
    // A non-self-issued intermediate with an outside name is constrained.
    let ica = cert(
        "ca",
        "ica",
        &ik,
        Some(&[bc(true), san_dns("not-example.com")]),
        &rk,
    );
    let leaf2 = cert("ica", "leaf", &lk, Some(&[san_dns("example.com")]), &ik);
    let r = verify_server_chain(&[&leaf2, &ica], &host("example.com"), NOW, &store);
    assert_eq!(r.err(), Some(CertError::NameConstraintViolation));
}

// ---- item 4: PEM is linear ----------------------------------------------------------------

#[test]
fn pem_scan_is_linear() {
    let t0 = Instant::now();
    let mut t = b"-----BEGIN CERTIFICATE-----\n".repeat(100_000);
    t.extend_from_slice(b"-----END CERTIFICATE-----\n");
    assert!(vibe_tls::pem::certificates(&t).is_empty());
    // Dashes everywhere (each a possible marker start).
    let dashes = vec![b'-'; 3_000_000];
    assert!(vibe_tls::pem::certificates(&dashes).is_empty());
    let el = t0.elapsed();
    // Quadratic scanning took minutes on the first input; linear is milliseconds.
    assert!(el.as_secs() < 5, "{el:?}");
    // The last of many unterminated BEGINs still opens the block an END closes.
    let k = key(50);
    let c = cert("x", "x", &k, Some(&[bc(true)]), &k);
    let mut t = b"-----BEGIN CERTIFICATE-----\n".repeat(1000);
    t.extend_from_slice(base64(&c).as_bytes());
    t.extend_from_slice(b"\n-----END CERTIFICATE-----\n");
    assert_eq!(vibe_tls::pem::certificates(&t), vec![c]);
}

// ---- item 13: iPAddress SAN lengths ------------------------------------------------------

#[test]
fn ip_address_san_lengths() {
    let rk = key(60);
    let root = cert("root", "root", &rk, Some(&[bc(true)]), &rk);
    let mk = |ip: &[u8]| cert("root", "leaf", &key(61), Some(&[san_ip(ip)]), &rk);
    let ok4 = mk(&[10, 0, 2, 2]);
    assert_eq!(check(&[&root], &[&ok4], "10.0.2.2"), Ok(()));
    assert_eq!(
        check(&[&root], &[&ok4], "10.0.2.3"),
        Err(CertError::HostnameMismatch)
    );
    // An IPv6 entry parses and never matches an IPv4 host, even one sharing its prefix.
    let ok16 = mk(&[10, 0, 2, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert!(Cert::parse(&ok16).is_ok());
    assert_eq!(
        check(&[&root], &[&ok16], "10.0.2.2"),
        Err(CertError::HostnameMismatch)
    );
    // Neither 4 nor 16 bytes: the certificate is malformed, whatever the host.
    for bad in [
        &[10u8, 0, 2][..],
        &[10, 0, 2, 2, 0],
        &[],
        &[10; 15],
        &[10; 17],
    ] {
        let c = mk(bad);
        assert_eq!(
            Cert::parse(&c).err(),
            Some(CertError::BadEncoding),
            "{bad:?}"
        );
        assert_eq!(
            check(&[&root], &[&c], "10.0.2.2"),
            Err(CertError::BadEncoding)
        );
    }
}

// ---- describe -----------------------------------------------------------------------------

#[test]
fn names_as_text() {
    let n = seq(&[
        &tlv(
            0x31,
            &seq(&[&[0x06, 0x03, 0x55, 0x04, 0x06], &tlv(0x13, b"US")]),
        ),
        &tlv(
            0x31,
            &seq(&[
                &[0x06, 0x03, 0x55, 0x04, 0x0a],
                &tlv(0x0c, "Ex\u{e9} \\ Co".as_bytes()),
            ]),
        ),
        &tlv(
            0x31,
            &seq(&[&[0x06, 0x03, 0x2a, 0x03, 0x04], &tlv(0x13, b"a\x01b")]),
        ),
    ]);
    assert_eq!(
        name::describe(&n),
        "C=US, O=Ex\u{e9} \\x5c Co, 1.2.3.4=a\\x01b"
    );
    assert_eq!(name::describe(&dn("host")), "CN=host");
    assert_eq!(name::describe(b""), "<malformed name>");
    assert_eq!(name::describe(&[0x30, 0x05, 1]), "<malformed name>");
    let long = dn(&"x".repeat(1000));
    let d = name::describe(&long);
    assert!(
        d.starts_with("CN=xxx") && d.ends_with("...") && d.len() < 300,
        "{d}"
    );
    assert_eq!(vibe_tls::x509::cert::subject_of(&long), None);
    let k = key(70);
    let c = cert("iss", "subj", &k, Some(&[bc(true)]), &k);
    assert_eq!(
        name::describe(vibe_tls::x509::cert::subject_of(&c).unwrap()),
        "CN=subj"
    );
}

// ---- round 4 ------------------------------------------------------------------------------

fn eku(oids: &[&[u8]]) -> Vec<u8> {
    let list: Vec<Vec<u8>> = oids.iter().map(|o| tlv(0x06, o)).collect();
    let refs: Vec<&[u8]> = list.iter().map(|x| x.as_slice()).collect();
    ext(&[0x55, 0x1d, 0x25], false, &seq(&refs))
}
const CLIENT_AUTH: &[u8] = &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x02];
const SERVER_AUTH: &[u8] = &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01];
const EMAIL_PROT: &[u8] = &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x04];
const ANY_EKU: &[u8] = &[0x55, 0x1d, 0x25, 0x00];

fn pem(d: &[u8]) -> String {
    format!(
        "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
        base64(d)
    )
}

/// Second review's PoC: a user adds the CA of their VPN/client certificates (cA TRUE, EKU
/// clientAuth only). It is pinned, not a CA: its EKU is the only statement of purpose a user
/// certificate has. Neither directly, nor as a cross-signed intermediate under a trusted
/// root, nor with both copies around, does it issue server certificates; nor does an
/// S/MIME-only CA.
#[test]
fn client_auth_only_user_ca_is_pinned() {
    let ck = key(40);
    let ca = cert(
        "corp-client-ca",
        "corp-client-ca",
        &ck,
        Some(&[bc(true), eku(&[CLIENT_AUTH])]),
        &ck,
    );
    let mut s = RootStore::new();
    let added = s.add_pem(pem(&ca).as_bytes());
    assert_eq!(added[0].outcome, Ok(UserCert::Pinned));
    assert_eq!(added[0].why, Some("extKeyUsage without serverAuth"));
    let leaf = cert(
        "corp-client-ca",
        "bank",
        &key(41),
        Some(&[san_dns("bank.example"), eku(&[SERVER_AUTH])]),
        &ck,
    );
    assert_eq!(
        check(&[&ca], &[&leaf], "bank.example"),
        Err(CertError::UnknownIssuer)
    );
    // The same CA as an intermediate under another (good) root: EKU chaining refuses it.
    let rk = key(42);
    let root = cert("root", "root", &rk, Some(&[bc(true)]), &rk);
    let inter = cert(
        "root",
        "corp-client-ca",
        &ck,
        Some(&[bc(true), eku(&[CLIENT_AUTH])]),
        &rk,
    );
    assert_eq!(
        check(&[&root], &[&leaf, &inter], "bank.example"),
        Err(CertError::BadExtendedKeyUsage)
    );
    // Both: the user copy is no anchor, the cross-sign is refused.
    assert!(check(&[&root, &ca], &[&leaf, &inter], "bank.example").is_err());
    // S/MIME-only.
    let ca_m = cert(
        "smime",
        "smime",
        &ck,
        Some(&[bc(true), eku(&[EMAIL_PROT])]),
        &ck,
    );
    assert_eq!(RootStore::new().add_der(ca_m.clone()), Ok(UserCert::Pinned));
    let leaf_m = cert(
        "smime",
        "x",
        &key(43),
        Some(&[san_dns("bank.example")]),
        &ck,
    );
    assert_eq!(
        check(&[&ca_m], &[&leaf_m], "bank.example"),
        Err(CertError::UnknownIssuer)
    );
    // An EKU listing serverAuth, or anyExtendedKeyUsage, or none: a CA.
    for e in [
        Some(eku(&[CLIENT_AUTH, SERVER_AUTH])),
        Some(eku(&[ANY_EKU])),
        None,
    ] {
        let mut exts = vec![bc(true)];
        exts.extend(e);
        let ca2 = cert("corp-ca", "corp-ca", &ck, Some(&exts), &ck);
        let mut s = RootStore::new();
        let added = s.add_pem(pem(&ca2).as_bytes());
        assert_eq!((added[0].outcome, added[0].why), (Ok(UserCert::Ca), None));
        let leaf2 = cert(
            "corp-ca",
            "bank",
            &key(44),
            Some(&[san_dns("bank.example")]),
            &ck,
        );
        assert_eq!(check(&[&ca2], &[&leaf2], "bank.example"), Ok(()));
    }
    // The reasons of the other two rules.
    let no_ca = cert("a", "a", &ck, Some(&[san_dns("a.test")]), &ck);
    let no_certsign = cert("b", "b", &ck, Some(&[bc(true), ku(&[0])]), &ck);
    let mut s = RootStore::new();
    let whys: Vec<_> = [no_ca, no_certsign]
        .iter()
        .map(|c| s.add_pem(pem(c).as_bytes())[0].why)
        .collect();
    assert_eq!(
        whys,
        [
            Some("no basicConstraints cA=TRUE"),
            Some("keyUsage without keyCertSign")
        ]
    );
    // A refused certificate has no reason (its outcome says it).
    let refused = s.add_pem(pem(b"\x30\x03\x02\x01\x00").as_bytes());
    assert!(refused[0].outcome.is_err() && refused[0].why.is_none());
}

/// Each certificate of a user file is classified on its own (documented in roots.rs): a
/// device's fullchain.pem (its certificate, then the private CA that issued it) makes that
/// CA trusted for every name it signs. This test states the behaviour.
#[test]
fn fullchain_file_makes_its_ca_global() {
    let ck = key(50);
    let ca = cert("nas-ca", "nas-ca", &ck, Some(&[bc(true)]), &ck);
    let nas = cert(
        "nas-ca",
        "nas",
        &key(51),
        Some(&[san_dns("nas.local.test")]),
        &ck,
    );
    let text = format!("{}{}", pem(&nas), pem(&ca));
    let mut s = RootStore::new();
    let added = s.add_pem(text.as_bytes());
    let outcomes: Vec<_> = added.iter().map(|a| a.outcome).collect();
    assert_eq!(outcomes, [Ok(UserCert::Pinned), Ok(UserCert::Ca)]);
    let other = cert(
        "nas-ca",
        "bank",
        &key(52),
        Some(&[san_dns("bank.example")]),
        &ck,
    );
    let r = verify_server_chain(&[&other], &host("bank.example"), NOW, &s).map(|_| ());
    assert_eq!(r, Ok(()));
}

/// Pinned leaves still get every leaf check, and never issue.
#[test]
fn pinned_leaf_checks() {
    let k = key(60);
    let ok = cert("box", "box", &k, Some(&[san_dns("box.test")]), &k);
    let expired = cert_with(
        "box",
        "box",
        &k,
        Some(&[san_dns("box.test")]),
        &k,
        b"250101000000Z",
    );
    let no_ds = cert("box", "box", &k, Some(&[san_dns("box.test"), ku(&[2])]), &k);
    let crit = cert(
        "box",
        "box",
        &k,
        Some(&[san_dns("box.test"), ext(&[0x2a, 0x03], true, &[0x05, 0x00])]),
        &k,
    );
    let client_only = cert(
        "box",
        "box",
        &k,
        Some(&[san_dns("box.test"), eku(&[CLIENT_AUTH])]),
        &k,
    );
    let cases = [
        (&ok, Ok(())),
        (&expired, Err(CertError::Expired)),
        (&no_ds, Err(CertError::BadKeyUsage)),
        (&crit, Err(CertError::UnknownCriticalExtension)),
        (&client_only, Err(CertError::BadExtendedKeyUsage)),
    ];
    for (i, (c, want)) in cases.into_iter().enumerate() {
        assert_eq!(check(&[c], &[c], "box.test"), want, "case {i}");
        assert!(check(&[c], &[c], "other.test").is_err(), "case {i}");
    }
    assert_eq!(
        check(&[&ok], &[&ok], "other.test"),
        Err(CertError::HostnameMismatch)
    );
    // Never an issuer, even presented as the intermediate.
    let child = cert("box", "child", &key(61), Some(&[san_dns("child.test")]), &k);
    assert!(check(&[&ok], &[&child, &ok], "child.test").is_err());
    assert!(check(&[&ok], &[&child], "child.test").is_err());
    // cA TRUE without keyCertSign: pinned; accepted as its own leaf, issues nothing.
    let cak = cert(
        "dev",
        "dev",
        &k,
        Some(&[bc(true), ku(&[0]), san_dns("dev.test")]),
        &k,
    );
    assert_eq!(RootStore::new().add_der(cak.clone()), Ok(UserCert::Pinned));
    assert_eq!(check(&[&cak], &[&cak], "dev.test"), Ok(()));
    let c2 = cert("dev", "c", &key(62), Some(&[san_dns("c.test")]), &k);
    assert_eq!(
        check(&[&cak], &[&c2], "c.test"),
        Err(CertError::UnknownIssuer)
    );
}

/// A name-constrained CA issuing a *self-issued leaf* (subject = the CA's own name) outside
/// its constraint: the leaf is always checked (RFC 5280 4.2.1.10 exempts self-issued
/// *intermediates* only).
#[test]
fn nc_self_issued_leaf_is_constrained() {
    let (rk, lk) = (key(80), key(81));
    let ncx = ext(
        &[0x55, 0x1d, 0x1e],
        true,
        &seq(&[&tlv(0xa0, &seq(&[&tlv(0x82, b"example.com")]))]),
    );
    let root = cert("ca", "ca", &rk, Some(&[bc(true), ncx]), &rk);
    let mut store = RootStore::new();
    store.add_der(root).unwrap();
    let leaf = cert("ca", "ca", &lk, Some(&[san_dns("bank.example")]), &rk);
    let r = verify_server_chain(&[&leaf], &host("bank.example"), NOW, &store).map(|_| ());
    assert_eq!(r, Err(CertError::NameConstraintViolation));
    let inside = cert("ca", "ca", &lk, Some(&[san_dns("www.example.com")]), &rk);
    let r = verify_server_chain(&[&inside], &host("www.example.com"), NOW, &store).map(|_| ());
    assert_eq!(r, Ok(()));
}

/// An IPv4-mapped IPv6 entry (`::ffff:a.b.c.d`) is an IPv6 address: it does not match the
/// IPv4 host a.b.c.d (only a 4-byte iPAddress does).
#[test]
fn ipv4_mapped_san_does_not_match() {
    let mapped = tlv(
        0x87,
        &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 10, 0, 2, 2],
    );
    let four = tlv(0x87, &[10, 0, 2, 2]);
    assert_eq!(
        name::san_matches(Some(&mapped), &host("10.0.2.2")),
        Ok(false)
    );
    assert_eq!(name::san_matches(Some(&four), &host("10.0.2.2")), Ok(true));
    let rk = key(63);
    let root = cert("root", "root", &rk, Some(&[bc(true)]), &rk);
    let leaf = cert("root", "leaf", &key(64), Some(&[san_ip(&mapped[2..])]), &rk);
    assert_eq!(
        check(&[&root], &[&leaf], "10.0.2.2"),
        Err(CertError::HostnameMismatch)
    );
}

/// Every SubjectAltName entry carries the exact tag of a GeneralName alternative.
#[test]
fn general_name_tags_have_their_form() {
    let dns = tlv(0x82, b"a.test");
    // Accepted forms.
    for t in [0xa0u8, 0xa3, 0xa4, 0xa5] {
        let e = tlv(t, &seq(&[]));
        assert_eq!(
            name::check_general_names(&[dns.clone(), e].concat()),
            Ok(()),
            "{t:#x}"
        );
    }
    for t in [0x81u8, 0x86, 0x88] {
        let e = tlv(t, b"x");
        assert_eq!(
            name::check_general_names(&[dns.clone(), e].concat()),
            Ok(()),
            "{t:#x}"
        );
    }
    // The other form of each alternative, other classes, out-of-range numbers: refused.
    for t in [
        0x80u8, 0x83, 0x84, 0x85, 0xa1, 0xa2, 0xa6, 0xa7, 0xa8, 0x89, 0xa9, 0x8a, 0x04, 0x0c, 0x30,
        0x41,
    ] {
        let e = tlv(t, b"");
        assert_eq!(
            name::check_general_names(&[dns.clone(), e].concat()),
            Err(CertError::BadEncoding),
            "{t:#x}"
        );
    }
    // In a certificate: the leaf, and an intermediate (skipped as a candidate: no path).
    let rk = key(65);
    let root = cert("root", "root", &rk, Some(&[bc(true)]), &rk);
    let bad_san = ext(&[0x55, 0x1d, 0x11], false, &seq(&[&dns, &tlv(0x80, b"x")]));
    let leaf = cert(
        "root",
        "leaf",
        &key(66),
        Some(std::slice::from_ref(&bad_san)),
        &rk,
    );
    assert_eq!(
        check(&[&root], &[&leaf], "a.test"),
        Err(CertError::BadEncoding)
    );
    let ik = key(67);
    let inter = cert("root", "int", &ik, Some(&[bc(true), bad_san]), &rk);
    let leaf2 = cert("int", "leaf", &key(68), Some(&[san_dns("a.test")]), &ik);
    assert!(check(&[&root], &[&leaf2, &inter], "a.test").is_err());
}

/// Log text for hostile subjects and file names: no raw ESC, C1, bidi override or zero-width
/// character gets through, and the length is bounded.
#[test]
fn describe_and_escape_hostile_text() {
    let atv = |tag: u8, v: &[u8]| seq(&[&[0x06, 0x03, 0x55, 0x04, 0x03], &tlv(tag, v)]);
    let bad = |s: &str| {
        s.chars().any(|c| {
            c.is_control()
                || matches!(
                    c as u32,
                    0xad | 0x61c
                        | 0x180e
                        | 0x200b..=0x200f
                        | 0x2028..=0x202e
                        | 0x2060..=0x206f
                        | 0xfeff
                        | 0xfff9..=0xfffb
                        | 0xe0000..=0xe007f
                )
        })
    };
    for v in [
        atv(0x0c, b"a\x1b[2Jb"),
        atv(0x0c, "corp\u{202e}lanretni".as_bytes()),
        atv(0x0c, "ba\u{200b}nk".as_bytes()),
        atv(0x0c, "x\u{9b}31m".as_bytes()),
        atv(0x13, b"a\x1bb"),
        atv(0x1e, &[0x20, 0x2e, 0x00, 0x41]),
        atv(0x0c, "t\u{e0041}ag\u{feff}\u{ad}\u{2066}".as_bytes()),
    ] {
        let d = name::describe(&seq(&[&tlv(0x31, &v)]));
        assert!(!bad(&d), "{d:?}");
    }
    assert_eq!(
        name::describe(&seq(&[&tlv(0x31, &atv(0x0c, "corp\u{202e}x".as_bytes()))])),
        "CN=corp\\u{202e}x"
    );
    // File names: any bytes.
    let e = name::escape_for_log(b"\x1b[8mevil\xff\\.pem\xe2\x80\x8b", 100);
    assert_eq!(e, "\\x1b[8mevil\\xff\\x5c.pem\\u{200b}");
    for b in 0u8..=255 {
        let e = name::escape_for_log(&[b'a', b, b'z'], 100);
        assert!(!bad(&e), "{b:#x}: {e:?}");
    }
    for c in [
        '\u{0085}',
        '\u{061c}',
        '\u{180e}',
        '\u{2028}',
        '\u{fff9}',
        '\u{e007f}',
    ] {
        let e = name::escape_for_log(c.to_string().as_bytes(), 100);
        assert!(e.starts_with('\\') && !bad(&e), "{c:?}: {e:?}");
    }
    // Ordinary text is kept; length bounded.
    assert_eq!(
        name::escape_for_log("Zürich CA.pem".as_bytes(), 100),
        "Zürich CA.pem"
    );
    let long = name::escape_for_log(&[b'x'; 10_000], 64);
    assert_eq!(long.chars().count(), 64 + 3);
    assert!(long.ends_with("..."));
    let long = name::escape_for_log(&[0x1b; 10_000], 64);
    assert_eq!(long.chars().count(), 64 + 3);
}
