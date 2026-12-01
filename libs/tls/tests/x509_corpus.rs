//! Path validation against the OpenSSL-made corpus (`tests/x509/gen_corpus.py`; committed
//! copy in `tests/data/x509/`, fixed validity and `now`), through both trust-anchor sources
//! (a plain list and a [`RootStore`] file), plus deterministic chain mutations.
//!
//! ```sh
//! cargo test -p vibe-tls --test x509_corpus
//! cargo test -p vibe-tls --release --test x509_corpus -- --ignored   # regenerate live
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use vibe_tls::roots::{self, RootStore};
use vibe_tls::x509::{CertError, ServerName, TrustAnchors, verify_server_chain};

struct Case {
    name: String,
    host: String,
    now: u64,
    expect: String,
    chain: Vec<String>,
    anchors: Vec<String>,
}

struct Corpus {
    certs: BTreeMap<String, Vec<u8>>,
    cases: Vec<Case>,
}

fn load(dir: &Path) -> Corpus {
    let mut certs = BTreeMap::new();
    for e in std::fs::read_dir(dir.join("certs")).unwrap() {
        let p = e.unwrap().path();
        let n = p.file_stem().unwrap().to_str().unwrap().to_string();
        certs.insert(n, std::fs::read(&p).unwrap());
    }
    let manifest = std::fs::read_to_string(dir.join("manifest.txt")).unwrap();
    let cases = manifest
        .lines()
        .filter(|l| !l.starts_with('#') && !l.is_empty())
        .map(|l| {
            let f: Vec<&str> = l.split(' ').collect();
            assert_eq!(f.len(), 6, "{l}");
            let list = |s: &str| s.split(',').map(String::from).collect::<Vec<_>>();
            Case {
                name: f[0].into(),
                host: f[1].into(),
                now: f[2].parse().unwrap(),
                expect: f[3].into(),
                chain: list(f[4]),
                anchors: list(f[5]),
            }
        })
        .collect();
    Corpus { certs, cases }
}

/// Anchors as a plain list (the trait's simplest implementation).
struct List(Vec<Vec<u8>>);

impl TrustAnchors for List {
    fn find(&self, subject: &[u8], f: &mut dyn FnMut(&[u8]) -> bool) {
        for der in &self.0 {
            if let Ok(c) = vibe_tls::x509::cert::Cert::parse(der)
                && c.subject == subject
                && f(der)
            {
                return;
            }
        }
    }
}

fn verdict(r: Result<impl Sized, CertError>) -> String {
    match r {
        Ok(_) => "ok".into(),
        Err(e) => format!("{e:?}"),
    }
}

fn run_corpus(dir: &Path) {
    let c = load(dir);
    assert!(c.cases.len() >= 80, "corpus too small");
    let mut seen = BTreeMap::<String, usize>::new();
    for case in &c.cases {
        let chain: Vec<&[u8]> = case.chain.iter().map(|n| c.certs[n].as_slice()).collect();
        let anchors: Vec<Vec<u8>> = case.anchors.iter().map(|n| c.certs[n].clone()).collect();
        let name = ServerName::parse(&case.host).unwrap();
        let list = List(anchors.clone());
        let got = verdict(verify_server_chain(&chain, &name, case.now, &list));
        assert_eq!(got, case.expect, "case {} (list anchors)", case.name);
        // As system roots (a store file): the file leaves out anchors that say they cannot
        // issue, and then there is no issuer at all.
        let (file, skipped) = roots::build_file(&anchors);
        assert!(
            skipped
                .iter()
                .all(|&(_, e)| matches!(e, CertError::NotCa | CertError::BadKeyUsage)),
            "case {}: anchors refused {skipped:?}",
            case.name
        );
        let store = RootStore::from_vec(file).unwrap();
        let got = verdict(verify_server_chain(&chain, &name, case.now, &store));
        let want = if skipped.is_empty() {
            case.expect.as_str()
        } else {
            "UnknownIssuer"
        };
        assert_eq!(got, want, "case {} (root store)", case.name);
        // As user certificates: only those that may issue are anchors; the others are
        // pinned and can only ever be the server's own certificate.
        let mut user = RootStore::new();
        let all_issue = anchors
            .iter()
            .all(|a| user.add_der(a.clone()) == Ok(roots::UserCert::Ca));
        let got = verdict(verify_server_chain(&chain, &name, case.now, &user));
        if all_issue {
            assert_eq!(got, case.expect, "case {} (user anchors)", case.name);
        } else {
            assert_ne!(got, "ok", "case {} (user anchors, pinned)", case.name);
        }
        *seen.entry(case.expect.clone()).or_default() += 1;
    }
    eprintln!("{} cases: {seen:?}", c.cases.len());
    // Every error the validator can report on a chain appears at least once.
    for e in [
        "ok",
        "BadEncoding",
        "UnknownIssuer",
        "Expired",
        "NotYetValid",
        "HostnameMismatch",
        "BadSignature",
        "WeakAlgorithm",
        "WeakKey",
        "NotCa",
        "PathLenExceeded",
        "BadKeyUsage",
        "BadExtendedKeyUsage",
        "UnknownCriticalExtension",
        "NameConstraintViolation",
        "UnsupportedNameConstraint",
        "ChainTooLong",
        "CaUsedAsLeaf",
    ] {
        assert!(seen.contains_key(e), "no case expects {e}");
    }
}

