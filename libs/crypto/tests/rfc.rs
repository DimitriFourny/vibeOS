//! Every test vector of RFC 4231 (HMAC-SHA-2), RFC 5869 (HKDF, SHA-256 cases), RFC 7748
//! (X25519), RFC 8032 section 7.1 (Ed25519) and RFC 8439 (ChaCha20, Poly1305, AEAD; main text
//! and appendix A). The vectors were extracted mechanically from the RFC texts into
//! `tests/vectors/rfc/` (see the README there).

mod common;

use common::{hex, hex_n, records};
use vibe_crypto::aead::ChaCha20Poly1305;
use vibe_crypto::cipher::{ChaCha20, ChaCha20Legacy};
use vibe_crypto::ed25519::{Signature, SigningKey, VerifyingKey};
use vibe_crypto::hash::{Hash, Sha256, Sha384, Sha512};
use vibe_crypto::kdf::HkdfSha256;
use vibe_crypto::mac::{HmacSha256, HmacSha384, HmacSha512, Poly1305};
use vibe_crypto::x25519::{self, PublicKey, SecretKey};

// ---- RFC 4231 --------------------------------------------------------------------------------

#[test]
fn rfc4231_hmac_sha2() {
    let recs = records("rfc/rfc4231.txt");
    assert_eq!(recs.len(), 7);
    let mut checked = 0;
    for r in &recs {
        let key = r.hex("Key");
        let data = r.hex("Data");
        // Test case 5 lists outputs truncated to 128 bits.
        let cmp = |name: &str, full: &[u8]| {
            let want = r.hex(name);
            assert_eq!(&full[..want.len()], &want[..], "{} {name}", r.name);
        };
        cmp("HMAC-SHA-256", HmacSha256::mac(&key, &data).as_bytes());
        cmp("HMAC-SHA-384", HmacSha384::mac(&key, &data).as_bytes());
        cmp("HMAC-SHA-512", HmacSha512::mac(&key, &data).as_bytes());
        // Streaming, one byte at a time.
        let mut h = HmacSha512::new(&key);
        for b in &data {
            h.update(&[*b]);
        }
        cmp("HMAC-SHA-512", h.finalize().as_bytes());
        // verify() accepts full-length tags only.
        if r.hex("HMAC-SHA-256").len() == 32 {
            let mut h = HmacSha256::new(&key);
            h.update(&data);
            h.verify(&r.hex("HMAC-SHA-256")).unwrap();
        }
        checked += 1;
    }
    assert_eq!(checked, 7);
}

// ---- RFC 5869 --------------------------------------------------------------------------------

#[test]
fn rfc5869_hkdf_sha256() {
    let recs = records("rfc/rfc5869.txt");
    let mut n = 0;
    for r in recs.iter().filter(|r| r.get("Hash") == Some("SHA-256")) {
        let ikm = r.hex("IKM");
        let salt = r.hex("salt");
        let info = r.hex("info");
        let l: usize = r.get("L").unwrap().parse().unwrap();
        let k = HkdfSha256::extract(&salt, &ikm);
        assert_eq!(k.prk(), &r.hex("PRK")[..], "{}", r.name);
        let mut okm = vec![0u8; l];
        k.expand(&info, &mut okm).unwrap();
        assert_eq!(okm, r.hex("OKM"), "{}", r.name);
        // Same through from_prk and a split info.
        let k2 = HkdfSha256::from_prk(&r.hex("PRK")).unwrap();
        let mut okm2 = vec![0u8; l];
        let (a, b) = info.split_at(info.len() / 2);
        k2.expand_multi(&[a, b], &mut okm2).unwrap();
        assert_eq!(okm2, okm);
        n += 1;
    }
    assert_eq!(n, 3);
}

// ---- RFC 7748 --------------------------------------------------------------------------------

#[test]
fn rfc7748_x25519_vectors() {
    for (k, u, out) in [
        (
            "a546e36bf0527c9d3b16154b82465edd62144c0ac1fc5a18506a2244ba449ac4",
            "e6db6867583030db3594c1a424b15f7c726624ec26b3353b10a903a6d0ab1c4c",
            "c3da55379de9c6908e94ea4df28d084f32eccf03491c71f754b4075577a28552",
        ),
        (
            "4b66e9d4d1b4673c5ad22691957d6af5c11b6421e0ea01d42ca4169e7918ba0d",
            "e5210f12786811d3f4b7959d0538ae2c31dbe7106fc03c3efc4cd549c715a493",
            "95cbde9476e8907d7aade45cb4b873f88b595a68799fa152e6f8f7647aac7957",
        ),
    ] {
        assert_eq!(
            x25519::x25519_unchecked(&hex_n(k), &hex_n(u)),
            hex_n::<32>(out)
        );
    }
}

