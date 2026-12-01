//! ECDSA (P-256, P-384) and RSA (PKCS#1 v1.5, PSS) verification.
//!
//! * `oracle_*`: every line of `tests/vectors/oracle/pk.txt`, made by `tests/oracle/gen_pk.py`
//!   with the host's OpenSSL (keys, signatures and the expected verdicts are OpenSSL's, or this
//!   library's documented stricter policy where they differ). `oracle_live` (ignored) makes a
//!   fresh set and checks it the same way:
//!   `cargo test -p vibe-crypto --release --test ecdsa_rsa -- --ignored`.
//! * RFC 6979 appendix A.2.5/A.2.6 known answers (cross-checked with OpenSSL before they were
//!   committed: the public keys derive from the listed private keys, every signature verifies).
//! * Input mutations: every bit of `r`, `s`, the digest and the public key; malformed DER;
//!   bad keys; the RSA range and length checks.
//! * Differential: the Montgomery arithmetic against the naive `Big` of `common`.
//! * Wycheproof runners: skipped (loudly) until the files are added.

mod common;

use common::{Big, Json, Rng, hex};
use vibe_crypto::Error;
use vibe_crypto::bigint::{self, Modulus};
use vibe_crypto::ecdsa::{p256, p384};
use vibe_crypto::hash::{Hash, Sha256, Sha384, Sha512};
use vibe_crypto::rsa::{PublicKey, RsaHash};

fn unhex(s: &str) -> Vec<u8> {
    if s == "-" { Vec::new() } else { hex(s) }
}

fn digest(name: &str, msg: &[u8]) -> Vec<u8> {
    match name {
        "sha256" => Sha256::digest(msg).to_vec(),
        "sha384" => Sha384::digest(msg).to_vec(),
        "sha512" => Sha512::digest(msg).to_vec(),
        h => panic!("hash {h}"),
    }
}

fn rsa_hash(name: &str) -> RsaHash {
    match name {
        "sha256" => RsaHash::Sha256,
        "sha384" => RsaHash::Sha384,
        "sha512" => RsaHash::Sha512,
        h => panic!("hash {h}"),
    }
}

/// Our verdict on one ECDSA line: key parse, DER parse, verification.
fn ecdsa_ok(curve: &str, pk: &[u8], digest: &[u8], sig: &[u8]) -> bool {
    match curve {
        "p256" => {
            let Ok(k) = p256::VerifyingKey::from_sec1_bytes(pk) else {
                return false;
            };
            let Ok(s) = p256::Signature::from_der(sig) else {
                return false;
            };
            k.verify_digest_vartime(digest, &s).is_ok()
        }
        "p384" => {
            let Ok(k) = p384::VerifyingKey::from_sec1_bytes(pk) else {
                return false;
            };
            let Ok(s) = p384::Signature::from_der(sig) else {
                return false;
            };
            k.verify_digest_vartime(digest, &s).is_ok()
        }
        c => panic!("curve {c}"),
    }
}

fn check_oracle_file(text: &str) -> usize {
    let mut n = 0;
    let mut kinds = std::collections::BTreeMap::<String, usize>::new();
    for line in text.lines().filter(|l| !l.is_empty()) {
        let f: Vec<&str> = line.split(' ').collect();
        let comment = *f.last().unwrap();
        let expect = f[f.len() - 2] == "1";
        let got = match f[0] {
            "ecdsa" => {
                let d = digest(f[2], &unhex(f[4]));
                ecdsa_ok(f[1], &unhex(f[3]), &d, &unhex(f[5]))
            }
            "ecdsa_digest" => ecdsa_ok(f[1], &unhex(f[2]), &unhex(f[3]), &unhex(f[4])),
            "rsa_pkcs1" | "rsa_pss" => {
                let key = PublicKey::from_components(&unhex(f[2]), &unhex(f[3]))
                    .unwrap_or_else(|e| panic!("key refused ({e}): {comment}"));
                let h = rsa_hash(f[1]);
                let d = digest(f[1], &unhex(f[4]));
                let sig = unhex(f[5]);
                if f[0] == "rsa_pkcs1" {
                    key.verify_pkcs1v15_vartime(h, &d, &sig).is_ok()
                } else {
                    key.verify_pss_vartime(h, &d, &sig).is_ok()
                }
            }
            k => panic!("kind {k}"),
        };
        assert_eq!(
            got, expect,
            "{} {} {comment}: expected {expect}",
            f[0], f[1]
        );
        *kinds.entry(format!("{} {}", f[0], expect)).or_default() += 1;
        n += 1;
    }
    eprintln!("{n} vectors: {kinds:?}");
    n
}

#[test]
fn oracle_committed() {
    let n = check_oracle_file(&common::read("oracle/pk.txt"));
    assert!(n >= 250, "{n}");
}

/// A fresh vector set from the host's OpenSSL (new keys, seed from the environment or 7).
#[test]
#[ignore]
fn oracle_live() {
    let seed = std::env::var("PK_SEED").unwrap_or_else(|_| "7".into());
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../target");
    std::fs::create_dir_all(dir).unwrap();
    let out = format!("{dir}/pk-live-{seed}.txt");
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/oracle/gen_pk.py");
    let Ok(st) = std::process::Command::new("python3")
        .args(["-I", script, &out, &seed])
        .status()
    else {
        eprintln!("SKIPPED: no python3");
        return;
    };
    assert!(st.success(), "gen_pk.py failed");
    let n = check_oracle_file(&std::fs::read_to_string(&out).unwrap());
    assert!(n >= 200);
}

// ---- RFC 6979 known answers -----------------------------------------------------------------

