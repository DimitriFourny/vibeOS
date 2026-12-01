//! Project Wycheproof (C2SP/wycheproof, `testvectors_v1/`; see `tests/vectors/README.md` for
//! the commit). Every case of every file is checked against its expected result.
//!
//! "acceptable" cases (Wycheproof's word for "either answer is defensible") are pinned to
//! the policy this crate documents, so a change of behaviour shows up here:
//! * X25519: all of them (twist points, low-order and non-canonical public keys) must produce
//!   exactly the listed raw output; the protocol API must reject exactly those whose output
//!   is all zero.
//! * Ed25519 `SmallOrderPublicKey`: rejected (the key does not even parse).
//! * Ed25519 `MixedOrderPublicKey`: the key parses; the signature is accepted iff the
//!   cofactorless equation holds, recomputed independently with the constant-time
//!   multiplication.

mod common;

use common::{Json, wycheproof};
use vibe_crypto::Error;
use vibe_crypto::aead::ChaCha20Poly1305;
use vibe_crypto::cipher::{ChaCha20, ChaCha20Legacy};
use vibe_crypto::curve25519::{EdwardsPoint, Scalar};
use vibe_crypto::ed25519::{Signature, VerifyingKey};
use vibe_crypto::hash::{Hash, Sha256, Sha384, Sha512};
use vibe_crypto::kdf::Hkdf;
use vibe_crypto::mac::Hmac;
use vibe_crypto::x25519::{self, PublicKey, SecretKey};

fn result(t: &Json) -> &str {
    t.at("result").str()
}

#[derive(Default, Debug)]
struct Tally {
    valid: usize,
    invalid: usize,
    acceptable: usize,
}

impl Tally {
    fn count(&mut self, t: &Json) {
        match result(t) {
            "valid" => self.valid += 1,
            "invalid" => self.invalid += 1,
            "acceptable" => self.acceptable += 1,
            r => panic!("unknown result {r}"),
        }
    }
}

#[test]
fn x25519() {
    let cases = wycheproof("x25519_test.json");
    let mut tally = Tally::default();
    let mut zero = 0;
    for (g, t) in &cases {
        assert_eq!(g.at("curve").str(), "curve25519");
        let id = t.at("tcId").num();
        let public: [u8; 32] = t.at("public").hex().try_into().expect("32-byte public");
        let private: [u8; 32] = t.at("private").hex().try_into().expect("32-byte private");
        let shared: [u8; 32] = t.at("shared").hex().try_into().unwrap();
        assert_ne!(
            result(t),
            "invalid",
            "tc {id}: no invalid cases expected in this file"
        );
        assert_eq!(
            x25519::x25519_unchecked(&private, &public),
            shared,
            "tc {id}"
        );
        let dh = SecretKey::from_bytes(&private).diffie_hellman(&PublicKey(public));
        if shared == [0; 32] {
            assert_eq!(dh.unwrap_err(), Error::ZeroSharedSecret, "tc {id}");
            assert!(t.flags().iter().any(|f| f == "ZeroSharedSecret"), "tc {id}");
            zero += 1;
        } else {
            assert_eq!(dh.unwrap().as_bytes(), &shared, "tc {id}");
        }
        tally.count(t);
    }
    eprintln!(
        "x25519: {} cases {tally:?}, {zero} all-zero outputs rejected",
        cases.len()
    );
    assert_eq!(cases.len(), 518);
    common::pin_wycheproof(
        "x25519_test.json",
        [tally.valid, tally.invalid, tally.acceptable, 0],
    );
}

