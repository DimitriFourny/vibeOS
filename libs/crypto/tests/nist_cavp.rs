//! NIST CAVP response files (`tests/vectors/nist/`, see the README there): AES KAT (ECB
//! GFSbox, KeySbox, VarKey, VarTxt), GCM encryption and decryption, ECDSA SigVer (FIPS 186-4),
//! RSA SigVer PKCS#1 v1.5 and PSS (FIPS 186-3). Every case that matches what vibe-crypto
//! implements is run; every other case is counted as skipped, by policy (a parameter this
//! library refuses or does not offer: IV other than 96 bits, tags shorter than 128 bits,
//! curves other than P-256/P-384, SHA-1/SHA-224, RSA below 2048 bits, PSS salt length other than
//! the hash length) or by feature (an operation the library does not expose). The counts are
//! asserted exactly (they were taken from the files independently, with awk), so a parser
//! that silently skips everything cannot pass.

mod common;

use common::{hex, read};
use vibe_crypto::Error;
use vibe_crypto::aead::{Aes128Gcm, Aes256Gcm};
use vibe_crypto::cipher::{Aes128, Aes256};
use vibe_crypto::ecdsa::{p256, p384};
use vibe_crypto::hash::{Hash, Sha256, Sha384, Sha512};
use vibe_crypto::rsa::{PublicKey, RsaHash};

/// One case: the bracketed parameters in force and the `name = value` lines of its block
/// (a bare word such as `FAIL` becomes `(FAIL, "")`).
struct Block {
    params: Vec<(String, String)>,
    fields: Vec<(String, String)>,
}

impl Block {
    fn get(&self, k: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(k))
            .map(|(_, v)| v.as_str())
    }

    fn at(&self, k: &str) -> &str {
        self.get(k).unwrap_or_else(|| panic!("missing {k}"))
    }

    fn param(&self, k: &str) -> Option<&str> {
        self.params
            .iter()
            .rev()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.as_str())
    }
}

/// Blocks of consecutive `name = value` lines, separated by blank lines or `[...]` lines.
fn blocks(file: &str) -> Vec<Block> {
    let text = read(&format!("nist/{file}"));
    let mut params: Vec<(String, String)> = Vec::new();
    let mut out = Vec::new();
    let mut cur: Vec<(String, String)> = Vec::new();
    let flush =
        |cur: &mut Vec<(String, String)>, params: &Vec<(String, String)>, out: &mut Vec<Block>| {
            if !cur.is_empty() {
                out.push(Block {
                    params: params.clone(),
                    fields: std::mem::take(cur),
                });
            }
        };
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        if line.is_empty() {
            flush(&mut cur, &params, &mut out);
            continue;
        }
        if let Some(inner) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            flush(&mut cur, &params, &mut out);
            match inner.split_once('=') {
                Some((k, v)) => {
                    let k = k.trim().to_string();
                    params.retain(|(n, _)| *n != k);
                    params.push((k, v.trim().to_string()));
                }
                None => {
                    params.retain(|(n, _)| n != "section");
                    params.push(("section".into(), inner.trim().to_string()));
                }
            }
            continue;
        }
        match line.split_once('=') {
            Some((k, v)) => cur.push((k.trim().to_string(), v.trim().to_string())),
            None => cur.push((line.to_string(), String::new())),
        }
    }
    flush(&mut cur, &params, &mut out);
    out
}

#[derive(Default, Debug, PartialEq, Eq)]
struct Counts {
    run: usize,
    /// Of the run cases, those the file expects to fail (and that we refuse).
    refused: usize,
    /// Cases outside this library's policy that we must refuse whatever the file says.
    policy_refused: usize,
    skipped_policy: usize,
    skipped_feature: usize,
}

// ---- AES KAT ------------------------------------------------------------------------------

fn aes_block(key: &[u8], pt: &[u8]) -> [u8; 16] {
    let mut b: [u8; 16] = pt.try_into().unwrap();
    match key.len() {
        16 => Aes128::new(key.try_into().unwrap()).encrypt_block(&mut b),
        32 => Aes256::new(key.try_into().unwrap()).encrypt_block(&mut b),
        n => panic!("key length {n}"),
    }
    b
}