/// RFC 6979 A.2.5 (P-256) and A.2.6 (P-384): (curve, Ux||Uy, hash, message, r, s).
const RFC6979: &[(&str, &str, &str, &str, &str, &str)] = &[
    (
        "p256",
        "60FED4BA255A9D31C961EB74C6356D68C049B8923B61FA6CE669622E60F29FB6\
         7903FE1008B8BC99A41AE9E95628BC64F2F1B20C2D7E9F5177A3C294D4462299",
        "sha256",
        "sample",
        "EFD48B2AACB6A8FD1140DD9CD45E81D69D2C877B56AAF991C34D0EA84EAF3716",
        "F7CB1C942D657C41D436C7A1B6E29F65F3E900DBB9AFF4064DC4AB2F843ACDA8",
    ),
    (
        "p256",
        "60FED4BA255A9D31C961EB74C6356D68C049B8923B61FA6CE669622E60F29FB6\
         7903FE1008B8BC99A41AE9E95628BC64F2F1B20C2D7E9F5177A3C294D4462299",
        "sha256",
        "test",
        "F1ABB023518351CD71D881567B1EA663ED3EFCF6C5132B354F28D3B0B7D38367",
        "019F4113742A2B14BD25926B49C649155F267E60D3814B4C0CC84250E46F0083",
    ),
    (
        "p384",
        "EC3A4E415B4E19A4568618029F427FA5DA9A8BC4AE92E02E06AAE5286B300C64DEF8F0EA9055866064A254515480BC13\
         8015D9B72D7D57244EA8EF9AC0C621896708A59367F9DFB9F54CA84B3F1C9DB1288B231C3AE0D4FE7344FD2533264720",
        "sha384",
        "sample",
        "94EDBB92A5ECB8AAD4736E56C691916B3F88140666CE9FA73D64C4EA95AD133C81A648152E44ACF96E36DD1E80FABE46",
        "99EF4AEB15F178CEA1FE40DB2603138F130E740A19624526203B6351D0A3A94FA329C145786E679E7B82C71A38628AC8",
    ),
    (
        "p384",
        "EC3A4E415B4E19A4568618029F427FA5DA9A8BC4AE92E02E06AAE5286B300C64DEF8F0EA9055866064A254515480BC13\
         8015D9B72D7D57244EA8EF9AC0C621896708A59367F9DFB9F54CA84B3F1C9DB1288B231C3AE0D4FE7344FD2533264720",
        "sha384",
        "test",
        "8203B63D3C853E8D77227FB377BCF7B7B772E97892A80F36AB775D509D7A5FEB0542A7F0812998DA8F1DD3CA3CF023DB",
        "DDD0760448D42D8A43AF45AF836FCE4DE8BE06B485E9B61B827C2F13173923E06A739F040649A667BF3B828246BAA5A5",
    ),
];

fn der_int(v: &[u8]) -> Vec<u8> {
    let mut b: Vec<u8> = v.iter().copied().skip_while(|&x| x == 0).collect();
    if b.is_empty() || b[0] & 0x80 != 0 {
        b.insert(0, 0);
    }
    let mut o = vec![0x02, b.len() as u8];
    o.extend(b);
    o
}

fn der_sig(r: &[u8], s: &[u8]) -> Vec<u8> {
    let mut body = der_int(r);
    body.extend(der_int(s));
    let mut o = vec![0x30, body.len() as u8];
    o.extend(body);
    o
}

/// Verifies with fixed-width scalars (also checks `from_scalars`).
fn ecdsa_scalars_ok(curve: &str, pk: &[u8], d: &[u8], r: &[u8], s: &[u8]) -> bool {
    match curve {
        "p256" => {
            let k = p256::VerifyingKey::from_sec1_bytes(pk).unwrap();
            match p256::Signature::from_scalars(r.try_into().unwrap(), s.try_into().unwrap()) {
                Ok(sig) => k.verify_digest_vartime(d, &sig).is_ok(),
                Err(_) => false,
            }
        }
        _ => {
            let k = p384::VerifyingKey::from_sec1_bytes(pk).unwrap();
            match p384::Signature::from_scalars(r.try_into().unwrap(), s.try_into().unwrap()) {
                Ok(sig) => k.verify_digest_vartime(d, &sig).is_ok(),
                Err(_) => false,
            }
        }
    }
}

#[test]
fn rfc6979_known_answers() {
    for &(curve, q, h, msg, r, s) in RFC6979 {
        let mut pk = vec![4u8];
        pk.extend(hex(q));
        let d = digest(h, msg.as_bytes());
        let (r, s) = (hex(r), hex(s));
        assert!(ecdsa_ok(curve, &pk, &d, &der_sig(&r, &s)), "{curve} {msg}");
        assert!(ecdsa_scalars_ok(curve, &pk, &d, &r, &s), "{curve} {msg}");
        // The convenience entry points.
        match curve {
            "p256" => {
                let k = p256::VerifyingKey::from_sec1_bytes(&pk).unwrap();
                let sig = p256::Signature::from_der(&der_sig(&r, &s)).unwrap();
                k.verify_sha256_vartime(msg.as_bytes(), &sig).unwrap();
                assert!(k.verify_sha384_vartime(msg.as_bytes(), &sig).is_err());
            }
            _ => {
                let k = p384::VerifyingKey::from_sec1_bytes(&pk).unwrap();
                let sig = p384::Signature::from_der(&der_sig(&r, &s)).unwrap();
                k.verify_sha384_vartime(msg.as_bytes(), &sig).unwrap();
                assert!(k.verify_sha256_vartime(msg.as_bytes(), &sig).is_err());
            }
        }
    }
}

// ---- ECDSA input mutations ------------------------------------------------------------------

const P256_N: &str = "ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551";
const P256_P: &str = "ffffffff00000001000000000000000000000000ffffffffffffffffffffffff";
const P384_N: &str = "ffffffffffffffffffffffffffffffffffffffffffffffffc7634d81f4372ddf581a0db248b0a77aecec196accc52973";
const P384_P: &str = "fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffeffffffff0000000000000000ffffffff";

fn add_small(be: &[u8], v: u8) -> Vec<u8> {
    let mut o = be.to_vec();
    let mut c = v as u16;
    for b in o.iter_mut().rev() {
        let t = *b as u16 + c;
        *b = t as u8;
        c = t >> 8;
    }
    if c > 0 {
        o.insert(0, c as u8);
    }
    o
}

fn sub_be(a: &[u8], b: &[u8]) -> Vec<u8> {
    let mut o = a.to_vec();
    let mut borrow = 0i16;
    for i in (0..o.len()).rev() {
        let t = o[i] as i16 - b[i] as i16 - borrow;
        o[i] = t.rem_euclid(256) as u8;
        borrow = (t < 0) as i16;
    }
    o
}

