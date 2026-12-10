//! AES and AES-GCM: specification vectors (FIPS 197, the GCM specification), the independent
//! oracle (OpenSSL's libcrypto through `tests/oracle/gen_aes_gcm.py`), Project Wycheproof when
//! its file is present, and negative/structural tests (tampering of every tag bit and every
//! byte, wrong nonces, lengths, buffers after failure, the sealing/opening keys, erasure).
//!
//! ```sh
//! cargo test -p vibe-crypto --test aes_gcm
//! cargo test -p vibe-crypto --release --test aes_gcm -- --ignored   # live oracle, more cases
//! ```

mod common;

use std::mem::MaybeUninit;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::{Json, Rng, hex, hex_n, vectors, wycheproof};
use vibe_crypto::Error;
use vibe_crypto::aead::aes_gcm::Features;
use vibe_crypto::aead::{Aead, Aes128Gcm, Aes256Gcm, OpeningKey, SealingKey, aes_gcm};
use vibe_crypto::cipher::{Aes128, Aes256};
use vibe_crypto::mac::Tag16;

// ---- one interface over both key sizes ---------------------------------------------------------

enum Gcm {
    A128(Aes128Gcm),
    A256(Aes256Gcm),
}

thread_local! {
    /// What `Gcm::new` keys with: software unless a test of the ARMv8 paths (each test runs on
    /// its own thread) says otherwise, so the same vector runners cover every back-end.
    static FEATURES: std::cell::Cell<Features> = const { std::cell::Cell::new(Features::SOFTWARE) };
}

impl Gcm {
    fn new(key: &[u8]) -> Gcm {
        let f = FEATURES.with(std::cell::Cell::get);
        match key.len() {
            16 => Gcm::A128(Aes128Gcm::new_with_features(key.try_into().unwrap(), f)),
            32 => Gcm::A256(Aes256Gcm::new_with_features(key.try_into().unwrap(), f)),
            n => panic!("key length {n}"),
        }
    }

    /// Through the `Aead` trait (the sequence keys' interface).
    fn seal_in_place(&self, iv: &[u8; 12], aad: &[u8], buf: &mut [u8]) -> Result<Tag16, Error> {
        match self {
            Gcm::A128(a) => Aead::seal_in_place(a, iv, aad, buf),
            Gcm::A256(a) => Aead::seal_in_place(a, iv, aad, buf),
        }
    }

    fn open_in_place(
        &self,
        iv: &[u8; 12],
        aad: &[u8],
        buf: &mut [u8],
        tag: &[u8; 16],
    ) -> Result<(), Error> {
        match self {
            Gcm::A128(a) => Aead::open_in_place(a, iv, aad, buf, tag),
            Gcm::A256(a) => Aead::open_in_place(a, iv, aad, buf, tag),
        }
    }

    /// `(ciphertext, tag)`, through both APIs (which must agree).
    fn seal(&self, iv: &[u8; 12], aad: &[u8], pt: &[u8]) -> (Vec<u8>, [u8; 16]) {
        let mut buf = pt.to_vec();
        let tag = self.seal_in_place(iv, aad, &mut buf).unwrap().into_bytes();
        let mut out = vec![0u8; pt.len() + 16];
        match self {
            Gcm::A128(a) => a.encrypt(iv, aad, pt, &mut out).unwrap(),
            Gcm::A256(a) => a.encrypt(iv, aad, pt, &mut out).unwrap(),
        }
        assert_eq!(&out[..pt.len()], &buf[..]);
        assert_eq!(&out[pt.len()..], &tag[..]);
        (buf, tag)
    }

    fn open(&self, iv: &[u8; 12], aad: &[u8], ct: &[u8], tag: &[u8; 16]) -> Result<Vec<u8>, Error> {
        let mut buf = ct.to_vec();
        let r = self.open_in_place(iv, aad, &mut buf, tag);
        let mut input = ct.to_vec();
        input.extend_from_slice(tag);
        let mut out = vec![0xeeu8; ct.len()];
        let r2 = match self {
            Gcm::A128(a) => a.decrypt(iv, aad, &input, &mut out),
            Gcm::A256(a) => a.decrypt(iv, aad, &input, &mut out),
        };
        assert_eq!(r, r2, "the two APIs disagree");
        match r {
            Ok(()) => {
                assert_eq!(buf, out);
                Ok(buf)
            }
            Err(e) => {
                assert_eq!(buf, ct, "a failed open must leave the ciphertext untouched");
                assert!(
                    out.iter().all(|&b| b == 0),
                    "failed decrypt must zero its output"
                );
                Err(e)
            }
        }
    }
}

// ---- specification vectors ------------------------------------------------------------------------