fn x25519_iterate(n: u32) -> [u8; 32] {
    let mut k = x25519::BASEPOINT;
    let mut u = x25519::BASEPOINT;
    for _ in 0..n {
        let r = x25519::x25519_unchecked(&k, &u);
        u = k;
        k = r;
    }
    k
}

#[test]
fn rfc7748_x25519_iterated_1_and_1000() {
    assert_eq!(
        x25519_iterate(1),
        hex_n::<32>("422c8e7a6227d7bca1350b3e2bb7279f7897b87bb6854b783c60e80311ae3079")
    );
    assert_eq!(
        x25519_iterate(1000),
        hex_n::<32>("684cf59ba83309552800ef566f2f4d3c1c3887c49360e3875f2eb94d99532c51")
    );
}

/// `cargo test -p vibe-crypto --release --test rfc -- --ignored` (about a minute).
#[test]
#[ignore]
fn rfc7748_x25519_iterated_1000000() {
    assert_eq!(
        x25519_iterate(1_000_000),
        hex_n::<32>("7c3911e0ab2586fd864497297e575e6f3bc601c0883c30df5f4dd2d24f665424")
    );
}

#[test]
fn rfc7748_diffie_hellman() {
    let a = SecretKey::from_bytes(&hex_n(
        "77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a",
    ));
    let b = SecretKey::from_bytes(&hex_n(
        "5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb",
    ));
    let ka = a.public_key();
    let kb = b.public_key();
    assert_eq!(
        ka,
        PublicKey(hex_n(
            "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a"
        ))
    );
    assert_eq!(
        kb,
        PublicKey(hex_n(
            "de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f"
        ))
    );
    let k = hex_n::<32>("4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742");
    assert_eq!(a.diffie_hellman(&kb).unwrap().as_bytes(), &k);
    assert_eq!(b.diffie_hellman(&ka).unwrap().as_bytes(), &k);
}

// ---- RFC 8032 --------------------------------------------------------------------------------

#[test]
fn rfc8032_ed25519() {
    let recs = records("rfc/rfc8032.txt");
    assert_eq!(recs.len(), 5);
    for r in &recs {
        let sk = SigningKey::from_seed(&hex_n(r.get("sk").unwrap()));
        let pk: [u8; 32] = hex_n(r.get("pk").unwrap());
        let msg = r.hex("msg");
        let sig: [u8; 64] = hex_n(r.get("sig").unwrap());
        assert_eq!(sk.verifying_key().as_bytes(), &pk, "{}", r.name);
        assert_eq!(sk.sign(&msg).to_bytes(), sig, "{}", r.name);
        let vk = VerifyingKey::from_bytes(&pk).unwrap();
        vk.verify_vartime(&msg, &Signature::from_bytes(&sig))
            .unwrap();
        // Any single-bit change in the message or signature must fail.
        if !msg.is_empty() {
            let mut m = msg.clone();
            m[0] ^= 1;
            assert!(vk.verify_vartime(&m, &Signature(sig)).is_err());
        }
        for bit in [0, 7, 255, 256, 300, 511] {
            let mut s = sig;
            s[bit / 8] ^= 1 << (bit % 8);
            assert!(
                vk.verify_vartime(&msg, &Signature(s)).is_err(),
                "{} bit {bit}",
                r.name
            );
        }
    }
}

// ---- RFC 8439 --------------------------------------------------------------------------------

fn rfc8439() -> Vec<common::Record> {
    records("rfc/rfc8439.txt")
}

fn rec<'a>(all: &'a [common::Record], name: &str) -> &'a common::Record {
    all.iter()
        .find(|r| r.name == name)
        .unwrap_or_else(|| panic!("no record {name}"))
}

fn keystream(key: &[u8; 32], nonce: &[u8; 12], counter: u32, n: usize) -> Vec<u8> {
    let mut v = vec![0u8; n];
    ChaCha20::new(key, nonce, counter)
        .apply_keystream(&mut v)
        .unwrap();
    v
}

const KEY_00_1F: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";

#[test]
fn rfc8439_2_3_2_block_function() {
    let all = rfc8439();
    let r = rec(&all, "2.3.2.");
    let ks = keystream(&hex_n(KEY_00_1F), &hex_n("000000090000004a00000000"), 1, 64);
    assert_eq!(ks, r.hex("Serialized Block"));
}

#[test]
fn rfc8439_2_4_2_encryption() {
    let all = rfc8439();
    let r = rec(&all, "2.4.2.");
    let mut buf = r.hex("Plaintext Sunscreen");
    ChaCha20::new(&hex_n(KEY_00_1F), &hex_n("000000000000004a00000000"), 1)
        .apply_keystream(&mut buf)
        .unwrap();
    assert_eq!(buf, r.hex("Ciphertext Sunscreen"));
}