#[test]
fn ecdsa_mutations() {
    for &(curve, q, h, msg, r, s) in RFC6979 {
        let mut pk = vec![4u8];
        pk.extend(hex(q));
        let d = digest(h, msg.as_bytes());
        let (r, s) = (hex(r), hex(s));
        let (n, p) = if curve == "p256" {
            (hex(P256_N), hex(P256_P))
        } else {
            (hex(P384_N), hex(P384_P))
        };
        let l = r.len();
        // Every bit of r and s.
        for i in 0..8 * l {
            let mut r2 = r.clone();
            r2[i / 8] ^= 0x80 >> (i % 8);
            assert!(
                !ecdsa_scalars_ok(curve, &pk, &d, &r2, &s),
                "{curve} r bit {i}"
            );
            assert!(
                !ecdsa_ok(curve, &pk, &d, &der_sig(&r2, &s)),
                "{curve} r bit {i}"
            );
            let mut s2 = s.clone();
            s2[i / 8] ^= 0x80 >> (i % 8);
            assert!(
                !ecdsa_scalars_ok(curve, &pk, &d, &r, &s2),
                "{curve} s bit {i}"
            );
        }
        // Every bit of the digest.
        for i in 0..8 * d.len() {
            let mut d2 = d.clone();
            d2[i / 8] ^= 0x80 >> (i % 8);
            assert!(
                !ecdsa_scalars_ok(curve, &pk, &d2, &r, &s),
                "{curve} digest bit {i}"
            );
        }
        // Every bit of the public key: either refused or the signature fails.
        for i in 0..8 * pk.len() {
            let mut k2 = pk.clone();
            k2[i / 8] ^= 0x80 >> (i % 8);
            assert!(!key_parses(curve, &k2), "{curve} key bit {i} parses");
        }
        // Range: 0, n, n + 1 for each scalar; (r, n - s) is valid (no low-S rule).
        let zero = vec![0u8; l];
        for (what, rr, ss) in [
            ("r = 0", &zero, &s),
            ("s = 0", &r, &zero),
            ("r = n", &n, &s),
            ("s = n", &r, &n),
            ("r = 0xff..", &vec![0xff; l], &s),
        ] {
            assert!(!sig_parses(curve, rr, ss), "{curve} {what}: from_scalars");
            assert!(
                !sig_der_parses(curve, &der_sig(rr, ss)),
                "{curve} {what}: from_der"
            );
        }
        let one = add_small(&zero, 1);
        let nm1 = sub_be(&n, &one);
        assert!(sig_parses(curve, &one, &nm1) && sig_der_parses(curve, &der_sig(&one, &nm1)));
        // Digest length errors are reported as such (before any arithmetic).
        for len in [0, 1, 19, 65, 100] {
            let dd = vec![0x5a; len];
            assert_eq!(
                verify_err(curve, &pk, &dd, &r, &s),
                Error::InvalidLength,
                "{len}"
            );
        }
        assert!(!ecdsa_scalars_ok(curve, &pk, &d, &zero, &s));
        assert!(!ecdsa_scalars_ok(curve, &pk, &d, &r, &zero));
        assert!(!ecdsa_scalars_ok(curve, &pk, &d, &n, &s));
        assert!(!ecdsa_scalars_ok(curve, &pk, &d, &r, &n));
        assert!(!ecdsa_scalars_ok(curve, &pk, &d, &add_small(&n, 1), &s));
        assert!(!ecdsa_ok(curve, &pk, &d, &der_sig(&add_small(&r, 0), &n)));
        // r + n (fits the width for these r): the same residue, refused by range.
        let rn = add_small(&r, 0);
        let rpn = {
            let mut a = rn.clone();
            a.insert(0, 0);
            let mut nn = n.clone();
            nn.insert(0, 0);
            let mut c = 0u16;
            for i in (0..a.len()).rev() {
                let t = a[i] as u16 + nn[i] as u16 + c;
                a[i] = t as u8;
                c = t >> 8;
            }
            a
        };
        assert!(
            !ecdsa_ok(curve, &pk, &d, &der_sig(&rpn, &s)),
            "{curve} r + n"
        );
        let high_s = sub_be(&n, &s);
        assert!(
            ecdsa_scalars_ok(curve, &pk, &d, &r, &high_s),
            "{curve} (r, n - s)"
        );
        // Swapped r and s.
        assert!(!ecdsa_scalars_ok(curve, &pk, &d, &s, &r));
        // Digest length bounds.
        assert!(!ecdsa_scalars_ok(curve, &pk, &d[..19], &r, &s));
        let mut long = d.clone();
        long.resize(65, 0);
        assert!(!ecdsa_scalars_ok(curve, &pk, &long, &r, &s));

        // Keys: compressed, hybrid, infinity, wrong lengths, x or y >= p, off curve.
        let x = &pk[1..1 + l];
        let y = &pk[1 + l..];
        let key = |prefix: u8, x: &[u8], y: &[u8]| {
            let mut k = vec![prefix];
            k.extend_from_slice(x);
            k.extend_from_slice(y);
            k
        };
        let good_sig = der_sig(&r, &s);
        let compressed = {
            let mut k = vec![2 + (y[l - 1] & 1)];
            k.extend_from_slice(x);
            k
        };
        for (what, k) in [
            ("compressed", compressed),
            ("hybrid", key(6 + (y[l - 1] & 1), x, y)),
            ("infinity", vec![0u8]),
            ("empty", vec![]),
            ("short", pk[..pk.len() - 1].to_vec()),
            ("long", {
                let mut k = pk.clone();
                k.push(0);
                k
            }),
            ("x = p", key(4, &p, y)),
            ("y = p", key(4, x, &p)),
            ("y + 1", key(4, x, &add_small(y, 1))),
            ("zero", key(4, &zero, &zero)),
            ("x = p - 1", key(4, &sub_be(&p, &add_small(&zero, 1)), y)),
        ] {
            assert!(!key_parses(curve, &k), "{curve} key {what} parses");
            assert!(!ecdsa_ok(curve, &k, &d, &good_sig), "{curve} key {what}");
        }
        // x + p and y + p wrap to the same field elements: must be refused (non-canonical).
        let xp = Big::from_le(&x.iter().rev().copied().collect::<Vec<_>>())
            .add(&Big::from_le(&p.iter().rev().copied().collect::<Vec<_>>()));
        if xp.bits() <= 8 * l {
            let xpb: Vec<u8> = xp.to_le(l).into_iter().rev().collect();
            assert!(!ecdsa_ok(curve, &key(4, &xpb, y), &d, &good_sig), "x + p");
        }
        let yp = Big::from_le(&y.iter().rev().copied().collect::<Vec<_>>())
            .add(&Big::from_le(&p.iter().rev().copied().collect::<Vec<_>>()));
        if yp.bits() <= 8 * l {
            let ypb: Vec<u8> = yp.to_le(l).into_iter().rev().collect();
            assert!(!ecdsa_ok(curve, &key(4, x, &ypb), &d, &good_sig), "y + p");
        }
        // The negated key (x, p - y) is on the curve; the signature does not verify under it.
        let neg = key(4, x, &sub_be(&p, y));
        assert!(!ecdsa_ok(curve, &neg, &d, &good_sig), "{curve} -Q");
    }
    // A P-256 signature under the P-384 key format and vice versa: refused.
    let (_, q256, h, msg, r, s) = RFC6979[0];
    let mut pk = vec![4u8];
    pk.extend(hex(q256));
    let d = digest(h, msg.as_bytes());
    let sig = der_sig(&hex(r), &hex(s));
    assert!(ecdsa_ok("p256", &pk, &d, &sig));
    assert!(!ecdsa_ok("p384", &pk, &d, &sig));
    let (_, q384, h, msg, r, s) = RFC6979[2];
    let mut pk384 = vec![4u8];
    pk384.extend(hex(q384));
    let d384 = digest(h, msg.as_bytes());
    let sig384 = der_sig(&hex(r), &hex(s));
    assert!(!ecdsa_ok("p256", &pk384, &d384, &sig384));
    assert!(!ecdsa_ok("p384", &pk384, &d384, &sig));
}