/// ENCRYPT cases are run; DECRYPT cases (no AES decryption API: skipped by feature) are still
/// checked in the forward direction, `E_K(PLAINTEXT) = CIPHERTEXT`, which is the same pair.
fn aes_kat(file: &str, expect_each: usize) -> Counts {
    let mut c = Counts::default();
    let mut forward = 0;
    for b in blocks(file) {
        let key = hex(b.at("KEY"));
        let pt = hex(b.at("PLAINTEXT"));
        let ct = hex(b.at("CIPHERTEXT"));
        assert_eq!(
            &aes_block(&key, &pt)[..],
            &ct[..],
            "{file} COUNT {}",
            b.at("COUNT")
        );
        match b.param("section") {
            Some("ENCRYPT") => c.run += 1,
            Some("DECRYPT") => {
                c.skipped_feature += 1;
                forward += 1;
            }
            s => panic!("{file}: section {s:?}"),
        }
    }
    eprintln!("{file}: {c:?} ({forward} decryption pairs checked forward)");
    assert_eq!(
        (c.run, c.skipped_feature),
        (expect_each, expect_each),
        "{file}"
    );
    c
}

#[test]
fn aes_ecb_kat() {
    for (f, n) in [
        ("ECBGFSbox128.rsp", 7),
        ("ECBKeySbox128.rsp", 21),
        ("ECBVarKey128.rsp", 128),
        ("ECBVarTxt128.rsp", 128),
        ("ECBGFSbox256.rsp", 5),
        ("ECBKeySbox256.rsp", 16),
        ("ECBVarKey256.rsp", 256),
        ("ECBVarTxt256.rsp", 128),
    ] {
        aes_kat(f, n);
    }
}

// ---- GCM -----------------------------------------------------------------------------------

fn gcm_seal(key: &[u8], iv: &[u8; 12], aad: &[u8], buf: &mut [u8]) -> [u8; 16] {
    let t = match key.len() {
        16 => Aes128Gcm::new(key.try_into().unwrap()).encrypt_in_place_detached(iv, aad, buf),
        32 => Aes256Gcm::new(key.try_into().unwrap()).encrypt_in_place_detached(iv, aad, buf),
        n => panic!("key length {n}"),
    };
    t.unwrap().as_bytes().try_into().unwrap()
}

fn gcm_open(
    key: &[u8],
    iv: &[u8; 12],
    aad: &[u8],
    buf: &mut [u8],
    tag: &[u8; 16],
) -> Result<(), Error> {
    match key.len() {
        16 => Aes128Gcm::new(key.try_into().unwrap()).decrypt_in_place_detached(iv, aad, buf, tag),
        32 => Aes256Gcm::new(key.try_into().unwrap()).decrypt_in_place_detached(iv, aad, buf, tag),
        n => panic!("key length {n}"),
    }
}

/// Only 96-bit IVs and 128-bit tags are offered (TLS 1.3); the rest is skipped by policy.
fn gcm_applies(b: &Block) -> bool {
    b.param("IVlen") == Some("96") && b.param("Taglen") == Some("128")
}

fn gcm_encrypt(file: &str) -> Counts {
    let mut c = Counts::default();
    for b in blocks(file) {
        if !gcm_applies(&b) {
            c.skipped_policy += 1;
            continue;
        }
        let key = hex(b.at("Key"));
        let iv: [u8; 12] = hex(b.at("IV")).try_into().unwrap();
        let aad = hex(b.at("AAD"));
        let mut buf = hex(b.at("PT"));
        let want_ct = hex(b.at("CT"));
        let tag = gcm_seal(&key, &iv, &aad, &mut buf);
        assert_eq!(buf, want_ct, "{file} Count {}", b.at("Count"));
        assert_eq!(
            &tag[..],
            &hex(b.at("Tag"))[..],
            "{file} Count {}",
            b.at("Count")
        );
        // And back.
        gcm_open(&key, &iv, &aad, &mut buf, &tag).unwrap();
        assert_eq!(buf, hex(b.at("PT")));
        c.run += 1;
    }
    eprintln!("{file}: {c:?}");
    c
}

fn gcm_decrypt(file: &str) -> Counts {
    let mut c = Counts::default();
    for b in blocks(file) {
        if !gcm_applies(&b) {
            c.skipped_policy += 1;
            continue;
        }
        let key = hex(b.at("Key"));
        let iv: [u8; 12] = hex(b.at("IV")).try_into().unwrap();
        let aad = hex(b.at("AAD"));
        let ct = hex(b.at("CT"));
        let tag: [u8; 16] = hex(b.at("Tag")).try_into().unwrap();
        let mut buf = ct.clone();
        let r = gcm_open(&key, &iv, &aad, &mut buf, &tag);
        if b.get("FAIL").is_some() {
            assert_eq!(
                r,
                Err(Error::AuthenticationFailed),
                "{file} Count {}",
                b.at("Count")
            );
            assert_eq!(buf, ct, "no plaintext released");
            c.refused += 1;
        } else {
            r.unwrap_or_else(|e| panic!("{file} Count {}: {e:?}", b.at("Count")));
            assert_eq!(buf, hex(b.at("PT")), "{file} Count {}", b.at("Count"));
        }
        c.run += 1;
    }
    eprintln!("{file}: {c:?}");
    c
}