#[test]
fn rfc8439_2_5_2_poly1305() {
    let all = rfc8439();
    let r = rec(&all, "2.5.2.");
    let key = hex_n("85d6be7857556d337f4452fe42d506a80103808afb0db2fd4abff6af4149f51b");
    assert_eq!(
        Poly1305::mac(&key, &r.hex("Message to be Authenticated")),
        hex_n::<16>("a8061dc1305136c6c22b8baf0c0127a9")
    );
}

#[test]
fn rfc8439_2_6_2_poly1305_key_generation() {
    let all = rfc8439();
    let r = rec(&all, "2.6.2.");
    let ks = keystream(
        &hex_n(&common::to_hex(&r.hex("Key"))),
        &hex_n(&common::to_hex(&r.hex("Nonce"))),
        0,
        32,
    );
    assert_eq!(ks, r.hex("Output bytes"));
}

#[test]
fn rfc8439_2_8_2_aead() {
    let all = rfc8439();
    let r = rec(&all, "2.8.2.");
    let key: [u8; 32] = r.hex("Key").try_into().unwrap();
    let mut nonce = [0u8; 12];
    nonce[..4].copy_from_slice(&r.hex("32-bit fixed-common part"));
    nonce[4..].copy_from_slice(&r.hex("IV"));
    let aad = r.hex("AAD");
    let pt = r.hex("Plaintext");
    let tag = hex_n::<16>("1ae10b594f09e26a7e902ecbd0600691");
    // The intermediate one-time key and MAC input printed in the RFC.
    assert_eq!(keystream(&key, &nonce, 0, 32), r.hex("Poly1305 Key"));
    let aead = ChaCha20Poly1305::new(&key);
    let mut buf = pt.clone();
    let t = aead
        .encrypt_in_place_detached(&nonce, &aad, &mut buf)
        .unwrap();
    assert_eq!(buf, r.hex("Ciphertext"));
    assert_eq!(t, tag);
    let mac_input = r.hex("AEAD Construction for Poly1305");
    assert_eq!(
        Poly1305::mac(&r.hex("Poly1305 Key").try_into().unwrap(), &mac_input),
        tag
    );
    aead.decrypt_in_place_detached(&nonce, &aad, &mut buf, &tag)
        .unwrap();
    assert_eq!(buf, pt);
}

#[test]
fn rfc8439_a1_block_functions() {
    let all = rfc8439();
    let mut n = 0;
    for r in all.iter().filter(|r| r.name.starts_with("A.1.")) {
        let c: u32 = r.get("counter").unwrap().parse().unwrap();
        let ks = keystream(
            &r.hex("Key").try_into().unwrap(),
            &r.hex("Nonce").try_into().unwrap(),
            c,
            64,
        );
        assert_eq!(ks, r.hex("Keystream"), "{}", r.name);
        n += 1;
    }
    assert_eq!(n, 5);
}

#[test]
fn rfc8439_a2_encryption() {
    let all = rfc8439();
    let mut n = 0;
    for r in all.iter().filter(|r| r.name.starts_with("A.2.")) {
        let c: u32 = r.get("counter").unwrap().parse().unwrap();
        let mut buf = r.hex("Plaintext");
        ChaCha20::new(
            &r.hex("Key").try_into().unwrap(),
            &r.hex("Nonce").try_into().unwrap(),
            c,
        )
        .apply_keystream(&mut buf)
        .unwrap();
        assert_eq!(buf, r.hex("Ciphertext"), "{}", r.name);
        n += 1;
    }
    assert_eq!(n, 3);
}

#[test]
fn rfc8439_a3_poly1305() {
    let all = rfc8439();
    let mut n = 0;
    for r in all.iter().filter(|r| r.name.starts_with("A.3.")) {
        let (key, msg, tag): ([u8; 32], Vec<u8>, Vec<u8>) = match r.get("One-time Poly1305 Key") {
            Some(k) => (hex_n(k), r.hex("Text to MAC"), r.hex("Tag")),
            None => {
                let mut k = [0u8; 32];
                k[..16].copy_from_slice(&r.hex("R"));
                k[16..].copy_from_slice(&r.hex("S"));
                (k, r.hex("data"), r.hex("tag"))
            }
        };
        assert_eq!(
            Poly1305::mac(&key, &msg).as_bytes().to_vec(),
            tag,
            "{}",
            r.name
        );
        n += 1;
    }
    assert_eq!(n, 11);
}