fn key_parses(curve: &str, k: &[u8]) -> bool {
    match curve {
        "p256" => p256::VerifyingKey::from_sec1_bytes(k).is_ok(),
        _ => p384::VerifyingKey::from_sec1_bytes(k).is_ok(),
    }
}

fn sig_parses(curve: &str, r: &[u8], s: &[u8]) -> bool {
    match curve {
        "p256" => {
            p256::Signature::from_scalars(r.try_into().unwrap(), s.try_into().unwrap()).is_ok()
        }
        _ => p384::Signature::from_scalars(r.try_into().unwrap(), s.try_into().unwrap()).is_ok(),
    }
}

fn sig_der_parses(curve: &str, der: &[u8]) -> bool {
    match curve {
        "p256" => p256::Signature::from_der(der).is_ok(),
        _ => p384::Signature::from_der(der).is_ok(),
    }
}

fn verify_err(curve: &str, pk: &[u8], d: &[u8], r: &[u8], s: &[u8]) -> Error {
    match curve {
        "p256" => {
            let k = p256::VerifyingKey::from_sec1_bytes(pk).unwrap();
            let sig = p256::Signature::from_scalars(r.try_into().unwrap(), s.try_into().unwrap())
                .unwrap();
            k.verify_digest_vartime(d, &sig).unwrap_err()
        }
        _ => {
            let k = p384::VerifyingKey::from_sec1_bytes(pk).unwrap();
            let sig = p384::Signature::from_scalars(r.try_into().unwrap(), s.try_into().unwrap())
                .unwrap();
            k.verify_digest_vartime(d, &sig).unwrap_err()
        }
    }
}

/// A curve point with a small x, so that `x + p` still fits the field width: the encoding
/// `(x + p, y)` names the same point non-canonically and must be refused.
#[test]
fn ecdsa_noncanonical_x() {
    let big = |h: &str| Big::from_le(&hex(h).into_iter().rev().collect::<Vec<_>>());
    let be = |v: &Big, l: usize| -> Vec<u8> { v.to_le(l).into_iter().rev().collect() };
    for (curve, p, b, l) in [
        (
            "p256",
            P256_P,
            "5ac635d8aa3a93e7b3ebbd55769886bc651d06b0cc53b0f63bce3c3e27d2604b",
            32,
        ),
        (
            "p384",
            P384_P,
            "b3312fa7e23ee7e4988e056be3f82d19181d9c6efe8141120314088f5013875ac656398d8a2ed19d2a85c8edd3ec2aef",
            48,
        ),
    ] {
        let (p, b) = (big(p), big(b));
        // sqrt(a) = a^((p + 1) / 4) since p = 3 mod 4; (p + 1) / 4 by dropping two bits.
        let p1 = p.add(&Big::from_u64(1));
        let mut q = Big::zero();
        for i in 2..p1.bits() {
            if p1.bit(i) {
                q = q.add(&Big::pow2(i - 2));
            }
        }
        let mut found = 0;
        for x in 1u64..200 {
            let xb = Big::from_u64(x);
            // x^3 - 3x + b mod p, kept non-negative.
            let rhs = xb
                .mul(&xb)
                .mul(&xb)
                .add(&b)
                .add(&p)
                .sub(&Big::from_u64(3 * x))
                .rem(&p);
            let y = rhs.pow_mod(&q, &p);
            if y.mul(&y).rem(&p) != rhs {
                continue;
            }
            let mut pt = vec![4u8];
            pt.extend(be(&xb, l));
            pt.extend(be(&y, l));
            assert!(key_parses(curve, &pt), "{curve} x = {x}");
            let mut nc = vec![4u8];
            nc.extend(be(&xb.add(&p), l));
            nc.extend(be(&y, l));
            assert!(!key_parses(curve, &nc), "{curve} x + p parses");
            // y and p - y are both on the curve; y + p is not canonical either, but does not
            // fit the width for any y found here: covered by the "y = p" case.
            found += 1;
        }
        assert!(found > 10, "{curve}: {found} points");
    }
}

#[test]
fn ecdsa_der_strictness() {
    let (curve, q, h, msg, r, s) = RFC6979[1]; // s has a leading 0x01: short-ish encodings
    let mut pk = vec![4u8];
    pk.extend(hex(q));
    let d = digest(h, msg.as_bytes());
    let (r, s) = (hex(r), hex(s));
    let good = der_sig(&r, &s);
    assert!(ecdsa_ok(curve, &pk, &d, &good));
    let ri = der_int(&r);
    let si = der_int(&s);
    let seq = |body: &[u8]| {
        let mut o = vec![0x30, body.len() as u8];
        o.extend_from_slice(body);
        o
    };
    let cat = |a: &[u8], b: &[u8]| {
        let mut o = a.to_vec();
        o.extend_from_slice(b);
        o
    };
    let body = cat(&ri, &si);
    let mut bad: Vec<(&str, Vec<u8>)> = vec![
        ("empty", vec![]),
        ("set tag", {
            let mut v = good.clone();
            v[0] = 0x31;
            v
        }),
        ("constructed int", {
            let mut v = good.clone();
            v[2] = 0x22;
            v
        }),
        ("long-form seq length", {
            let mut o = vec![0x30, 0x81, body.len() as u8];
            o.extend_from_slice(&body);
            o
        }),
        ("indefinite length", {
            let mut o = vec![0x30, 0x80];
            o.extend_from_slice(&body);
            o.extend_from_slice(&[0, 0]);
            o
        }),
        ("long-form int length", {
            let mut ri2 = vec![0x02, 0x81, ri[1]];
            ri2.extend_from_slice(&ri[2..]);
            seq(&cat(&ri2, &si))
        }),
        ("extra leading zero", {
            let mut ri2 = vec![0x02, ri[1] + 1, 0];
            ri2.extend_from_slice(&ri[2..]);
            seq(&cat(&ri2, &si))
        }),
        ("negative r", {
            let mut v = vec![0x02, (r.len()) as u8];
            v.extend_from_slice(&r); // r has its top bit set: negative without the 00
            seq(&cat(&v, &si))
        }),
        ("empty integer", seq(&cat(&[0x02, 0x00], &si))),
        ("r only", seq(&ri)),
        ("three integers", seq(&cat(&body, &[0x02, 0x01, 0x01]))),
        ("trailing byte", cat(&good, &[0])),
        ("trailing in seq", {
            let b2 = cat(&body, &[0x05, 0x00]);
            seq(&b2)
        }),
        ("seq length too long", {
            let mut v = good.clone();
            v[1] += 1;
            v
        }),
        ("seq length too short", {
            let mut v = good.clone();
            v[1] -= 1;
            v
        }),
        ("oversized r", {
            let mut big = vec![0x01];
            big.extend_from_slice(&r);
            seq(&cat(&der_int(&big), &si))
        }),
    ];
    for cut in 1..good.len() {
        bad.push(("truncated", good[..cut].to_vec()));
    }
    for (what, sig) in bad {
        assert!(
            p256::Signature::from_der(&sig).is_err(),
            "{what}: {}",
            common::to_hex(&sig)
        );
    }
}