#[test]
fn ed25519() {
    let cases = wycheproof("ed25519_test.json");
    let mut tally = Tally::default();
    let (mut small, mut mixed_ok, mut mixed_bad) = (0, 0, 0);
    for (g, t) in &cases {
        let id = t.at("tcId").num();
        let pk: [u8; 32] = g.at("publicKey").at("pk").hex().try_into().unwrap();
        let msg = t.at("msg").hex();
        let sig = t.at("sig").hex();
        let flags = t.flags();
        tally.count(t);
        let key = VerifyingKey::from_bytes(&pk);
        if flags.iter().any(|f| f == "SmallOrderPublicKey") {
            assert_eq!(result(t), "acceptable");
            assert!(key.is_err(), "tc {id}: small-order key must be rejected");
            small += 1;
            continue;
        }
        let key = key.unwrap_or_else(|_| panic!("tc {id}: key rejected"));
        let accepted = match <[u8; 64]>::try_from(sig.as_slice()) {
            Ok(s) => key.verify_vartime(&msg, &Signature(s)).is_ok(),
            Err(_) => false, // wrong length: not even a signature
        };
        match result(t) {
            "valid" => assert!(accepted, "tc {id} {}", t.at("comment").str()),
            "invalid" => assert!(!accepted, "tc {id} {}", t.at("comment").str()),
            _ => {
                assert!(flags.iter().any(|f| f == "MixedOrderPublicKey"), "tc {id}");
                let s: [u8; 64] = sig.as_slice().try_into().unwrap();
                assert_eq!(accepted, cofactorless_holds(&pk, &msg, &s), "tc {id}");
                if accepted {
                    mixed_ok += 1;
                } else {
                    mixed_bad += 1;
                }
            }
        }
    }
    eprintln!(
        "ed25519: {} cases {tally:?}; acceptable: {small} small-order keys rejected, \
         mixed-order keys: {mixed_ok} accepted, {mixed_bad} rejected",
        cases.len()
    );
    assert_eq!(cases.len(), 210);
    common::pin_wycheproof(
        "ed25519_test.json",
        [tally.valid, tally.invalid, tally.acceptable, 0],
    );
}

/// `[S]B == R + [k]A`, with the constant-time multiplication (a code path independent of
/// verification's variable-time double multiplication).
fn cofactorless_holds(pk: &[u8; 32], msg: &[u8], sig: &[u8; 64]) -> bool {
    let a = EdwardsPoint::decompress_vartime(pk).unwrap();
    let Some(r) = EdwardsPoint::decompress_vartime(sig[..32].try_into().unwrap()) else {
        return false;
    };
    let Some(s) = Scalar::from_canonical_bytes(sig[32..].try_into().unwrap()) else {
        return false;
    };
    if r.is_small_order().into_bool() {
        return false;
    }
    let mut h = Sha512::new();
    h.update(&sig[..32]);
    h.update(pk);
    h.update(msg);
    let k = Scalar::from_bytes_mod_order_wide(&h.finalize());
    EdwardsPoint::mul_base(&s) == r.add(&a.mul(&k))
}

#[test]
fn chacha20_poly1305() {
    let cases = wycheproof("chacha20_poly1305_test.json");
    let mut tally = Tally::default();
    let mut bad_nonce = 0;
    for (_, t) in &cases {
        let id = t.at("tcId").num();
        tally.count(t);
        let key: [u8; 32] = t.at("key").hex().try_into().unwrap();
        let iv = t.at("iv").hex();
        let (aad, msg, ct, tag) = (
            t.at("aad").hex(),
            t.at("msg").hex(),
            t.at("ct").hex(),
            t.at("tag").hex(),
        );
        let Ok(nonce) = <[u8; 12]>::try_from(iv.as_slice()) else {
            // The API takes `&[u8; 12]`: other nonce sizes cannot be expressed at all.
            assert_eq!(result(t), "invalid", "tc {id}");
            bad_nonce += 1;
            continue;
        };
        let aead = ChaCha20Poly1305::new(&key);
        let tag16: [u8; 16] = tag.as_slice().try_into().unwrap();
        let mut buf = ct.clone();
        let dec = aead.decrypt_in_place_detached(&nonce, &aad, &mut buf, &tag16);
        match result(t) {
            "valid" => {
                dec.unwrap_or_else(|_| panic!("tc {id}"));
                assert_eq!(buf, msg, "tc {id}");
                let mut e = msg.clone();
                let got = aead
                    .encrypt_in_place_detached(&nonce, &aad, &mut e)
                    .unwrap();
                assert_eq!(
                    (e, got.as_bytes().to_vec()),
                    (ct.clone(), tag.clone()),
                    "tc {id}"
                );
            }
            _ => {
                assert_eq!(dec, Err(Error::AuthenticationFailed), "tc {id}");
                assert_eq!(buf, ct, "tc {id}: buffer changed on failure");
            }
        }
    }
    eprintln!(
        "chacha20-poly1305: {} cases {tally:?} ({bad_nonce} unrepresentable nonce sizes)",
        cases.len()
    );
    assert_eq!(cases.len(), 325);
    common::pin_wycheproof(
        "chacha20_poly1305_test.json",
        [tally.valid, tally.invalid, tally.acceptable, 0],
    );
}