fn data_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/x509")
}

#[test]
fn corpus() {
    run_corpus(&data_dir());
}

#[test]
#[ignore]
fn corpus_live() {
    let out = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/tls-x509-corpus-live");
    let _ = std::fs::remove_dir_all(&out);
    let st = Command::new("/opt/homebrew/bin/python3")
        .arg("-I")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/x509/gen_corpus.py"))
        .arg("corpus")
        .arg(&out)
        .status();
    match st {
        Ok(s) if s.success() => run_corpus(&out),
        Ok(s) => panic!("generator failed: {s}"),
        Err(e) => eprintln!("SKIPPED: no python3 ({e})"),
    }
}

/// A small deterministic generator (xorshift64*).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn mutate(rng: &mut Rng, d: &mut Vec<u8>) {
    if d.is_empty() {
        d.push(rng.next() as u8);
        return;
    }
    let i = rng.below(d.len());
    match rng.below(7) {
        0 => d[i] ^= 1 << rng.below(8),
        1 => d[i] = rng.next() as u8,
        2 => d.insert(i, rng.next() as u8),
        3 => {
            d.remove(i);
        }
        4 => d.truncate(i),
        5 => {
            // Duplicate a short run (a repeated TLV, a stretched length).
            let n = (1 + rng.below(8)).min(d.len() - i);
            let run: Vec<u8> = d[i..i + n].to_vec();
            d.splice(i..i, run);
        }
        _ => {
            // Length bytes are the interesting ones: nudge a byte by one.
            d[i] = d[i].wrapping_add(if rng.below(2) == 0 { 1 } else { 0xff });
        }
    }
}

/// Byte-level mutations of every certificate of valid chains: never a panic, and never a
/// success unless the chain is byte-identical to the original (strict DER leaves no other
/// encoding of the same signed contents, so any change to a TBS, a signature or anything
/// else must fail).
#[test]
fn chain_mutations() {
    let c = load(&data_dir());
    let picks = [
        "good_rsa2048",
        "good_p256",
        "good_p384",
        "good_ed25519",
        "good_pss_sha256",
        "wildcard_ok",
        "nc_ip_ok",
        "pathlen1_at_limit",
    ];
    let mut rng = Rng(0x5eed_1234_abcd_0001);
    let mut total = 0;
    for name in picks {
        let case = c.cases.iter().find(|k| k.name == name).unwrap();
        let orig: Vec<Vec<u8>> = case.chain.iter().map(|n| c.certs[n].clone()).collect();
        let anchors = List(case.anchors.iter().map(|n| c.certs[n].clone()).collect());
        let host = ServerName::parse(&case.host).unwrap();
        for _ in 0..1000 {
            let mut chain = orig.clone();
            let which = rng.below(chain.len());
            for _ in 0..1 + rng.below(3) {
                mutate(&mut rng, &mut chain[which]);
            }
            let refs: Vec<&[u8]> = chain.iter().map(|v| v.as_slice()).collect();
            let r = verify_server_chain(&refs, &host, case.now, &anchors);
            if r.is_ok() {
                assert_eq!(chain, orig, "{name}: a mutated chain verified");
            }
            total += 1;
        }
    }
    eprintln!("{total} mutated chains, none accepted");
}