// ---- RSA ------------------------------------------------------------------------------------

/// The first openssl-signed PKCS#1 and PSS lines of the committed oracle for a key size.
fn rsa_sample(bytes: usize, kind: &str) -> (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>) {
    let text = common::read("oracle/pk.txt");
    for line in text.lines() {
        let f: Vec<&str> = line.split(' ').collect();
        if f[0] == kind
            && f[1] == "sha256"
            && f[2].len() == 2 * bytes
            && f.last() == Some(&"openssl-signed")
        {
            return (unhex(f[2]), unhex(f[3]), unhex(f[4]), unhex(f[5]));
        }
    }
    panic!("no {kind} sample of {bytes} bytes");
}

#[test]
fn rsa_key_checks() {
    let (n, e, _, _) = rsa_sample(256, "rsa_pkcs1");
    assert!(PublicKey::from_components(&n, &e).is_ok());
    let k = PublicKey::from_components(&n, &e).unwrap();
    assert_eq!(k.bits(), 2048);
    assert_eq!(k.modulus_len(), 256);
    let bad = |n: &[u8], e: &[u8]| PublicKey::from_components(n, e).unwrap_err();
    // Even modulus.
    let mut even = n.clone();
    *even.last_mut().unwrap() &= 0xfe;
    assert_eq!(bad(&even, &e), Error::InvalidPublicKey);
    // Leading zero byte.
    let mut lz = vec![0u8];
    lz.extend_from_slice(&n);
    assert_eq!(bad(&lz, &e), Error::InvalidPublicKey);
    // 2047 bits.
    let mut small = n.clone();
    small[0] = 0x7f;
    assert_eq!(bad(&small, &e), Error::InvalidPublicKey);
    // 255 bytes (2040 bits) and 1025 bytes (> 8192 bits).
    assert_eq!(bad(&n[1..], &e), Error::InvalidPublicKey);
    let mut huge = vec![0xffu8; 1025];
    *huge.last_mut().unwrap() = 0xfd;
    assert_eq!(bad(&huge, &e), Error::InvalidPublicKey);
    // 8192 bits exactly is accepted (any odd number: no primality check).
    let mut max = vec![0xffu8; 1024];
    *max.last_mut().unwrap() = 0xfd;
    assert_eq!(PublicKey::from_components(&max, &e).unwrap().bits(), 8192);
    // Exponents.
    for e2 in [
        &[][..],
        &[0][..],
        &[1],
        &[2],
        &[4],
        &[0x01, 0x00, 0x00],
        &[0, 1, 0, 1],
        &[1, 0, 0, 0, 1], // 2^32 + 1
        &[1, 0, 0, 0, 0],
    ] {
        assert_eq!(bad(&n, e2), Error::InvalidPublicKey, "e = {e2:?}");
    }
    assert!(PublicKey::from_components(&n, &[3]).is_ok());
    assert!(PublicKey::from_components(&n, &[0xff, 0xff, 0xff, 0xff]).is_ok());
    assert!(PublicKey::from_components(&[], &e).is_err());
}

#[test]
fn rsa_signature_checks() {
    for kind in ["rsa_pkcs1", "rsa_pss"] {
        for bytes in [256, 257, 384, 512] {
            let (n, e, msg, sig) = rsa_sample(bytes, kind);
            let key = PublicKey::from_components(&n, &e).unwrap();
            let d = Sha256::digest(&msg);
            let verify = |d: &[u8], sig: &[u8]| {
                if kind == "rsa_pkcs1" {
                    key.verify_pkcs1v15_vartime(RsaHash::Sha256, d, sig)
                } else {
                    key.verify_pss_vartime(RsaHash::Sha256, d, sig)
                }
            };
            verify(&d, &sig).unwrap();
            // Lengths: k - 1 (even with the value unchanged), k + 1.
            if sig[0] == 0 {
                assert!(verify(&d, &sig[1..]).is_err());
            }
            let mut padded = vec![0u8];
            padded.extend_from_slice(&sig);
            assert_eq!(verify(&d, &padded), Err(Error::InvalidSignature));
            assert_eq!(verify(&d, &sig[1..]), Err(Error::InvalidSignature));
            assert_eq!(verify(&d, &[]), Err(Error::InvalidSignature));
            // s = n, s = n + 1 (> n), s = 0, s = 1, s = n - 1.
            assert_eq!(verify(&d, &n), Err(Error::InvalidSignature));
            let np1 = add_small(&n, 1);
            assert_eq!(verify(&d, &np1), Err(Error::InvalidSignature));
            assert_eq!(
                verify(&d, &vec![0xff; n.len()]),
                Err(Error::InvalidSignature)
            );
            assert_eq!(verify(&d, &vec![0; n.len()]), Err(Error::InvalidSignature));
            let mut one = vec![0; n.len()];
            *one.last_mut().unwrap() = 1;
            assert_eq!(verify(&d, &one), Err(Error::InvalidSignature));
            let nm1 = sub_be(&n, &one);
            assert_eq!(verify(&d, &nm1), Err(Error::InvalidSignature));
            // Digest of the wrong length.
            assert_eq!(verify(&d[..31], &sig), Err(Error::InvalidLength));
            // One bit of every byte of the signature and of the digest.
            for i in 0..sig.len() {
                let mut s2 = sig.clone();
                s2[i] ^= 1 << (i % 8);
                assert!(verify(&d, &s2).is_err(), "{kind} {bytes} sig byte {i}");
            }
            for i in 0..8 * d.len() {
                let mut d2 = d;
                d2[i / 8] ^= 0x80 >> (i % 8);
                assert!(verify(&d2, &sig).is_err(), "{kind} {bytes} digest bit {i}");
            }
            // The other scheme and other hashes refuse it.
            let other = if kind == "rsa_pkcs1" {
                key.verify_pss_vartime(RsaHash::Sha256, &d, &sig)
            } else {
                key.verify_pkcs1v15_vartime(RsaHash::Sha256, &d, &sig)
            };
            assert!(other.is_err());
            let d384 = Sha384::digest(&msg);
            assert!(
                key.verify_pss_vartime(RsaHash::Sha384, &d384, &sig)
                    .is_err()
            );
            assert!(
                key.verify_pkcs1v15_vartime(RsaHash::Sha384, &d384, &sig)
                    .is_err()
            );
        }
    }
}

// ---- Montgomery arithmetic against the naive reference -----------------------------------------

fn limbs_to_big<const N: usize>(a: &[u64; N]) -> Big {
    let mut le = Vec::with_capacity(8 * N);
    for l in a {
        le.extend_from_slice(&l.to_le_bytes());
    }
    Big::from_le(&le)
}