/// FIPS 197 appendix B (the worked example), C.1 (AES-128) and C.3 (AES-256). Cross-checked
/// against OpenSSL by `gen_aes_gcm.py`, which refuses to run if the library disagrees.
#[test]
fn fips197_blocks() {
    let mut b = hex_n::<16>("3243f6a8885a308d313198a2e0370734");
    Aes128::new(&hex_n("2b7e151628aed2a6abf7158809cf4f3c")).encrypt_block(&mut b);
    assert_eq!(b, hex_n::<16>("3925841d02dc09fbdc118597196a0b32"));
    let mut b = hex_n::<16>("00112233445566778899aabbccddeeff");
    Aes128::new(&hex_n("000102030405060708090a0b0c0d0e0f")).encrypt_block(&mut b);
    assert_eq!(b, hex_n::<16>("69c4e0d86a7b0430d8cdb78070b4c55a"));
    let mut b = hex_n::<16>("00112233445566778899aabbccddeeff");
    Aes256::new(&hex_n(
        "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
    ))
    .encrypt_block(&mut b);
    assert_eq!(b, hex_n::<16>("8ea2b7ca516745bfeafc49904b496089"));
    // Redacted.
    assert_eq!(format!("{:?}", Aes128::new(&[1; 16])), "Aes128(..)");
    assert_eq!(format!("{:?}", Aes256::new(&[1; 32])), "Aes256(..)");
    assert_eq!(format!("{:?}", Aes128Gcm::new(&[1; 16])), "Aes128Gcm(..)");
}

const P64: &str = "d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a72\
                   1c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b391aafd255";

/// McGrew–Viega, "The Galois/Counter Mode of Operation" (revised), test cases 1–4 (AES-128)
/// and 13–16 (AES-256): the 96-bit-IV cases. Same cross-check as above.
#[test]
fn gcm_specification_cases() {
    let k1 = "feffe9928665731c6d6a8f9467308308";
    let iv1 = "cafebabefacedbaddecaf888";
    let a20 = "feedfacedeadbeeffeedfacedeadbeefabaddad2";
    let p60 = &P64[..120];
    let k15 = format!("{k1}{k1}");
    let cases: [(&str, &str, &str, &str, &str, &str); 8] = [
        (
            "00000000000000000000000000000000",
            "000000000000000000000000",
            "",
            "",
            "",
            "58e2fccefa7e3061367f1d57a4e7455a",
        ),
        (
            "00000000000000000000000000000000",
            "000000000000000000000000",
            "",
            "00000000000000000000000000000000",
            "0388dace60b6a392f328c2b971b2fe78",
            "ab6e47d42cec13bdf53a67b21257bddf",
        ),
        (
            k1,
            iv1,
            "",
            P64,
            "42831ec2217774244b7221b784d0d49ce3aa212f2c02a4e035c17e2329aca12e\
          21d514b25466931c7d8f6a5aac84aa051ba30b396a0aac973d58e091473f5985",
            "4d5c2af327cd64a62cf35abd2ba6fab4",
        ),
        (
            k1,
            iv1,
            a20,
            p60,
            "42831ec2217774244b7221b784d0d49ce3aa212f2c02a4e035c17e2329aca12e\
          21d514b25466931c7d8f6a5aac84aa051ba30b396a0aac973d58e091",
            "5bc94fbc3221a5db94fae95ae7121a47",
        ),
        (
            "0000000000000000000000000000000000000000000000000000000000000000",
            "000000000000000000000000",
            "",
            "",
            "",
            "530f8afbc74536b9a963b4f1c4cb738b",
        ),
        (
            "0000000000000000000000000000000000000000000000000000000000000000",
            "000000000000000000000000",
            "",
            "00000000000000000000000000000000",
            "cea7403d4d606b6e074ec5d3baf39d18",
            "d0d1c8a799996bf0265b98b5d48ab919",
        ),
        (
            &k15,
            iv1,
            "",
            P64,
            "522dc1f099567d07f47f37a32a84427d643a8cdcbfe5c0c97598a2bd2555d1aa\
          8cb08e48590dbb3da7b08b1056828838c5f61e6393ba7a0abcc9f662898015ad",
            "b094dac5d93471bdec1a502270e3cc6c",
        ),
        (
            &k15,
            iv1,
            a20,
            p60,
            "522dc1f099567d07f47f37a32a84427d643a8cdcbfe5c0c97598a2bd2555d1aa\
          8cb08e48590dbb3da7b08b1056828838c5f61e6393ba7a0abcc9f662",
            "76fc6ece0f4e1768cddf8853bb2d551b",
        ),
    ];
    for (i, (k, iv, a, p, c, t)) in cases.iter().enumerate() {
        let g = Gcm::new(&hex(k));
        let iv: [u8; 12] = hex(iv).try_into().unwrap();
        let (ct, tag) = g.seal(&iv, &hex(a), &hex(p));
        assert_eq!(ct, hex(c), "case {i}");
        assert_eq!(tag.to_vec(), hex(t), "case {i}");
        assert_eq!(g.open(&iv, &hex(a), &ct, &tag).unwrap(), hex(p), "case {i}");
    }
}