/// Mutations of certificates the path does not need (the extras of a chain): whatever they
/// become, the path through the others is still found (unreadable ones are skipped, refused
/// ones backtracked past).
#[test]
fn extra_mutations() {
    let c = load(&data_dir());
    let case = c
        .cases
        .iter()
        .find(|k| k.name == "good_extras_unordered")
        .unwrap();
    let orig: Vec<Vec<u8>> = case.chain.iter().map(|n| c.certs[n].clone()).collect();
    let anchors = List(case.anchors.iter().map(|n| c.certs[n].clone()).collect());
    let host = ServerName::parse(&case.host).unwrap();
    // Positions of the extras: everything but the leaf and the RSA intermediate.
    let needed = c.certs["int"].clone();
    let extras: Vec<usize> = (1..orig.len()).filter(|&i| orig[i] != needed).collect();
    assert_eq!(extras.len(), 2);
    let mut rng = Rng(0xe47a);
    for _ in 0..2000 {
        let mut chain = orig.clone();
        let which = extras[rng.below(extras.len())];
        for _ in 0..1 + rng.below(3) {
            mutate(&mut rng, &mut chain[which]);
        }
        let refs: Vec<&[u8]> = chain.iter().map(|v| v.as_slice()).collect();
        assert!(
            verify_server_chain(&refs, &host, case.now, &anchors).is_ok(),
            "a mutated extra broke a valid path"
        );
    }
}

/// Mutations of the anchors: a changed anchor never validates a chain unless unchanged.
#[test]
fn anchor_mutations() {
    let c = load(&data_dir());
    let case = c.cases.iter().find(|k| k.name == "good_p256").unwrap();
    let chain: Vec<&[u8]> = case.chain.iter().map(|n| c.certs[n].as_slice()).collect();
    let orig = c.certs[&case.anchors[0]].clone();
    let host = ServerName::parse(&case.host).unwrap();
    let mut rng = Rng(77);
    for _ in 0..600 {
        let mut a = orig.clone();
        mutate(&mut rng, &mut a);
        let r = verify_server_chain(&chain, &host, case.now, &List(vec![a.clone()]));
        if r.is_ok() {
            // Only bytes outside the anchor's key and subject may change (an anchor is its
            // name and key): it must still parse with the same subject and SPKI.
            let o = vibe_tls::x509::cert::Cert::parse(&orig).unwrap();
            let m = vibe_tls::x509::cert::Cert::parse(&a).unwrap();
            assert_eq!((o.subject, o.spki), (m.subject, m.spki));
        }
    }
}

/// A store that ignores the subject (a buggy `TrustAnchors`): the path builder still
/// requires the anchor's name to be the issuer's.
#[test]
fn sloppy_anchor_store() {
    struct All(Vec<Vec<u8>>);
    impl TrustAnchors for All {
        fn find(&self, _: &[u8], f: &mut dyn FnMut(&[u8]) -> bool) {
            for d in &self.0 {
                if f(d) {
                    return;
                }
            }
        }
    }
    let c = load(&data_dir());
    let k = c.cases.iter().find(|k| k.name == "renamed_root").unwrap();
    let chain: Vec<&[u8]> = k.chain.iter().map(|n| c.certs[n].as_slice()).collect();
    let all = All(vec![c.certs["root_renamed"].clone()]);
    let host = ServerName::parse(&k.host).unwrap();
    assert_eq!(
        verify_server_chain(&chain, &host, k.now, &all).err(),
        Some(CertError::UnknownIssuer)
    );
    // And a leaf is "the anchor" only if it is byte-identical to one.
    let k = c
        .cases
        .iter()
        .find(|k| k.name == "leaf_named_like_anchor")
        .unwrap();
    let chain: Vec<&[u8]> = k.chain.iter().map(|n| c.certs[n].as_slice()).collect();
    let all = All(vec![c.certs["root"].clone()]);
    assert_eq!(
        verify_server_chain(&chain, &host, k.now, &all).err(),
        Some(CertError::UnknownIssuer)
    );
}

