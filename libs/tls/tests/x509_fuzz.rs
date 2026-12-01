//! Robustness of the certificate-side parsers on hostile input (deterministic, fixed seeds):
//! DER, certificates, algorithms and keys, GeneralNames, name constraints, PEM, root store
//! files. Never a panic; bounded work. Plus the root store's format and lookups.

use std::collections::BTreeSet;
use std::path::Path;

use vibe_tls::der;
use vibe_tls::pem;
use vibe_tls::roots::{self, RootStore, RootsError, UserCert};
use vibe_tls::x509::cert::Cert;
use vibe_tls::x509::{CertError, ServerName, TrustAnchors, alg, name};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }

    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
}

fn corpus_certs() -> Vec<Vec<u8>> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/x509/certs");
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    names.sort();
    names.iter().map(|p| std::fs::read(p).unwrap()).collect()
}

/// Every parser on one input: must return, never panic.
fn exercise(input: &[u8]) {
    let _ = der::split_tlv(input);
    let mut r = der::Reader::new(input);
    while r.any().is_ok() {}
    if let Ok(c) = Cert::parse(input) {
        let _ = alg::public_key(c.spki);
        let _ = alg::signature_algorithm(c.sig_alg);
        let host = ServerName::parse("tls.test").unwrap();
        let _ = name::san_matches(c.san, &host);
        if let Some(nc) = c.name_constraints {
            let _ = name::check_name_constraints(nc, c.san);
        }
    }
    let _ = alg::public_key(input);
    let _ = alg::signature_algorithm(input);
    let _ = name::check_general_names(input);
    let _ = name::check_name_constraints(input, Some(input));
    let _ = der::named_bits(input);
    let _ = pem::base64_decode(input);
    let _ = RootStore::from_vec(input.to_vec());
}

#[test]
fn random_inputs() {
    let mut rng = Rng(0xdead_beef_0001);
    for _ in 0..20_000 {
        let n = rng.below(300);
        let mut b = rng.bytes(n);
        // Bias towards plausible DER: a SEQUENCE header in front, sometimes.
        if rng.below(2) == 0 && b.len() > 2 {
            b[0] = 0x30;
            b[1] = (b.len() - 2).min(127) as u8;
        }
        exercise(&b);
    }
}

#[test]
fn mutated_certificates() {
    let certs = corpus_certs();
    let mut rng = Rng(0x1234_5678_9abc);
    let mut parsed = 0;
    for _ in 0..30_000 {
        let mut c = certs[rng.below(certs.len())].clone();
        for _ in 0..1 + rng.below(4) {
            let i = rng.below(c.len());
            match rng.below(5) {
                0 => c[i] ^= 1 << rng.below(8),
                1 => c[i] = rng.next() as u8,
                2 => c.insert(i, rng.next() as u8),
                3 => c.truncate(i.max(1)),
                _ => c[i] = c[i].wrapping_add(1),
            }
        }
        exercise(&c);
        parsed += Cert::parse(&c).is_ok() as usize;
    }
    eprintln!("30000 mutated certificates, {parsed} still parse");
}

/// Deep nesting costs nothing: the parser never recurses on its own.
#[test]
fn deep_nesting_and_huge_lengths() {
    let mut v = vec![0x05, 0x00];
    for _ in 0..10_000 {
        let n = v.len();
        let mut h = vec![0x30];
        if n < 128 {
            h.push(n as u8);
        } else {
            let b = (n as u32).to_be_bytes();
            let skip = b.iter().position(|&x| x != 0).unwrap();
            h.push(0x80 | (4 - skip) as u8);
            h.extend_from_slice(&b[skip..]);
        }
        h.extend_from_slice(&v);
        v = h;
    }
    exercise(&v);
    assert_eq!(Cert::parse(&v).unwrap_err(), CertError::BadEncoding);
    // Lengths claiming 4 GiB.
    exercise(&[0x30, 0x84, 0xff, 0xff, 0xff, 0xff, 0x00]);
    exercise(&[0x30, 0x84, 0x7f, 0xff, 0xff, 0xff]);
}

#[test]
fn der_strictness_on_a_real_certificate() {
    let certs = corpus_certs();
    let c = certs.iter().find(|c| Cert::parse(c).is_ok()).unwrap();
    // Re-encode the outer length in long form with a leading zero byte: refused.
    let (t, _) = der::split_tlv(c).unwrap();
    let mut v = vec![0x30, 0x83, 0x00];
    v.extend_from_slice(&(t.value.len() as u16).to_be_bytes());
    v.extend_from_slice(t.value);
    assert_eq!(Cert::parse(&v).unwrap_err(), CertError::BadEncoding);
    // Indefinite length + end-of-contents: refused.
    let mut v = vec![0x30, 0x80];
    v.extend_from_slice(t.value);
    v.extend_from_slice(&[0, 0]);
    assert_eq!(Cert::parse(&v).unwrap_err(), CertError::BadEncoding);
    // Trailing data after the certificate: refused.
    let mut v = c.clone();
    v.push(0);
    assert_eq!(Cert::parse(&v).unwrap_err(), CertError::BadEncoding);
}