/// HChaCha20 (draft-irtf-cfrg-xchacha), test-only: lets the XChaCha20 counter vectors
/// exercise `ChaCha20Legacy`'s 64-bit counter (XChaCha20 = ChaCha20Legacy under the HChaCha20
/// subkey, with the last 8 nonce bytes).
fn hchacha20(key: &[u8; 32], nonce: &[u8; 16]) -> [u8; 32] {
    let mut x = [0u32; 16];
    x[..4].copy_from_slice(&[0x61707865, 0x3320646e, 0x79622d32, 0x6b206574]);
    for i in 0..8 {
        x[4 + i] = u32::from_le_bytes(key[4 * i..4 * i + 4].try_into().unwrap());
    }
    for i in 0..4 {
        x[12 + i] = u32::from_le_bytes(nonce[4 * i..4 * i + 4].try_into().unwrap());
    }
    fn qr(x: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
        x[a] = x[a].wrapping_add(x[b]);
        x[d] = (x[d] ^ x[a]).rotate_left(16);
        x[c] = x[c].wrapping_add(x[d]);
        x[b] = (x[b] ^ x[c]).rotate_left(12);
        x[a] = x[a].wrapping_add(x[b]);
        x[d] = (x[d] ^ x[a]).rotate_left(8);
        x[c] = x[c].wrapping_add(x[d]);
        x[b] = (x[b] ^ x[c]).rotate_left(7);
    }
    for _ in 0..10 {
        qr(&mut x, 0, 4, 8, 12);
        qr(&mut x, 1, 5, 9, 13);
        qr(&mut x, 2, 6, 10, 14);
        qr(&mut x, 3, 7, 11, 15);
        qr(&mut x, 0, 5, 10, 15);
        qr(&mut x, 1, 6, 11, 12);
        qr(&mut x, 2, 7, 8, 13);
        qr(&mut x, 3, 4, 9, 14);
    }
    let mut out = [0u8; 32];
    for (i, w) in [0, 1, 2, 3, 12, 13, 14, 15].iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&x[*w].to_le_bytes());
    }
    out
}

#[test]
fn hchacha20_draft_vector() {
    // draft-irtf-cfrg-xchacha-03 section 2.2.1.
    let key = common::hex_n("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f");
    let nonce = common::hex_n("000000090000004a0000000031415927");
    assert_eq!(
        hchacha20(&key, &nonce),
        common::hex_n::<32>("82413b4227b27bfed30e42508a877d73a0f9e4d58a74a853c12ec41326d3ecdc")
    );
}

#[test]
fn chacha20_counter() {
    let cases = wycheproof("chacha20_counter_test.json");
    let mut tally = Tally::default();
    for (g, t) in &cases {
        let id = t.at("tcId").num();
        tally.count(t);
        let key: [u8; 32] = t.at("key").hex().try_into().unwrap();
        let iv = t.at("iv").hex();
        let ctr = t.at("initialCounter").hex();
        let msg = t.at("msg").hex();
        let mut buf = msg.clone();
        let r = match g.at("algorithm").str() {
            "ChaCha20-IETF" => {
                let c = u32::from_le_bytes(ctr.as_slice().try_into().unwrap());
                ChaCha20::new(&key, &iv.as_slice().try_into().unwrap(), c).apply_keystream(&mut buf)
            }
            "XChaCha20" => {
                let c = u64::from_le_bytes(ctr.as_slice().try_into().unwrap());
                let sub = hchacha20(&key, &iv[..16].try_into().unwrap());
                ChaCha20Legacy::new(&sub, &iv[16..].try_into().unwrap(), c)
                    .apply_keystream(&mut buf)
            }
            a => panic!("unexpected algorithm {a}"),
        };
        match result(t) {
            "valid" => {
                r.unwrap_or_else(|_| panic!("tc {id}"));
                assert_eq!(buf, t.at("ct").hex(), "tc {id}");
            }
            _ => {
                assert_eq!(r, Err(Error::KeystreamExhausted), "tc {id}");
                assert_eq!(buf, msg, "tc {id}: changed on failure");
            }
        }
    }
    eprintln!("chacha20 counter: {} cases {tally:?}", cases.len());
    assert_eq!(cases.len(), 42);
    common::pin_wycheproof(
        "chacha20_counter_test.json",
        [tally.valid, tally.invalid, tally.acceptable, 0],
    );
}