// ---- the independent oracle ---------------------------------------------------------------------------

fn unhex(s: &str) -> Vec<u8> {
    if s == "-" { vec![] } else { hex(s) }
}

/// Checks every line of an oracle file; returns the number of GCM cases. Every 7th GCM case
/// is also tampered with (one bit of the tag, of the ciphertext, of the AAD, of the nonce).
fn check_oracle_file(path: &Path) -> usize {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{path:?}: {e}"));
    let (mut aes, mut gcm) = (0, 0);
    for line in text.lines() {
        let f: Vec<&str> = line.split(' ').collect();
        match f[0] {
            "aes" => {
                let k = unhex(f[1]);
                let mut b: [u8; 16] = unhex(f[2]).try_into().unwrap();
                match k.len() {
                    16 => Aes128::new(&k.try_into().unwrap()).encrypt_block(&mut b),
                    _ => Aes256::new(&k.try_into().unwrap()).encrypt_block(&mut b),
                }
                assert_eq!(b.to_vec(), unhex(f[3]), "{line}");
                aes += 1;
            }
            "gcm" => {
                let g = Gcm::new(&unhex(f[1]));
                let iv: [u8; 12] = unhex(f[2]).try_into().unwrap();
                let (a, p, c) = (unhex(f[3]), unhex(f[4]), unhex(f[5]));
                let t: [u8; 16] = unhex(f[6]).try_into().unwrap();
                let (ct, tag) = g.seal(&iv, &a, &p);
                assert_eq!(
                    (&ct, &tag),
                    (&c, &t),
                    "seal: {}",
                    &line[..line.len().min(120)]
                );
                assert_eq!(g.open(&iv, &a, &c, &t).unwrap(), p);
                if gcm % 7 == 0 {
                    let bit = gcm % 128;
                    let mut t2 = t;
                    t2[bit / 8] ^= 1 << (bit % 8);
                    assert_eq!(g.open(&iv, &a, &c, &t2), Err(Error::AuthenticationFailed));
                    if !c.is_empty() {
                        let mut c2 = c.clone();
                        c2[gcm % c.len()] ^= 0x40;
                        assert_eq!(g.open(&iv, &a, &c2, &t), Err(Error::AuthenticationFailed));
                    }
                    if !a.is_empty() {
                        let mut a2 = a.clone();
                        a2[gcm % a.len()] ^= 0x02;
                        assert_eq!(g.open(&iv, &a2, &c, &t), Err(Error::AuthenticationFailed));
                    }
                    let mut iv2 = iv;
                    iv2[gcm % 12] ^= 0x10;
                    assert_eq!(g.open(&iv2, &a, &c, &t), Err(Error::AuthenticationFailed));
                }
                gcm += 1;
            }
            k => panic!("unknown record {k}"),
        }
    }
    eprintln!("{path:?}: {aes} AES blocks, {gcm} GCM cases");
    assert!(aes > 0 && gcm > 0);
    gcm
}

#[test]
fn oracle_vectors() {
    let n = check_oracle_file(&vectors("oracle/aes_gcm.txt"));
    assert!(n >= 850, "{n}");
}

/// Regenerates vectors live from the host's OpenSSL with another seed and three times the
/// cases (skipped with a message if python3 or libcrypto is missing).
#[test]
#[ignore]
fn oracle_live() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/oracle/gen_aes_gcm.py");
    let out = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/aes_gcm_live.txt");
    let python = ["/opt/homebrew/bin/python3", "python3"]
        .into_iter()
        .find(|p| Command::new(p).arg("-V").output().is_ok());
    let Some(python) = python else {
        eprintln!("SKIPPED: no python3");
        return;
    };
    let st = Command::new(python)
        .arg("-I")
        .arg(&script)
        .arg(&out)
        .arg("97531")
        .arg("3.0")
        .status()
        .unwrap();
    if !st.success() {
        eprintln!("SKIPPED: the generator failed (no libcrypto?)");
        return;
    }
    check_oracle_file(&out);
}

// ---- Wycheproof (dropped in when fetched) -----------------------------------------------------