fn big_to_limbs<const N: usize>(b: &Big) -> [u64; N] {
    let le = b.to_le(8 * N);
    let mut out = [0u64; N];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u64::from_le_bytes(le[8 * i..8 * i + 8].try_into().unwrap());
    }
    out
}

fn random_below<const N: usize>(rng: &mut Rng, m: &Big, limbs: usize) -> [u64; N] {
    let mut a = [0u64; N];
    for x in a.iter_mut().take(limbs) {
        *x = rng.next();
    }
    // Sometimes extreme values.
    match rng.below(8) {
        0 => return [0; N],
        1 => return big_to_limbs(&m.sub(&Big::from_u64(1))),
        _ => {}
    }
    big_to_limbs(&limbs_to_big(&a).rem(m))
}

fn differential<const N: usize>(rng: &mut Rng, rounds: usize) {
    for round in 0..rounds {
        let limbs = 1 + rng.below(N as u64) as usize;
        let mut m = [0u64; N];
        for x in m.iter_mut().take(limbs) {
            *x = rng.next();
        }
        // Odd, top limb non-zero; sometimes all-ones or a power of two plus one.
        match round % 4 {
            0 => m.iter_mut().take(limbs).for_each(|x| *x = u64::MAX),
            1 => {
                m.iter_mut().take(limbs).for_each(|x| *x = 0);
                m[limbs - 1] = 1 << 63;
            }
            _ => {}
        }
        m[0] |= 1;
        if m[limbs - 1] == 0 {
            m[limbs - 1] = 1;
        }
        let md = Modulus::new(&m).unwrap();
        let mb = limbs_to_big(&m);
        let r = Big::pow2(64 * limbs).rem(&mb);
        let a = random_below::<N>(rng, &mb, limbs);
        let b = random_below::<N>(rng, &mb, limbs);
        let (ab, bb) = (limbs_to_big(&a), limbs_to_big(&b));
        // to_mont(a) = a·R mod m.
        assert_eq!(
            limbs_to_big(&md.to_mont(&a)),
            ab.mul(&r).rem(&mb),
            "to_mont"
        );
        let (am, bm) = (md.to_mont(&a), md.to_mont(&b));
        assert_eq!(
            limbs_to_big(&md.leave_mont(&md.mul(&am, &bm))),
            ab.mul(&bb).rem(&mb),
            "mul {limbs} limbs"
        );
        assert_eq!(limbs_to_big(&md.add(&a, &b)), ab.add(&bb).rem(&mb), "add");
        let sub = limbs_to_big(&md.sub(&a, &b));
        assert_eq!(sub.add(&bb).rem(&mb), ab, "sub");
        let e = [rng.next() >> rng.below(64), 0];
        let eb = limbs_to_big(&e);
        assert_eq!(
            limbs_to_big(&md.leave_mont(&md.pow_vartime(&am, &e))),
            ab.pow_mod(&eb, &mb),
            "pow"
        );
        assert_eq!(md.bits(), mb.bits());
    }
}

#[test]
fn montgomery_differential() {
    let mut rng = Rng(0x5eed);
    differential::<4>(&mut rng, 400);
    differential::<6>(&mut rng, 300);
    differential::<32>(&mut rng, 60);
    differential::<128>(&mut rng, 8);
}

#[test]
#[ignore]
fn montgomery_differential_long() {
    let mut rng = Rng(0xfeed);
    differential::<4>(&mut rng, 20000);
    differential::<6>(&mut rng, 20000);
    differential::<48>(&mut rng, 500);
    differential::<128>(&mut rng, 100);
}

#[test]
fn bigint_bytes() {
    let x: [u64; 2] = bigint::from_be_bytes(&[1, 2, 3]).unwrap();
    assert_eq!(x, [0x010203, 0]);
    assert!(bigint::from_be_bytes::<1>(&[1, 0, 0, 0, 0, 0, 0, 0, 0]).is_none());
}

// ---- Wycheproof (files not in the repository yet) ---------------------------------------------

/// The files are committed (see tests/vectors/README.md): a missing one is a failure.
fn wycheproof_or_skip(file: &str) -> Option<Vec<(Json, Json)>> {
    Some(common::wycheproof(file))
}

/// `ecdsa_secp*_sha*_test.json` (testvectors_v1): groups carry `publicKey.uncompressed`
/// (hex SEC 1 point), tests `msg`, `sig` (DER), `result`.
fn wycheproof_ecdsa(file: &str, curve: &str, hash: &str) {
    let Some(cases) = wycheproof_or_skip(file) else {
        return;
    };
    let (mut valid, mut invalid) = (0, 0);
    for (g, t) in &cases {
        assert_eq!(
            g.at("sha").str().to_lowercase().replace('-', ""),
            hash,
            "{file}"
        );
        assert_eq!(
            g.at("publicKey").at("curve").str(),
            if curve == "p256" {
                "secp256r1"
            } else {
                "secp384r1"
            }
        );
        let pk = g.at("publicKey").at("uncompressed").hex();
        let id = t.at("tcId").num();
        let got = ecdsa_ok(
            curve,
            &pk,
            &digest(hash, &t.at("msg").hex()),
            &t.at("sig").hex(),
        );
        match t.at("result").str() {
            "valid" => {
                assert!(got, "tc {id}");
                valid += 1
            }
            "invalid" => {
                assert!(!got, "tc {id} {}", t.at("comment").str());
                invalid += 1
            }
            // Policy for "acceptable": strict (BER or otherwise lax signatures are refused).
            // The pinned files have no acceptable case; a new one fails here until its flag
            // gets a written policy.
            r => panic!("tc {id}: {r} case with flags {:?}", t.flags()),
        }
    }
    eprintln!("{file}: {valid} valid, {invalid} invalid");
    common::pin_wycheproof(file, [valid, invalid, 0, 0]);
}

#[test]
fn wycheproof_ecdsa_p256() {
    wycheproof_ecdsa("ecdsa_secp256r1_sha256_test.json", "p256", "sha256");
}

#[test]
fn wycheproof_ecdsa_p384() {
    wycheproof_ecdsa("ecdsa_secp384r1_sha384_test.json", "p384", "sha384");
}

/// Other hashes with the same curves (digest truncated to the group order's length, or
/// shorter than it: SHA-256 with P-384).
#[test]
fn wycheproof_ecdsa_other_hashes() {
    wycheproof_ecdsa("ecdsa_secp256r1_sha512_test.json", "p256", "sha512");
    wycheproof_ecdsa("ecdsa_secp384r1_sha512_test.json", "p384", "sha512");
    wycheproof_ecdsa("ecdsa_secp384r1_sha256_test.json", "p384", "sha256");
}