fn hmac_file<H: Hash>(file: &str, n: usize) {
    let cases = wycheproof(file);
    let mut tally = Tally::default();
    for (g, t) in &cases {
        let id = t.at("tcId").num();
        tally.count(t);
        let tag_bytes = g.at("tagSize").num() as usize / 8;
        let tag = t.at("tag").hex();
        let full = Hmac::<H>::mac(&t.at("key").hex(), &t.at("msg").hex());
        let ok = tag.len() == tag_bytes && full.as_bytes()[..tag_bytes] == tag[..];
        assert_eq!(
            ok,
            result(t) == "valid",
            "{file} tc {id} {}",
            t.at("comment").str()
        );
        if tag_bytes == H::OUTPUT_LEN && tag.len() == tag_bytes {
            let mut m = Hmac::<H>::new(&t.at("key").hex());
            m.update(&t.at("msg").hex());
            assert_eq!(m.verify(&tag).is_ok(), ok, "{file} tc {id} verify()");
        }
    }
    eprintln!("{file}: {} cases {tally:?}", cases.len());
    assert_eq!(cases.len(), n);
    common::pin_wycheproof(file, [tally.valid, tally.invalid, tally.acceptable, 0]);
}

#[test]
fn hmac_sha256() {
    hmac_file::<Sha256>("hmac_sha256_test.json", 174);
}

#[test]
fn hmac_sha384() {
    hmac_file::<Sha384>("hmac_sha384_test.json", 174);
}

#[test]
fn hmac_sha512() {
    hmac_file::<Sha512>("hmac_sha512_test.json", 174);
}

fn hkdf_file<H: Hash>(file: &str, n: usize) {
    let cases = wycheproof(file);
    let mut tally = Tally::default();
    for (_, t) in &cases {
        let id = t.at("tcId").num();
        tally.count(t);
        let size = t.at("size").num() as usize;
        let k = Hkdf::<H>::extract(&t.at("salt").hex(), &t.at("ikm").hex());
        let mut okm = vec![0u8; size];
        let r = k.expand(&t.at("info").hex(), &mut okm);
        match result(t) {
            "valid" => {
                r.unwrap_or_else(|_| panic!("{file} tc {id}"));
                assert_eq!(okm, t.at("okm").hex(), "{file} tc {id}");
            }
            _ => assert_eq!(
                r,
                Err(Error::InvalidLength),
                "{file} tc {id} {}",
                t.at("comment").str()
            ),
        }
    }
    eprintln!("{file}: {} cases {tally:?}", cases.len());
    assert_eq!(cases.len(), n);
    common::pin_wycheproof(file, [tally.valid, tally.invalid, tally.acceptable, 0]);
}

#[test]
fn hkdf_sha256() {
    hkdf_file::<Sha256>("hkdf_sha256_test.json", 86);
}

#[test]
fn hkdf_sha384() {
    hkdf_file::<Sha384>("hkdf_sha384_test.json", 83);
}

#[test]
fn hkdf_sha512() {
    hkdf_file::<Sha512>("hkdf_sha512_test.json", 83);
}

/// Every Wycheproof file in the tree has pinned counts (and every pinned file exists).
#[test]
fn every_file_has_pinned_counts() {
    let dir = common::vectors("wycheproof");
    let mut files: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.ends_with(".json"))
        .collect();
    files.sort();
    let mut pinned: Vec<String> = common::WYCHEPROOF_COUNTS
        .iter()
        .map(|(f, _)| f.to_string())
        .collect();
    pinned.sort();
    assert_eq!(files, pinned);
}