/// `wycheproof/aes_gcm_test.json` (testvectors_v1). Checked: groups with a 96-bit IV, a
/// 128-bit tag and a 128- or 256-bit key. Not expressible with this API (so skipped, and
/// counted): other IV lengths (the nonce is a `[u8; 12]`), AES-192, truncated tags. Returns
/// `(valid, invalid, skipped)`.
fn run_wycheproof(cases: &[(Json, Json)]) -> (usize, usize, usize) {
    let (mut valid, mut invalid, mut skipped) = (0, 0, 0);
    for (g, t) in cases {
        let id = t.at("tcId").num();
        let (iv_bits, key_bits, tag_bits) = (
            g.at("ivSize").num(),
            g.at("keySize").num(),
            g.at("tagSize").num(),
        );
        if iv_bits != 96 || tag_bits != 128 || !(key_bits == 128 || key_bits == 256) {
            assert!(
                iv_bits != 96 || tag_bits != 128 || key_bits == 192,
                "tc {id}"
            );
            skipped += 1;
            continue;
        }
        let gcm = Gcm::new(&t.at("key").hex());
        let (iv, aad, msg, ct) = (
            t.at("iv").hex(),
            t.at("aad").hex(),
            t.at("msg").hex(),
            t.at("ct").hex(),
        );
        // An IV or tag of another length in a 96/128 group can only be invalid: the API
        // cannot even express it.
        let (Ok(iv), Ok(tag)) = (
            <[u8; 12]>::try_from(&iv[..]),
            <[u8; 16]>::try_from(&t.at("tag").hex()[..]),
        ) else {
            assert_eq!(t.at("result").str(), "invalid", "tc {id}");
            invalid += 1;
            continue;
        };
        let opened = gcm.open(&iv, &aad, &ct, &tag);
        match t.at("result").str() {
            "valid" => {
                assert_eq!(opened.as_deref(), Ok(&msg[..]), "tc {id}");
                assert_eq!(gcm.seal(&iv, &aad, &msg), (ct.clone(), tag), "tc {id}");
                valid += 1;
            }
            "invalid" => {
                assert!(opened.is_err(), "tc {id} {}", t.at("comment").str());
                invalid += 1;
            }
            r => panic!("tc {id}: result {r}: decide a policy and pin it here"),
        }
    }
    (valid, invalid, skipped)
}

#[test]
fn wycheproof_aes_gcm() {
    let cases = wycheproof("aes_gcm_test.json");
    let (valid, invalid, skipped) = run_wycheproof(&cases);
    common::pin_wycheproof("aes_gcm_test.json", [valid, invalid, 0, skipped]);
    eprintln!(
        "wycheproof aes_gcm: {} cases: {valid} valid, {invalid} invalid, {skipped} skipped \
         (IV != 96 bits, AES-192 or short tags)",
        cases.len()
    );
    assert!(valid > 0 && invalid > 0);
}

/// The runner itself, on a small file in the testvectors_v1 shape (GCM specification case 4,
/// a forged tag, and groups the API cannot express), so it is known to work before the real
/// file arrives.
#[test]
fn wycheproof_runner_on_a_synthetic_file() {
    let case4 = |id: u32, tag: &str, result: &str| {
        format!(
            r#"{{"tcId": {id}, "comment": "", "flags": [], "key": "feffe9928665731c6d6a8f9467308308",
            "iv": "cafebabefacedbaddecaf888", "aad": "feedfacedeadbeeffeedfacedeadbeefabaddad2",
            "msg": "{}", "ct": "42831ec2217774244b7221b784d0d49ce3aa212f2c02a4e035c17e2329aca12e21d514b25466931c7d8f6a5aac84aa051ba30b396a0aac973d58e091",
            "tag": "{tag}", "result": "{result}"}}"#,
            &P64[..120]
        )
    };
    let text = format!(
        r#"{{"numberOfTests": 5, "testGroups": [
        {{"ivSize": 96, "keySize": 128, "tagSize": 128, "type": "AeadTest", "tests": [{}, {}, {}]}},
        {{"ivSize": 64, "keySize": 128, "tagSize": 128, "type": "AeadTest", "tests": [{}]}},
        {{"ivSize": 96, "keySize": 192, "tagSize": 128, "type": "AeadTest", "tests": [{}]}}]}}"#,
        case4(1, "5bc94fbc3221a5db94fae95ae7121a47", "valid"),
        case4(2, "5bc94fbc3221a5db94fae95ae7121a46", "invalid"),
        case4(3, "5bc94fbc3221a5db94fae95ae7121a", "invalid"),
        case4(4, "00", "valid"),
        case4(5, "00", "valid"),
    );
    let root = Json::parse(&text);
    let mut cases = Vec::new();
    for g in root.at("testGroups").arr() {
        for t in g.at("tests").arr() {
            cases.push((g.clone(), t.clone()));
        }
    }
    assert_eq!(run_wycheproof(&cases), (1, 2, 2));
}

// ---- tampering, lengths, buffers --------------------------------------------------------------------