#[test]
fn gcm_encrypt_ext_iv() {
    for f in ["gcmEncryptExtIV128.rsp", "gcmEncryptExtIV256.rsp"] {
        let c = gcm_encrypt(f);
        assert_eq!((c.run, c.skipped_policy), (375, 7875 - 375), "{f}");
    }
}

#[test]
fn gcm_decrypt_with_failures() {
    for (f, fails) in [("gcmDecrypt128.rsp", 196), ("gcmDecrypt256.rsp", 191)] {
        let c = gcm_decrypt(f);
        assert_eq!(
            (c.run, c.refused, c.skipped_policy),
            (375, fails, 7875 - 375),
            "{f}"
        );
    }
}

// ---- ECDSA SigVer ----------------------------------------------------------------------------

fn digest(name: &str, msg: &[u8]) -> Vec<u8> {
    match name {
        "SHA-256" | "SHA256" => Sha256::digest(msg).to_vec(),
        "SHA-384" | "SHA384" => Sha384::digest(msg).to_vec(),
        "SHA-512" | "SHA512" => Sha512::digest(msg).to_vec(),
        h => panic!("hash {h}"),
    }
}

/// A big-endian integer from the file, left-padded to `n` bytes (`None` if it does not fit).
fn fixed(h: &str, n: usize) -> Option<Vec<u8>> {
    let h = if h.len() % 2 == 1 {
        format!("0{h}")
    } else {
        h.to_string()
    };
    let v = hex(&h);
    let v: Vec<u8> = v.iter().copied().skip_while(|&b| b == 0).collect();
    (v.len() <= n).then(|| {
        let mut o = vec![0u8; n - v.len()];
        o.extend_from_slice(&v);
        o
    })
}

fn ecdsa_case(curve: &str, b: &Block, hash: &str) -> bool {
    let n = if curve == "P-256" { 32 } else { 48 };
    let (Some(qx), Some(qy), Some(r), Some(s)) = (
        fixed(b.at("Qx"), n),
        fixed(b.at("Qy"), n),
        fixed(b.at("R"), n),
        fixed(b.at("S"), n),
    ) else {
        return false;
    };
    let mut pk = vec![4u8];
    pk.extend_from_slice(&qx);
    pk.extend_from_slice(&qy);
    let d = digest(hash, &hex(b.at("Msg")));
    if curve == "P-256" {
        let (Ok(k), Ok(sig)) = (
            p256::VerifyingKey::from_sec1_bytes(&pk),
            p256::Signature::from_scalars(r[..].try_into().unwrap(), s[..].try_into().unwrap()),
        ) else {
            return false;
        };
        k.verify_digest_vartime(&d, &sig).is_ok()
    } else {
        let (Ok(k), Ok(sig)) = (
            p384::VerifyingKey::from_sec1_bytes(&pk),
            p384::Signature::from_scalars(r[..].try_into().unwrap(), s[..].try_into().unwrap()),
        ) else {
            return false;
        };
        k.verify_digest_vartime(&d, &sig).is_ok()
    }
}

#[test]
fn ecdsa_sigver() {
    let mut c = Counts::default();
    let mut per_section = std::collections::BTreeMap::new();
    for b in blocks("SigVer.rsp") {
        let sec = b.param("section").unwrap().to_string();
        let (curve, hash) = sec.split_once(',').unwrap();
        if !matches!(curve, "P-256" | "P-384") || !matches!(hash, "SHA-256" | "SHA-384" | "SHA-512")
        {
            c.skipped_policy += 1;
            continue;
        }
        let result = b.at("Result");
        let want = result.starts_with('P');
        assert!(want || result.starts_with('F'), "{result}");
        let got = ecdsa_case(curve, &b, hash);
        assert_eq!(
            got,
            want,
            "SigVer.rsp [{sec}] Msg {}: {result}",
            &b.at("Msg")[..16]
        );
        c.run += 1;
        if !want {
            c.refused += 1;
        }
        *per_section.entry(sec).or_insert(0) += 1;
    }
    eprintln!("SigVer.rsp: {c:?}; per section {per_section:?}");
    assert_eq!(per_section.len(), 6);
    assert!(per_section.values().all(|&n| n == 15));
    assert_eq!((c.run, c.refused, c.skipped_policy), (90, 72, 1125 - 90));
}

// ---- RSA SigVer ------------------------------------------------------------------------------

/// A big-endian integer as printed in the RSA files (odd digit counts happen: `e = 10001`),
/// without leading zero bytes.
fn int_hex(h: &str) -> Vec<u8> {
    let h = if h.len() % 2 == 1 {
        format!("0{h}")
    } else {
        h.to_string()
    };
    hex(&h).into_iter().skip_while(|&b| b == 0).collect()
}