/// Our verdict on a P1363 (`r || s`, fixed width) signature: any other length is invalid.
fn ecdsa_p1363_ok(curve: &str, pk: &[u8], digest: &[u8], sig: &[u8]) -> bool {
    match curve {
        "p256" => {
            let Ok(k) = p256::VerifyingKey::from_sec1_bytes(pk) else {
                return false;
            };
            if sig.len() != 64 {
                return false;
            }
            let (r, s) = sig.split_at(32);
            let Ok(s) = p256::Signature::from_scalars(r.try_into().unwrap(), s.try_into().unwrap())
            else {
                return false;
            };
            k.verify_digest_vartime(digest, &s).is_ok()
        }
        "p384" => {
            let Ok(k) = p384::VerifyingKey::from_sec1_bytes(pk) else {
                return false;
            };
            if sig.len() != 96 {
                return false;
            }
            let (r, s) = sig.split_at(48);
            let Ok(s) = p384::Signature::from_scalars(r.try_into().unwrap(), s.try_into().unwrap())
            else {
                return false;
            };
            k.verify_digest_vartime(digest, &s).is_ok()
        }
        c => panic!("curve {c}"),
    }
}

/// `ecdsa_*_p1363_test.json` (schema `ecdsa_p1363_verify_schema_v1`): like the DER files,
/// signatures as fixed-width `r || s` through `Signature::from_scalars`.
fn wycheproof_ecdsa_p1363(file: &str, curve: &str, hash: &str) {
    let cases = common::wycheproof(file);
    let (mut valid, mut invalid) = (0, 0);
    for (g, t) in &cases {
        assert_eq!(g.at("type").str(), "EcdsaP1363Verify");
        assert_eq!(
            g.at("sha").str().to_lowercase().replace('-', ""),
            hash,
            "{file}"
        );
        let pk = g.at("publicKey").at("uncompressed").hex();
        let id = t.at("tcId").num();
        let got = ecdsa_p1363_ok(
            curve,
            &pk,
            &digest(hash, &t.at("msg").hex()),
            &t.at("sig").hex(),
        );
        match t.at("result").str() {
            "valid" => {
                assert!(got, "tc {id}");
                valid += 1
            }
            "invalid" => {
                assert!(!got, "tc {id} {}", t.at("comment").str());
                invalid += 1
            }
            // Strict; the pinned files have no acceptable case.
            r => panic!("tc {id}: {r} case with flags {:?}", t.flags()),
        }
    }
    eprintln!("{file}: {valid} valid, {invalid} invalid");
    assert!(valid > 0 && invalid > 0);
    common::pin_wycheproof(file, [valid, invalid, 0, 0]);
}

#[test]
fn wycheproof_ecdsa_p1363_files() {
    wycheproof_ecdsa_p1363("ecdsa_secp256r1_sha256_p1363_test.json", "p256", "sha256");
    wycheproof_ecdsa_p1363("ecdsa_secp256r1_sha512_p1363_test.json", "p256", "sha512");
    wycheproof_ecdsa_p1363("ecdsa_secp384r1_sha384_p1363_test.json", "p384", "sha384");
    wycheproof_ecdsa_p1363("ecdsa_secp384r1_sha512_p1363_test.json", "p384", "sha512");
}

/// What a Wycheproof RSA file gave: (valid accepted, invalid refused, acceptable refused,
/// valid refused by our PSS policy, refused because the hash is not one we verify).
#[derive(Debug, Default)]
struct RsaCounts {
    valid: usize,
    invalid: usize,
    acceptable_refused: usize,
    policy_refused: usize,
    unsupported_hash: usize,
    /// Invalid for the file's parameters but a correct signature under ours (only "salt
    /// length changed to the hash length" in a salt-length-0 group).
    valid_under_our_params: usize,
}

/// `rsa_signature_*_test.json` / `rsa_pss_*_test.json`: groups carry `publicKey.modulus` and
/// `publicKey.publicExponent` (hex, possibly with a leading 00 byte), `sha`, and for PSS
/// `mgf`, `mgfSha` and `sLen`; tests `msg`, `sig`, `result`.
///
/// PSS policy (what TLS 1.3 and X.509 in practice use, and all this crate implements): MGF1
/// with the message hash, salt length = hash length. A signature Wycheproof calls valid with
/// other parameters must be refused (counted as `policy_refused`); a message hash this crate
/// does not verify with (SHA-1, SHA-224, SHA-512/t) cannot be checked at all and counts as
/// `unsupported_hash` (callers refuse those algorithms before verification).
fn wycheproof_rsa(file: &str, pss: bool) -> RsaCounts {
    let cases = common::wycheproof(file);
    let strip = |v: Vec<u8>| -> Vec<u8> { v.into_iter().skip_while(|&b| b == 0).collect() };
    let mut c = RsaCounts::default();
    for (g, t) in &cases {
        let id = t.at("tcId").num();
        let hash = match g.at("sha").str() {
            "SHA-256" => "sha256",
            "SHA-384" => "sha384",
            "SHA-512" => "sha512",
            h => {
                assert!(
                    matches!(h, "SHA-1" | "SHA-224" | "SHA-512/224" | "SHA-512/256"),
                    "tc {id}: hash {h}"
                );
                c.unsupported_hash += 1;
                continue;
            }
        };
        let policy_ok = !pss
            || (g.at("mgf").str() == "MGF1"
                && g.at("mgfSha").str() == g.at("sha").str()
                && g.at("sLen").num() as usize == rsa_hash(hash).output_len());
        let Ok(key) = PublicKey::from_components(
            &strip(g.at("publicKey").at("modulus").hex()),
            &strip(g.at("publicKey").at("publicExponent").hex()),
        ) else {
            panic!("tc {id}: key refused");
        };
        let d = digest(hash, &t.at("msg").hex());
        let sig = t.at("sig").hex();
        let got = if pss {
            key.verify_pss_vartime(rsa_hash(hash), &d, &sig).is_ok()
        } else {
            key.verify_pkcs1v15_vartime(rsa_hash(hash), &d, &sig)
                .is_ok()
        };
        match t.at("result").str() {
            "valid" if policy_ok => {
                assert!(got, "tc {id}");
                c.valid += 1
            }
            "valid" => {
                assert!(
                    !got,
                    "tc {id}: valid outside the salt/MGF policy was accepted"
                );
                c.policy_refused += 1
            }
            // A group with other PSS parameters: its "invalid" verdicts are for those
            // parameters. The one way such a signature can verify under ours is a salt of the
            // hash's length, which Wycheproof makes from a salt-0 group's message.
            "invalid" if got && !policy_ok => {
                let want = format!("s_len changed to {}", rsa_hash(hash).output_len());
                assert_eq!(t.at("comment").str(), want, "tc {id}");
                c.valid_under_our_params += 1
            }
            "invalid" => {
                assert!(!got, "tc {id} {}", t.at("comment").str());
                c.invalid += 1
            }
            _ => {
                // Policy for "acceptable": strict. The only flag at the pinned commit is
                // `MissingNull` (a DigestInfo without the NULL parameters), refused like
                // BoringSSL does; any other flag fails here until a policy is written down.
                let flags = t.flags();
                assert!(
                    flags.iter().all(|f| f == "MissingNull"),
                    "tc {id}: acceptable case with unpinned flags {flags:?}"
                );
                assert!(!got, "tc {id}: acceptable case accepted");
                c.acceptable_refused += 1
            }
        }
    }
    eprintln!("{file}: {c:?}");
    common::pin_wycheproof(
        file,
        [
            c.valid + c.policy_refused,
            c.invalid + c.valid_under_our_params,
            c.acceptable_refused,
            c.unsupported_hash,
        ],
    );
    c
}