#[test]
fn every_tag_bit_and_every_byte_matters() {
    let mut rng = Rng(38_000);
    for klen in [16, 32] {
        let g = Gcm::new(&rng.vec(klen));
        let iv: [u8; 12] = rng.bytes();
        let aad = rng.vec(37);
        let pt = rng.vec(83);
        let (ct, tag) = g.seal(&iv, &aad, &pt);
        assert_ne!(ct, pt);
        for bit in 0..128 {
            let mut t = tag;
            t[bit / 8] ^= 1 << (bit % 8);
            assert_eq!(g.open(&iv, &aad, &ct, &t), Err(Error::AuthenticationFailed));
        }
        for i in 0..ct.len() {
            for flip in [0x01u8, 0x80] {
                let mut c = ct.clone();
                c[i] ^= flip;
                assert_eq!(
                    g.open(&iv, &aad, &c, &tag),
                    Err(Error::AuthenticationFailed)
                );
            }
        }
        for i in 0..aad.len() {
            let mut a = aad.clone();
            a[i] ^= 0x20;
            assert_eq!(g.open(&iv, &a, &ct, &tag), Err(Error::AuthenticationFailed));
        }
        for i in 0..12 {
            let mut n = iv;
            n[i] ^= 0x04;
            assert_eq!(
                g.open(&n, &aad, &ct, &tag),
                Err(Error::AuthenticationFailed)
            );
        }
        // Lengths are authenticated: truncation, extension, and moving the AAD/ciphertext
        // boundary (same concatenation) all fail.
        assert!(g.open(&iv, &aad, &ct[..ct.len() - 1], &tag).is_err());
        let mut longer = ct.clone();
        longer.push(0);
        assert!(g.open(&iv, &aad, &longer, &tag).is_err());
        assert!(g.open(&iv, &aad[..aad.len() - 1], &ct, &tag).is_err());
        let mut moved = aad.clone();
        moved.push(ct[0]);
        assert!(g.open(&iv, &moved, &ct[1..], &tag).is_err());
        // The other key size with a key sharing the prefix.
        assert!(g.open(&iv, &aad, &ct, &tag).is_ok());
    }
    // AES-128 and AES-256 under related keys disagree.
    let k = [9u8; 32];
    let a = Gcm::new(&k[..16]).seal(&[0; 12], b"", b"x");
    let b = Gcm::new(&k).seal(&[0; 12], b"", b"x");
    assert_ne!(a, b);
}

#[test]
fn empty_inputs_and_zero_tag() {
    let g = Gcm::new(&[3; 16]);
    let (ct, tag) = g.seal(&[1; 12], b"", b"");
    assert!(ct.is_empty());
    assert_eq!(g.open(&[1; 12], b"", b"", &tag).unwrap(), b"");
    assert!(g.open(&[1; 12], b"", b"", &[0; 16]).is_err());
    // GMAC (only AAD) is authenticated too.
    let (_, t) = g.seal(&[1; 12], b"header", b"");
    assert!(g.open(&[1; 12], b"headeR", b"", &t).is_err());
}

#[test]
fn bad_lengths_are_rejected_without_work() {
    let g = Aes128Gcm::new(&[1; 16]);
    let mut out = [0u8; 4];
    assert_eq!(
        g.encrypt(&[0; 12], b"", b"abcd", &mut out),
        Err(Error::InvalidLength)
    );
    assert_eq!(
        g.decrypt(&[0; 12], b"", &[0u8; 15], &mut []),
        Err(Error::InvalidLength),
        "input shorter than a tag"
    );
    let mut o = [7u8; 3];
    assert_eq!(
        g.decrypt(&[0; 12], b"", &[0u8; 20], &mut o),
        Err(Error::InvalidLength)
    );
    assert_eq!(o, [7; 3], "a length error touches nothing");
    assert_eq!(aes_gcm::MAX_PLAINTEXT_LEN, (1 << 36) - 32);
    assert_eq!(Aes128Gcm::KEY_LEN, 16);
    assert_eq!(Aes256Gcm::KEY_LEN, 32);
    assert_eq!((aes_gcm::NONCE_LEN, aes_gcm::TAG_LEN), (12, 16));
}

/// Encryption is counter mode: every block position of a long message gets its own keystream
/// (no batch of four repeats), and splitting nothing changes nothing.
#[test]
fn keystream_blocks_are_distinct() {
    let g = Gcm::new(&[0x11; 32]);
    let (ct, _) = g.seal(&[2; 12], b"", &vec![0u8; 16 * 300]);
    let mut seen = std::collections::HashSet::new();
    for b in ct.chunks(16) {
        assert!(seen.insert(b.to_vec()), "keystream block repeats");
    }
}

// ---- sealing / opening keys (TLS 1.3 record nonces) -------------------------------------------------

const IV: [u8; 12] = [9, 8, 7, 6, 5, 4, 3, 2, 1, 0, 0xaa, 0x55];