#[test]
fn pem_round_trip_and_garbage() {
    let certs = corpus_certs();
    let mut text = b"# a bundle\n".to_vec();
    for c in certs.iter().take(5) {
        text.extend_from_slice(b"Title\n-----BEGIN CERTIFICATE-----\n");
        let b = base64(c);
        for chunk in b.as_bytes().chunks(64) {
            text.extend_from_slice(chunk);
            text.push(b'\n');
        }
        text.extend_from_slice(b"-----END CERTIFICATE-----\n\n");
    }
    assert_eq!(pem::certificates(&text), certs[..5].to_vec());
    let mut rng = Rng(99);
    for _ in 0..2000 {
        let mut t = text.clone();
        let i = rng.below(t.len());
        t[i] = rng.next() as u8;
        let got = pem::certificates(&t);
        assert!(got.len() <= 5);
    }
}

fn base64(d: &[u8]) -> String {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for ch in d.chunks(3) {
        let b = [ch[0], *ch.get(1).unwrap_or(&0), *ch.get(2).unwrap_or(&0)];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        for k in 0..4 {
            if k <= ch.len() {
                s.push(A[(n >> (18 - 6 * k)) as usize & 63] as char);
            } else {
                s.push('=');
            }
        }
    }
    s
}

struct Found(Vec<Vec<u8>>);

fn lookup(store: &dyn TrustAnchors, subject: &[u8]) -> Found {
    let mut v = Vec::new();
    store.find(subject, &mut |d| {
        v.push(d.to_vec());
        false
    });
    Found(v)
}

#[test]
fn root_store_build_and_lookup() {
    let certs = corpus_certs();
    let ca_idx = certs
        .iter()
        .position(|c| Cert::parse(c).is_ok_and(|p| p.may_issue()))
        .unwrap();
    let mut input = certs.clone();
    input.push(certs[ca_idx].clone()); // a duplicate
    input.push(b"not a certificate".to_vec());
    let (file, skipped) = roots::build_file(&input);
    let skipped_idx: BTreeSet<usize> = skipped.iter().map(|&(i, _)| i).collect();
    assert!(skipped.contains(&(input.len() - 2, CertError::DuplicateCertificate)));
    assert!(skipped.contains(&(input.len() - 1, CertError::BadEncoding)));
    // The corpus has a 1024-bit key and an oversized certificate: both left out.
    assert!(skipped.iter().any(|&(_, e)| e == CertError::WeakKey));
    // Certificates that say they cannot issue: cA FALSE, keyUsage without keyCertSign.
    assert!(skipped.iter().any(|&(_, e)| e == CertError::NotCa));
    assert!(skipped.iter().any(|&(_, e)| e == CertError::BadKeyUsage));
    let store = RootStore::from_vec(file.clone()).unwrap();
    assert_eq!(store.len() + skipped.len(), input.len());
    for (i, c) in input.iter().enumerate() {
        let Ok(p) = Cert::parse(c) else { continue };
        let found = lookup(&store, p.subject);
        if skipped_idx.contains(&i) && i < certs.len() {
            assert!(!found.0.contains(c));
        } else {
            assert!(found.0.contains(c), "cert {i} not found");
            assert!(
                found
                    .0
                    .iter()
                    .all(|d| Cert::parse(d).unwrap().subject == p.subject)
            );
        }
    }
    assert!(lookup(&store, b"\x30\x00").0.is_empty());
    // Static (zero-copy) loading of the same bytes.
    let leaked: &'static [u8] = Box::leak(file.into_boxed_slice());
    assert_eq!(RootStore::from_static(leaked).unwrap().len(), store.len());
    // User roots next to the file.
    let mut s = RootStore::from_static(leaked).unwrap();
    let (k, c) = (ca_idx, &certs[ca_idx]);
    assert!(!skipped_idx.contains(&k));
    assert_eq!(s.add_der(c.clone()), Ok(UserCert::Ca));
    assert_eq!(s.len(), store.len() + 1);
    let subject = Cert::parse(&certs[k]).unwrap().subject;
    assert_eq!(lookup(&s, subject).0.iter().filter(|d| *d == c).count(), 2);
}