#[test]
fn rfc8439_a4_poly1305_key_generation() {
    let all = rfc8439();
    let mut n = 0;
    for r in all.iter().filter(|r| r.name.starts_with("A.4.")) {
        let ks = keystream(
            &r.hex("The ChaCha20 Key").try_into().unwrap(),
            &r.hex("The nonce").try_into().unwrap(),
            0,
            32,
        );
        assert_eq!(ks, r.hex("Poly1305 one-time key"), "{}", r.name);
        n += 1;
    }
    assert_eq!(n, 3);
}

#[test]
fn rfc8439_a5_aead_decryption() {
    let all = rfc8439();
    let r = rec(&all, "A.5.");
    let aead = ChaCha20Poly1305::new(&r.hex("The ChaCha20 Key").try_into().unwrap());
    let nonce: [u8; 12] = r.hex("The nonce").try_into().unwrap();
    let aad = r.hex("The AAD");
    let tag: [u8; 16] = r.hex("Received Tag").try_into().unwrap();
    assert_eq!(r.hex("Calculated Tag"), tag);
    let mut buf = r.hex("Ciphertext");
    aead.decrypt_in_place_detached(&nonce, &aad, &mut buf, &tag)
        .unwrap();
    assert_eq!(buf, r.hex("Plaintext"));
    // The RFC also prints the MAC input: check it against the Poly1305 key it gives.
    assert_eq!(
        Poly1305::mac(
            &r.hex("Poly1305 one-time key").try_into().unwrap(),
            &r.hex("Poly1305 Input")
        ),
        tag
    );
}

// ---- the original ChaCha20 layout -------------------------------------------------------------

/// The 64-bit-counter layout agrees with the IETF one when the high counter word and the
/// first nonce word are the same (both are state words 13..15).
#[test]
fn chacha20_legacy_layout_matches_ietf() {
    let key = hex_n::<32>(KEY_00_1F);
    let nonce8 = hex_n::<8>("0001020304050607");
    let mut a = vec![0u8; 200];
    ChaCha20Legacy::new(&key, &nonce8, 7)
        .apply_keystream(&mut a)
        .unwrap();
    let mut nonce12 = [0u8; 12];
    nonce12[4..].copy_from_slice(&nonce8); // word 13 = counter high = 0
    let mut b = vec![0u8; 200];
    ChaCha20::new(&key, &nonce12, 7)
        .apply_keystream(&mut b)
        .unwrap();
    assert_eq!(a, b);
}

/// Bernstein's original test vector for the 64-bit-nonce layout (all-zero key and nonce),
/// as used by OpenSSH's chacha20-poly1305@openssh.com: the same keystream as RFC 8439 A.1 #1.
#[test]
fn chacha20_legacy_zero_vector() {
    let all = rfc8439();
    let r = rec(&all, "A.1.#1");
    let mut ks = vec![0u8; 64];
    ChaCha20Legacy::new(&[0; 32], &[0; 8], 0)
        .apply_keystream(&mut ks)
        .unwrap();
    assert_eq!(ks, r.hex("Keystream"));
}

// ---- hashes: FIPS 180-4 appendix examples --------------------------------------------------

#[test]
fn fips180_examples() {
    let abc = b"abc";
    let two = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
    let four = b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu";
    assert_eq!(
        Sha256::digest(abc),
        hex_n::<32>("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
    );
    assert_eq!(
        Sha256::digest(two),
        hex_n::<32>("248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1")
    );
    assert_eq!(
        Sha384::digest(abc).to_vec(),
        hex(
            "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7"
        )
    );
    assert_eq!(
        Sha384::digest(four).to_vec(),
        hex(
            "09330c33f71147e83d192fc782cd1b4753111b173b3b05d22fa08086e3b0f712fcc7c71a557e2db966c3e9fa91746039"
        )
    );
    assert_eq!(
        Sha512::digest(abc).to_vec(),
        hex(
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
        )
    );
    assert_eq!(
        Sha512::digest(four).to_vec(),
        hex(
            "8e959b75dae313da8cf4f72814fc143f8f7779c6eb9f7fa17299aeadb6889018501d289e4900f7e4331b99dec4b5433ac7d329eeb6dd26545e96e55b874be909"
        )
    );
    // One million 'a', streamed in uneven pieces.
    let chunk = vec![b'a'; 1000];
    let mut h256 = Sha256::new();
    let mut h512 = Sha512::new();
    for _ in 0..1000 {
        h256.update(&chunk[..333]);
        h256.update(&chunk[333..]);
        h512.update(&chunk);
    }
    assert_eq!(
        h256.finalize(),
        hex_n::<32>("cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0")
    );
    assert_eq!(
        h512.finalize().to_vec(),
        hex(
            "e718483d0ce769644e2e42c7bc15b4638e1f98b13b2044285632a803afa973ebde0ff244877ea60a4cb0432ce577c31beb009c5c2c49aa2e4eadb217ad8cc09b"
        )
    );
}