#[test]
fn sealing_key_uses_tls13_nonces() {
    let key = [0x42u8; 16];
    let mut s = SealingKey::new(Aes128Gcm::new(&key), &IV);
    let raw = Aes128Gcm::new(&key);
    for n in 0u64..4 {
        let mut a = b"record".to_vec();
        let ta = s.seal_in_place(b"hdr", &mut a).unwrap();
        let mut nonce = IV;
        for (b, x) in nonce[4..].iter_mut().zip(n.to_be_bytes()) {
            *b ^= x;
        }
        let mut b = b"record".to_vec();
        let tb = raw
            .encrypt_in_place_detached(&nonce, b"hdr", &mut b)
            .unwrap();
        assert_eq!((a, ta), (b, tb));
    }
}

#[test]
fn opening_key_in_order_and_dead_after_failure() {
    let key = [0x24u8; 32];
    let mut s = SealingKey::new(Aes256Gcm::new(&key), &IV);
    let mut o = OpeningKey::new(Aes256Gcm::new(&key), &IV);
    let mut rng = Rng(5);
    let mut recs = Vec::new();
    for _ in 0..6 {
        let n = rng.below(200) as usize;
        let pt = rng.vec(n);
        let mut c = pt.clone();
        let t = s.seal_in_place(b"aad", &mut c).unwrap().into_bytes();
        recs.push((pt, c, t));
    }
    for (pt, c, t) in &recs[..3] {
        let mut b = c.clone();
        o.open_in_place(b"aad", &mut b, t).unwrap();
        assert_eq!(&b, pt);
    }
    // Record 4 presented as record 3 (out of order): fails, and the key is dead.
    let (_, c4, t4) = &recs[4];
    let mut b = c4.clone();
    assert_eq!(
        o.open_in_place(b"aad", &mut b, t4),
        Err(Error::AuthenticationFailed)
    );
    assert_eq!(&b, c4);
    let (_, c3, t3) = &recs[3];
    let mut b = c3.clone();
    assert_eq!(
        o.open_in_place(b"aad", &mut b, t3),
        Err(Error::NonceExhausted)
    );
    assert_eq!(o.sequence(), 3);
}

#[test]
fn sequence_exhaustion() {
    let mut s = SealingKey::new_at(Aes128Gcm::new(&[1; 16]), &IV, u64::MAX - 1);
    assert!(s.seal_in_place(b"", &mut [0u8; 4]).is_ok());
    assert_eq!(
        s.seal_in_place(b"", &mut [0u8; 4]).unwrap_err(),
        Error::NonceExhausted
    );
}

// ---- erasure ---------------------------------------------------------------------------------------------

fn bytes_after_drop<T>(v: T) -> Vec<u8> {
    let mut slot = MaybeUninit::new(v);
    let p = slot.as_mut_ptr();
    // SAFETY: `slot` holds an initialized `T`, dropped exactly once here and never used as a
    // `T` again (MaybeUninit does not drop its contents).
    unsafe { core::ptr::drop_in_place(p) };
    let n = core::mem::size_of::<T>();
    let base = p as *const u8;
    // SAFETY: the storage is still owned by `slot` and `n` bytes long; every field of these
    // types is a plain integer, so the bytes are initialized. Volatile reads keep the compiler
    // from reasoning about the memory of a dropped value.
    (0..n)
        .map(|i| unsafe { core::ptr::read_volatile(base.add(i)) })
        .collect()
}

/// Round keys, `H` and its derived values are gone after drop; only the round count (a small
/// public integer, which also says the key was set) may remain.
#[test]
fn keys_are_erased_on_drop() {
    let nonzero = |m: &[u8]| m.iter().filter(|&&b| b != 0).count();
    assert!(nonzero(&bytes_after_drop(Aes128::new(&[0x5a; 16]))) <= 1);
    assert!(nonzero(&bytes_after_drop(Aes256::new(&[0x5a; 32]))) <= 1);
    assert!(nonzero(&bytes_after_drop(Aes128Gcm::new(&[0x5a; 16]))) <= 1);
    assert!(nonzero(&bytes_after_drop(Aes256Gcm::new(&[0x5a; 32]))) <= 1);
    // And the test sees real memory: before drop it is full of key material.
    let k = Aes128Gcm::new(&[0x5a; 16]);
    let p = &k as *const Aes128Gcm as *const u8;
    // SAFETY: `k` is alive; reading its bytes (plain integers) is sound.
    let live = (0..size_of::<Aes128Gcm>())
        .filter(|&i| unsafe { *p.add(i) } != 0)
        .count();
    assert!(live > 100);
}