#[test]
fn wycheproof_rsa_pkcs1() {
    for bits in [2048, 3072, 4096, 8192] {
        for sha in [256, 384, 512] {
            let c = wycheproof_rsa(&format!("rsa_signature_{bits}_sha{sha}_test.json"), false);
            assert!(c.valid > 0 && c.invalid > 0 && c.unsupported_hash == 0);
        }
    }
}

#[test]
fn wycheproof_rsa_pss() {
    for f in [
        "rsa_pss_2048_sha256_mgf1_32_test.json",
        "rsa_pss_2048_sha384_mgf1_48_test.json",
        "rsa_pss_3072_sha256_mgf1_32_test.json",
        "rsa_pss_4096_sha384_mgf1_48_test.json",
        "rsa_pss_4096_sha512_mgf1_64_test.json",
    ] {
        let c = wycheproof_rsa(f, true);
        assert!(c.valid > 0 && c.invalid > 0 && c.policy_refused == 0);
    }
}

/// PSS parameters outside our policy: every signature Wycheproof calls valid there is refused.
#[test]
fn wycheproof_rsa_pss_outside_policy() {
    // Salt length 0 with SHA-256: all valid signatures refused, all invalid ones too.
    let c = wycheproof_rsa("rsa_pss_2048_sha256_mgf1_0_test.json", true);
    assert_eq!((c.valid, c.policy_refused), (0, 61));
    assert_eq!(c.invalid + c.valid_under_our_params, 42);
    assert_eq!(c.valid_under_our_params, 1, "{c:?}");
    // Every hash x MGF1 hash x salt length (0, 20, 28, 32, 48, 64): only the three
    // combinations of our policy verify (SHA-256/MGF1-SHA-256/32, SHA-384/48, SHA-512/64).
    let c = wycheproof_rsa("rsa_pss_misc_test.json", true);
    assert_eq!(c.valid, 3, "{c:?}");
    assert_eq!(c.policy_refused, 3 * 5 * 6 - 3, "{c:?}");
    assert_eq!(c.unsupported_hash, 2 * 5 * 6, "{c:?}");
    assert_eq!(
        c.invalid + c.acceptable_refused + c.valid_under_our_params,
        0
    );
}

// ---- timings and stack depth ------------------------------------------------------------------

#[test]
#[ignore]
fn timings() {
    use std::time::Instant;
    let time = |what: &str, iters: u32, f: &mut dyn FnMut()| {
        f();
        let t = Instant::now();
        for _ in 0..iters {
            f();
        }
        eprintln!("{what}: {:?} per call", t.elapsed() / iters);
    };
    for &(curve, q, h, msg, r, s) in &RFC6979[..3] {
        if curve == "p256" && msg == "test" {
            continue;
        }
        let mut pk = vec![4u8];
        pk.extend(hex(q));
        let d = digest(h, msg.as_bytes());
        let sig = der_sig(&hex(r), &hex(s));
        time(&format!("ECDSA {curve}"), 200, &mut || {
            assert!(ecdsa_ok(curve, &pk, &d, &sig))
        });
    }
    for bytes in [256, 384, 512, 1024] {
        let (n, e, msg, sig) = rsa_sample(bytes, "rsa_pkcs1");
        let d = Sha256::digest(&msg);
        let key = PublicKey::from_components(&n, &e).unwrap();
        time(&format!("RSA-{} key setup", 8 * bytes), 50, &mut || {
            PublicKey::from_components(&n, &e).unwrap();
        });
        time(&format!("RSA-{} PKCS#1 v1.5", 8 * bytes), 100, &mut || {
            key.verify_pkcs1v15_vartime(RsaHash::Sha256, &d, &sig)
                .unwrap()
        });
    }
}

#[cfg(target_arch = "aarch64")]
#[test]
fn stack_depth() {
    use vibe_crypto::testing::{copy_dead_stack, paint_stack};
    const REGION: usize = 48 * 1024;
    fn depth(f: &dyn Fn()) -> usize {
        paint_stack::<REGION>(0xa5);
        f();
        let mut seen = vec![0u8; REGION];
        // SAFETY: test threads have megabytes of stack below this frame.
        unsafe { copy_dead_stack(&mut seen) };
        REGION - seen.iter().position(|&b| b != 0xa5).unwrap_or(REGION)
    }
    let (n, e, msg, sig) = rsa_sample(1024, "rsa_pss");
    let d = Sha256::digest(&msg);
    let setup = depth(&|| {
        core::hint::black_box(PublicKey::from_components(&n, &e).unwrap());
    });
    let key = PublicKey::from_components(&n, &e).unwrap();
    let pss = depth(&|| key.verify_pss_vartime(RsaHash::Sha256, &d, &sig).unwrap());
    let (n1, e1, msg1, sig1) = rsa_sample(1024, "rsa_pkcs1");
    let d1 = Sha256::digest(&msg1);
    let key1 = PublicKey::from_components(&n1, &e1).unwrap();
    let pkcs1 = depth(&|| {
        key1.verify_pkcs1v15_vartime(RsaHash::Sha256, &d1, &sig1)
            .unwrap()
    });
    eprintln!("stack: RSA-8192 key setup {setup}, PSS verify {pss}, PKCS#1 verify {pkcs1}");
    let rsa = setup.max(pss).max(pkcs1);
    let (_, q, h, m, r, s) = RFC6979[2];
    let mut pk = vec![4u8];
    pk.extend(hex(q));
    let dd = digest(h, m.as_bytes());
    let sg = der_sig(&hex(r), &hex(s));
    let ec = depth(&|| assert!(ecdsa_ok("p384", &pk, &dd, &sg)));
    eprintln!("stack: ECDSA P-384 verify {ec} bytes");
    assert!(rsa > 1024 && ec > 256, "measurement failed");
    // vibe_rt threads have at least 16 KiB: leave room for the caller.
    assert!(rsa <= 12 * 1024, "RSA verify uses {rsa} bytes of stack");
    assert!(ec <= 8 * 1024, "ECDSA verify uses {ec} bytes of stack");
}