/// The CertificateVerify check on the corpus leaves: scheme/key pairing.
#[test]
fn tls13_scheme_pairing() {
    use vibe_tls::x509::scheme::*;
    let c = load(&data_dir());
    let key_of = |case: &str| {
        let k = c.cases.iter().find(|k| k.name == case).unwrap();
        let chain: Vec<&[u8]> = k.chain.iter().map(|n| c.certs[n].as_slice()).collect();
        let anchors = List(k.anchors.iter().map(|n| c.certs[n].clone()).collect());
        verify_server_chain(
            &chain,
            &ServerName::parse(&k.host).unwrap(),
            k.now,
            &anchors,
        )
        .unwrap()
    };
    let rsa = key_of("good_rsa2048");
    let p256 = key_of("good_p256");
    let p384 = key_of("good_p384");
    let ed = key_of("good_ed25519");
    let all = [
        RSA_PKCS1_SHA256,
        RSA_PKCS1_SHA384,
        RSA_PKCS1_SHA512,
        ECDSA_SECP256R1_SHA256,
        ECDSA_SECP384R1_SHA384,
        RSA_PSS_RSAE_SHA256,
        RSA_PSS_RSAE_SHA384,
        RSA_PSS_RSAE_SHA512,
        ED25519,
        0x0201, // rsa_pkcs1_sha1
        0x0203, // ecdsa_sha1
        0x0603, // ecdsa_secp521r1_sha512
        0x0809, // rsa_pss_pss_sha256
        0x0808, // ed448
    ];
    for (key, ok) in [
        (
            &rsa,
            &[
                RSA_PSS_RSAE_SHA256,
                RSA_PSS_RSAE_SHA384,
                RSA_PSS_RSAE_SHA512,
            ][..],
        ),
        (&p256, &[ECDSA_SECP256R1_SHA256][..]),
        (&p384, &[ECDSA_SECP384R1_SHA384][..]),
        (&ed, &[ED25519][..]),
    ] {
        for s in all {
            let r = key.verify_tls13(s, b"message", &[0u8; 64]);
            if ok.contains(&s) {
                assert_eq!(r, Err(CertError::BadSignature), "{s:04x}");
            } else {
                assert_eq!(r, Err(CertError::SchemeMismatch), "{s:04x}");
            }
        }
    }
    for s in CERTIFICATE_VERIFY {
        assert!(SIGNATURE_ALGORITHMS.contains(s));
    }
    assert!(!CERTIFICATE_VERIFY.contains(&RSA_PKCS1_SHA256));
}

#[test]
#[ignore]
fn timings() {
    let c = load(&data_dir());
    for name in ["good_rsa2048", "good_p256", "good_p384", "good_ed25519"] {
        let k = c.cases.iter().find(|k| k.name == name).unwrap();
        let chain: Vec<&[u8]> = k.chain.iter().map(|n| c.certs[n].as_slice()).collect();
        let (file, _) = roots::build_file(
            &k.anchors
                .iter()
                .map(|n| c.certs[n].clone())
                .collect::<Vec<_>>(),
        );
        let store = RootStore::from_vec(file).unwrap();
        let host = ServerName::parse(&k.host).unwrap();
        let t = std::time::Instant::now();
        let n = 200;
        for _ in 0..n {
            verify_server_chain(&chain, &host, k.now, &store).unwrap();
        }
        eprintln!("{name}: {:?} per 3-certificate chain", t.elapsed() / n);
    }
}

/// The certificate set for TLS interop servers (`gen_corpus.py server`), checked with this
/// verifier at the current time.
#[test]
#[ignore]
fn server_set_live() {
    let out = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/tls-x509-server-live");
    let _ = std::fs::remove_dir_all(&out);
    let st = Command::new("/opt/homebrew/bin/python3")
        .arg("-I")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/x509/gen_corpus.py"))
        .arg("server")
        .arg(&out)
        .status();
    match st {
        Ok(s) if s.success() => {}
        Ok(s) => panic!("generator failed: {s}"),
        Err(e) => {
            eprintln!("SKIPPED: no python3 ({e})");
            return;
        }
    }
    let d = out.join("server");
    let mut store = RootStore::new();
    let added = store.add_pem(&std::fs::read(d.join("ca.pem")).unwrap());
    assert_eq!(added.len(), 1);
    assert_eq!(added[0].outcome, Ok(vibe_tls::roots::UserCert::Ca));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let check = |kind: &str, host: &str| {
        let chain =
            vibe_tls::pem::certificates(&std::fs::read(d.join(format!("{kind}.pem"))).unwrap());
        let refs: Vec<&[u8]> = chain.iter().map(|v| v.as_slice()).collect();
        verdict(verify_server_chain(
            &refs,
            &ServerName::parse(host).unwrap(),
            now,
            &store,
        ))
    };
    for kind in ["rsa2048", "p256", "p384", "ed25519"] {
        for host in [
            "localhost",
            "tls.test",
            "a.wild.test",
            "127.0.0.1",
            "10.0.2.2",
        ] {
            assert_eq!(check(kind, host), "ok", "{kind} {host}");
        }
        assert_eq!(check(kind, "other.test"), "HostnameMismatch");
    }
    assert_eq!(check("expired", "tls.test"), "Expired");
    assert_eq!(check("wronghost", "tls.test"), "HostnameMismatch");
    assert_eq!(check("wronghost", "other.test"), "ok");
    assert_eq!(check("untrusted", "tls.test"), "UnknownIssuer");
}