/// The in-place keying API: an unkeyed AEAD refuses everything (it never runs with its
/// all-zero placeholder), `set_key` gives exactly `new`'s cipher (round keys and `H`
/// recomputed on every call), and the sequence keys can be keyed in place without touching
/// their counters.
macro_rules! in_place_case {
    ($t:ty, $klen:literal) => {{
        let k1 = [0x11u8; $klen];
        let k2 = [0x22u8; $klen];
        let n = [3u8; 12];
        let u = <$t>::unkeyed();
        assert!(!u.is_keyed());
        let mut buf = [9u8; 40];
        assert_eq!(
            u.encrypt_in_place_detached(&n, b"a", &mut buf).unwrap_err(),
            Error::NoKey
        );
        assert_eq!(buf, [9u8; 40], "nothing encrypted");
        assert_eq!(
            u.decrypt_in_place_detached(&n, b"a", &mut buf, &[0; 16]),
            Err(Error::NoKey)
        );
        let mut out = [1u8; 56];
        assert_eq!(u.encrypt(&n, b"", &buf, &mut out), Err(Error::NoKey));
        assert_eq!(
            out, [0u8; 56],
            "encrypt output zero-filled on failure, no plaintext"
        );
        let mut back = [1u8; 40];
        assert_eq!(u.decrypt(&n, b"", &out, &mut back), Err(Error::NoKey));
        assert_eq!(back, [0u8; 40], "decrypt output zero-filled on failure");
        // Keyed in place, re-keyed: the same cipher as `new(k2)`.
        let mut a = <$t>::unkeyed();
        a.set_key(&k1);
        a.set_key(&k2);
        assert!(a.is_keyed());
        let b = <$t>::new(&k2);
        for len in [0usize, 1, 16, 17, 100] {
            let mut x = vec![0x5au8; len];
            let mut y = x.clone();
            let tx = a.encrypt_in_place_detached(&n, b"aad", &mut x).unwrap();
            let ty = b.encrypt_in_place_detached(&n, b"aad", &mut y).unwrap();
            assert_eq!(x, y);
            assert!(tx == ty, "tags differ: H not recomputed?");
        }
        // And differs from k1's.
        let c = <$t>::new(&k1);
        let mut x = [0u8; 16];
        let mut y = [0u8; 16];
        let tx = a.encrypt_in_place_detached(&n, b"", &mut x).unwrap();
        let ty = c.encrypt_in_place_detached(&n, b"", &mut y).unwrap();
        assert!(x != y && tx != ty);
        // Sequence keys keyed in place: an unkeyed one uses no nonce and is not killed.
        let iv = [5u8; 12];
        let mut s = Box::new(SealingKey::new(<$t>::unkeyed(), &iv));
        let mut buf = [7u8; 30];
        assert_eq!(s.seal_in_place(b"h", &mut buf).unwrap_err(), Error::NoKey);
        assert_eq!(s.sequence(), 0);
        assert!(!s.is_keyed());
        s.set_key(&k2).unwrap();
        assert!(s.is_keyed());
        // Keyed once: a second key is refused and changes nothing.
        assert_eq!(s.set_key(&k1), Err(Error::AlreadyKeyed));
        let mut o = Box::new(OpeningKey::new(<$t>::unkeyed(), &iv));
        assert_eq!(o.open_in_place(b"h", &mut buf, &[0; 16]), Err(Error::NoKey));
        o.set_key(&k2).unwrap();
        assert_eq!(o.set_key(&k1), Err(Error::AlreadyKeyed));
        // A sequence key made with a keyed AEAD cannot be re-keyed either.
        let mut keyed = SealingKey::new(<$t>::new(&k1), &iv);
        assert_eq!(keyed.set_key(&k2), Err(Error::AlreadyKeyed));
        let mut r = SealingKey::new(<$t>::new(&k2), &iv);
        for i in 0..3u8 {
            let mut p1 = [i; 30];
            let mut p2 = [i; 30];
            let t1 = s.seal_in_place(b"h", &mut p1).unwrap();
            let t2 = r.seal_in_place(b"h", &mut p2).unwrap();
            assert!(p1 == p2 && t1 == t2);
            let tb: [u8; 16] = t1.as_bytes().try_into().unwrap();
            o.open_in_place(b"h", &mut p1, &tb).unwrap();
            assert_eq!(p1, [i; 30]);
        }
        assert_eq!(s.sequence(), 3);
    }};
}

#[test]
fn keyed_in_place_and_unkeyed_refusals() {
    use vibe_crypto::aead::ChaCha20Poly1305;
    in_place_case!(Aes128Gcm, 16);
    in_place_case!(Aes256Gcm, 32);
    in_place_case!(ChaCha20Poly1305, 32);
}