fn rsa_hash(h: &str) -> Option<RsaHash> {
    match h {
        "SHA256" => Some(RsaHash::Sha256),
        "SHA384" => Some(RsaHash::Sha384),
        "SHA512" => Some(RsaHash::Sha512),
        _ => None,
    }
}

/// Runs a SigVer15 or SigVerPSS file. The modulus `n` comes from the block that holds it.
fn rsa_sigver(file: &str, pss: bool) -> Counts {
    let mut c = Counts::default();
    let mut n: Option<Vec<u8>> = None;
    let mut policy_valid_refused = 0;
    // (cases with a left-padded Msg or S, of which valid)
    let mut padded = (0, 0);
    for b in blocks(file) {
        if let Some(v) = b.get("n") {
            n = Some(int_hex(v));
            continue;
        }
        let Some(alg) = b.get("SHAAlg") else {
            continue; // p, q of the PSS file: not needed for verification
        };
        let bits: usize = b.param("mod").unwrap().parse().unwrap();
        let (Some(h), true) = (rsa_hash(alg), bits >= 2048) else {
            c.skipped_policy += 1;
            continue;
        };
        let result = b.at("Result");
        let want = result.starts_with('P');
        assert!(want || result.starts_with('F'), "{result}");
        let nn = n.as_ref().unwrap();
        // The SigVer15 file prints Msg and S as integers: leading zero nibbles and bytes are
        // dropped in some cases (Msg of 254 or 255 hex digits instead of 256, S one digit or
        // byte short). Every message is 128 bytes and every signature k bytes (I2OSP), so
        // both are left-padded back; the valid cases among them verify only if that is right.
        let msg = fixed(b.at("Msg"), 128).unwrap();
        let sig = fixed(b.at("S"), nn.len()).unwrap_or_else(|| hex(b.at("S")));
        if b.at("Msg").len() != 256 || b.at("S").len() != 2 * nn.len() {
            padded.0 += 1;
            if want {
                padded.1 += 1;
            }
        }
        let d = digest(alg, &msg);
        let got = match PublicKey::from_components(nn, &int_hex(b.at("e"))) {
            Err(_) => false,
            Ok(k) if pss => k.verify_pss_vartime(h, &d, &sig).is_ok(),
            Ok(k) => k.verify_pkcs1v15_vartime(h, &d, &sig).is_ok(),
        };
        if pss {
            // "00" is how the file writes an empty salt.
            let salt = b.at("SaltVal");
            let slen = if salt == "00" { 0 } else { salt.len() / 2 };
            if slen != d.len() {
                assert!(
                    !got,
                    "{file} {bits} {alg} salt {slen}: accepted outside the policy"
                );
                c.policy_refused += 1;
                if want {
                    policy_valid_refused += 1;
                }
                continue;
            }
        }
        assert_eq!(
            got,
            want,
            "{file} mod {bits} {alg} Msg {}: {result}",
            &b.at("Msg")[..16]
        );
        c.run += 1;
        if !want {
            c.refused += 1;
        }
    }
    eprintln!(
        "{file}: {c:?}; {policy_valid_refused} valid-by-NIST signatures refused by the salt \
         policy; {} cases with a left-padded Msg or S, {} of them valid",
        padded.0, padded.1
    );
    if pss {
        assert_eq!(policy_valid_refused, 9, "{file}");
        assert_eq!(padded, (0, 0), "{file}");
    } else {
        // The integer-printed values (see above) are exercised, valid ones included.
        assert!(padded.0 > 0 && padded.1 > 0, "{file}: {padded:?}");
    }
    c
}

#[test]
fn rsa_sigver15() {
    let c = rsa_sigver("SigVer15_186-3.rsp", false);
    // 2048 and 3072 bits x SHA-256/384/512 x 18 cases (3 valid each); 1024-bit keys and
    // SHA-1/SHA-224 skipped by policy.
    assert_eq!(
        c,
        Counts {
            run: 108,
            refused: 90,
            policy_refused: 0,
            skipped_policy: 270 - 108,
            skipped_feature: 0,
        }
    );
}

#[test]
fn rsa_sigver_pss() {
    let c = rsa_sigver("SigVerPSS_186-3.rsp", true);
    // 2048 bits with SHA-256/384/512 use salt length = hash length: run. The 3072-bit
    // sections use salts of 0 and 24 bytes: refused by policy (asserted, valid ones counted).
    assert_eq!(
        c,
        Counts {
            run: 54,
            refused: 45,
            policy_refused: 54,
            skipped_policy: 270 - 108,
            skipped_feature: 0,
        }
    );
}