#[test]
fn user_roots() {
    let certs = corpus_certs();
    let mut s = RootStore::new();
    assert!(s.is_empty());
    let (mut added, mut pinned) = (0, 0);
    for c in &certs {
        if let Ok(kind) = s.add_der(c.clone()) {
            added += 1;
            pinned += (kind == UserCert::Pinned) as usize;
            assert_eq!(s.add_der(c.clone()), Err(CertError::DuplicateCertificate));
        }
    }
    assert_eq!(s.len(), added);
    assert!(pinned > 0 && pinned < added);
    for c in &certs {
        if let Ok(p) = Cert::parse(c)
            && alg::public_key(p.spki).is_ok()
        {
            // Only CA certificates are offered as issuers; the others are pinned.
            let issuing = lookup(&s, p.subject).0.contains(c);
            assert_eq!(issuing, p.may_issue(), "{}", name::describe(p.subject));
            assert_eq!(s.is_pinned(c), !p.may_issue());
        }
    }
    assert_eq!(s.add_der(b"junk".to_vec()), Err(CertError::BadEncoding));
}

#[test]
fn corrupted_store_files() {
    let certs = corpus_certs();
    let (file, _) = roots::build_file(&certs[..20]);
    assert!(RootStore::from_vec(file.clone()).is_ok());
    // Every truncation fails (the last certificate reaches the end of the file).
    for n in 0..file.len() {
        assert!(
            RootStore::from_vec(file[..n].to_vec()).is_err(),
            "truncated at {n}"
        );
    }
    let mut f = file.clone();
    f[0] ^= 1;
    assert_eq!(RootStore::from_vec(f).err(), Some(RootsError::BadMagic));
    let mut f = file.clone();
    f[8] = 2;
    assert_eq!(
        RootStore::from_vec(f).err(),
        Some(RootsError::UnsupportedVersion)
    );
    let mut f = file.clone();
    f[12..16].copy_from_slice(&5000u32.to_le_bytes());
    assert_eq!(RootStore::from_vec(f).err(), Some(RootsError::TooMany));
    // Swap two index entries with different subjects: unsorted.
    let count = u32::from_le_bytes(file[12..16].try_into().unwrap()) as usize;
    let subj = |f: &[u8], i: usize| {
        let e = 16 + 16 * i;
        let o = u32::from_le_bytes(f[e..e + 4].try_into().unwrap()) as usize;
        let l = u32::from_le_bytes(f[e + 4..e + 8].try_into().unwrap()) as usize;
        f[o..o + l].to_vec()
    };
    let j = (1..count)
        .find(|&j| subj(&file, 0) != subj(&file, j))
        .unwrap();
    let mut f = file.clone();
    let (a, b) = (16, 16 + 16 * j);
    let ea: Vec<u8> = f[a..a + 16].to_vec();
    let eb: Vec<u8> = f[b..b + 16].to_vec();
    f[a..a + 16].copy_from_slice(&eb);
    f[b..b + 16].copy_from_slice(&ea);
    assert_eq!(RootStore::from_vec(f).err(), Some(RootsError::Unsorted));
    // An offset pointing into the index, a subject outside its certificate, a huge length.
    let co = u32::from_le_bytes(file[24..28].try_into().unwrap());
    for (field, v) in [
        (8, 0u32),
        (8, 16),
        (0, co - 1),
        (0, 0),
        (4, 100_000),
        (4, 0),
        (12, 0),
        (12, 70_000),
        (0, u32::MAX),
    ] {
        let mut f = file.clone();
        f[16 + field..16 + field + 4].copy_from_slice(&v.to_le_bytes());
        assert_eq!(
            RootStore::from_vec(f).err(),
            Some(RootsError::BadEntry),
            "field {field} = {v}"
        );
    }
    // A certificate longer than any certificate may be, inside the file.
    let mut big = b"VIBEROOT".to_vec();
    big.extend_from_slice(&1u32.to_le_bytes());
    big.extend_from_slice(&1u32.to_le_bytes());
    for v in [36u32, 4, 32, 20_000] {
        big.extend_from_slice(&v.to_le_bytes());
    }
    big.resize(32 + 20_000, 0x30);
    assert_eq!(
        RootStore::from_vec(big.clone()).err(),
        Some(RootsError::BadEntry)
    );
    big[28..32].copy_from_slice(&16_000u32.to_le_bytes());
    assert!(RootStore::from_vec(big).is_ok());
    // Random corruption of the header and index: an error, or a store whose lookups do not
    // panic.
    let mut rng = Rng(4242);
    let index_end = 16 + 16 * count;
    for _ in 0..5000 {
        let mut f = file.clone();
        for _ in 0..1 + rng.below(3) {
            let i = rng.below(index_end);
            f[i] = rng.next() as u8;
        }
        if let Ok(s) = RootStore::from_vec(f) {
            for c in certs.iter().take(20) {
                if let Ok(p) = Cert::parse(c) {
                    let _ = lookup(&s, p.subject);
                }
            }
        }
    }
}