/// The security review's proof of concept: `encrypt` on an unkeyed AEAD used to return
/// `NoKey` with the plaintext already copied into `out`. Every error of `encrypt` (no key, a
/// wrong output length, a too-long input) leaves `out` all zero.
#[test]
fn encrypt_errors_leave_no_plaintext_in_out() {
    use vibe_crypto::aead::ChaCha20Poly1305;
    let pt = *b"attack at dawn, 0123456789abcdef";
    let n = [0u8; 12];
    macro_rules! case {
        ($e:expr) => {{
            let mut out = [0xa5u8; 48];
            assert_eq!($e.encrypt(&n, b"", &pt, &mut out), Err(Error::NoKey));
            assert_eq!(out, [0u8; 48]);
            let mut short = [0xa5u8; 47];
            assert_eq!(
                $e.encrypt(&n, b"", &pt, &mut short),
                Err(Error::InvalidLength)
            );
            assert_eq!(short, [0u8; 47]);
        }};
    }
    case!(Aes128Gcm::unkeyed());
    case!(Aes256Gcm::unkeyed());
    case!(ChaCha20Poly1305::unkeyed());
    // Keyed, with a wrong output length: also zero-filled.
    let mut long = [0xa5u8; 49];
    assert_eq!(
        Aes128Gcm::new(&[1; 16]).encrypt(&n, b"", &pt, &mut long),
        Err(Error::InvalidLength)
    );
    assert_eq!(long, [0u8; 49]);
}

// ---- ARMv8 AES / PMULL paths (compiled and run only for aarch64 with NEON) ---------------------------

/// The vectors above through the hardware paths, and the hardware against the software on
/// random messages. The CPU is checked with the host OS's own feature detection.
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
mod arm {
    use super::*;

    fn paths() -> Vec<(&'static str, Features)> {
        assert!(std::arch::is_aarch64_feature_detected!("neon"));
        assert!(std::arch::is_aarch64_feature_detected!("aes"));
        // SAFETY: the host OS feature detection above establishes AES and NEON.
        let mut v = vec![("aes", unsafe { Features::arm_aes() })];
        if std::arch::is_aarch64_feature_detected!("pmull") {
            // SAFETY: AES and NEON as above, and PMULL was just detected.
            v.push(("aes+pmull", unsafe { Features::arm_aes_pmull() }));
        }
        v
    }

    fn on_each_path(run: fn()) {
        for (name, f) in paths() {
            FEATURES.with(|c| c.set(f));
            eprintln!("path {name}");
            run();
        }
        FEATURES.with(|c| c.set(Features::SOFTWARE));
    }

    #[test]
    fn specification_oracle_and_wycheproof_vectors() {
        on_each_path(gcm_specification_cases);
        on_each_path(oracle_vectors);
        on_each_path(wycheproof_aes_gcm);
        on_each_path(every_tag_bit_and_every_byte_matters);
        on_each_path(empty_inputs_and_zero_tag);
        on_each_path(keystream_blocks_are_distinct);
    }

    #[test]
    fn hardware_matches_software_on_random_messages() {
        let mut rng = Rng(77_000);
        for (name, f) in paths() {
            for klen in [16, 32] {
                for n in (0..200).chain([255, 256, 257, 1000, 4097]) {
                    let key = rng.vec(klen);
                    let iv: [u8; 12] = rng.bytes();
                    let aad = rng.vec(n % 41);
                    let pt = rng.vec(n);
                    FEATURES.with(|c| c.set(Features::SOFTWARE));
                    let want = Gcm::new(&key).seal(&iv, &aad, &pt);
                    FEATURES.with(|c| c.set(f));
                    let g = Gcm::new(&key);
                    assert_eq!(g.seal(&iv, &aad, &pt), want, "{name} key {klen} len {n}");
                    assert_eq!(g.open(&iv, &aad, &want.0, &want.1).unwrap(), pt);
                }
            }
        }
        FEATURES.with(|c| c.set(Features::SOFTWARE));
    }

    /// Re-keying with `set_key` goes back to the software layout, and a hardware key can be
    /// re-keyed in place.
    #[test]
    fn rekeying_switches_layout() {
        let (iv, key) = ([7u8; 12], [9u8; 16]);
        let want = Gcm::new(&key).seal(&iv, b"a", b"hello");
        for (_, f) in paths() {
            let mut g = Aes128Gcm::unkeyed();
            g.set_key_with_features(&[1; 16], f);
            g.set_key_with_features(&key, f);
            let mut buf = *b"hello";
            let tag = g.encrypt_in_place_detached(&iv, b"a", &mut buf).unwrap();
            assert_eq!((buf.to_vec(), tag.into_bytes()), want);
            g.set_key(&key);
            let mut buf = *b"hello";
            let tag = g.encrypt_in_place_detached(&iv, b"a", &mut buf).unwrap();
            assert_eq!((buf.to_vec(), tag.into_bytes()), want);
        }
    }
}
