//! Differential test against an independent oracle: `tests/oracle/gen.py`, a slow Python
//! reference written from the RFCs by the security reviewer (not by this library's author).
//! The committed vectors are `tests/vectors/oracle/vectors.txt` (seed 1234, scale 0.4); to
//! check more, generate another set and point `ORACLE_VECTORS` at it:
//!
//! ```sh
//! python3 -I libs/crypto/tests/oracle/gen.py /tmp/v.txt 99 2.0
//! ORACLE_VECTORS=/tmp/v.txt cargo test -p vibe-crypto --release --test oracle
//! ```
use vibe_crypto::aead::{ChaCha20Poly1305, ChaCha20Poly1305OpenSsh};
use vibe_crypto::cipher::{ChaCha20, ChaCha20Legacy};
use vibe_crypto::ed25519::{Signature, SigningKey, VerifyingKey};
use vibe_crypto::hash::{Hash, Sha256, Sha384, Sha512};
use vibe_crypto::kdf::hkdf::Hkdf;
use vibe_crypto::mac::hmac::Hmac;
use vibe_crypto::mac::poly1305::Poly1305;
use vibe_crypto::x25519;

fn unhex(s: &str) -> Vec<u8> {
    if s == "-" {
        return vec![];
    }
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
        .collect()
}
fn a32(v: &[u8]) -> [u8; 32] {
    v.try_into().unwrap()
}

#[test]
fn oracle() {
    let path = std::env::var("ORACLE_VECTORS").unwrap_or_else(|_| {
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/vectors/oracle/vectors.txt"
        )
        .into()
    });
    let text = std::fs::read_to_string(&path).unwrap();
    let mut n = 0;
    for line in text.lines() {
        let mut it = line.split(' ');
        let kind = it.next().unwrap();
        let f: Vec<Vec<u8>> = it.map(unhex).collect();
        n += 1;
        match kind {
            "ed_sign" => {
                let k = SigningKey::from_seed(&a32(&f[0]));
                assert_eq!(k.verifying_key().as_bytes(), &a32(&f[2])[..], "pk {line}");
                let sig = k.sign(&f[1]);
                assert_eq!(&sig.to_bytes()[..], &f[3][..], "sig {line}");
                k.verifying_key().verify_vartime(&f[1], &sig).unwrap();
            }
            "ed_verify" => {
                let want = f[3][0];
                let sig = Signature::from_bytes(&f[2].clone().try_into().unwrap());
                let got = match VerifyingKey::from_bytes(&a32(&f[0])) {
                    Err(_) => 2,
                    Ok(vk) => vk.verify_vartime(&f[1], &sig).is_ok() as u8,
                };
                assert_eq!(got, want, "verify {line}");
            }
            "ed_key" => {
                let ok = VerifyingKey::from_bytes(&a32(&f[0])).is_ok();
                assert_eq!(ok, f[1][0] == 1, "key {line}");
            }
            "x25519" => {
                assert_eq!(
                    &x25519::x25519_unchecked(&a32(&f[0]), &a32(&f[1]))[..],
                    &f[2][..],
                    "x {line}"
                );
                let sk = x25519::SecretKey::from_bytes(&a32(&f[0]));
                let r = sk.diffie_hellman(&x25519::PublicKey(a32(&f[1])));
                assert_eq!(r.is_err(), f[2].iter().all(|&b| b == 0));
            }
            "x25519_iter1000" => {
                let mut k = x25519::BASEPOINT;
                let mut u = x25519::BASEPOINT;
                for _ in 0..1000 {
                    let r = x25519::x25519_unchecked(&k, &u);
                    u = k;
                    k = r;
                }
                assert_eq!(&k[..], &f[0][..]);
            }
            "aead" => {
                let a = ChaCha20Poly1305::new(&a32(&f[0]));
                let nonce: [u8; 12] = f[1].clone().try_into().unwrap();
                let mut out = vec![0u8; f[3].len() + 16];
                a.encrypt(&nonce, &f[2], &f[3], &mut out).unwrap();
                assert_eq!(out, f[4], "aead {line}");
                let mut pt = vec![0u8; f[3].len()];
                a.decrypt(&nonce, &f[2], &f[4], &mut pt).unwrap();
                assert_eq!(pt, f[3]);
            }
            "chacha_ietf" => {
                let ctr = u32::from_le_bytes(f[2].clone().try_into().unwrap());
                let len = u32::from_le_bytes(f[3].clone().try_into().unwrap()) as usize;
                let mut c = ChaCha20::new(&a32(&f[0]), &f[1].clone().try_into().unwrap(), ctr);
                let mut buf = vec![0u8; len];
                // in two pieces, to exercise streaming
                let cut = len / 3;
                c.apply_keystream(&mut buf[..cut]).unwrap();
                c.apply_keystream(&mut buf[cut..]).unwrap();
                assert_eq!(buf, f[4], "ietf {line}");
            }
            "chacha_legacy" => {
                let ctr = u64::from_le_bytes(f[2].clone().try_into().unwrap());
                let len = u32::from_le_bytes(f[3].clone().try_into().unwrap()) as usize;
                let mut c =
                    ChaCha20Legacy::new(&a32(&f[0]), &f[1].clone().try_into().unwrap(), ctr);
                let mut buf = vec![0u8; len];
                let cut = len / 3;
                c.apply_keystream(&mut buf[..cut]).unwrap();
                c.apply_keystream(&mut buf[cut..]).unwrap();
                assert_eq!(buf, f[4], "legacy {line}");
            }
            "poly1305" => {
                assert_eq!(
                    Poly1305::mac(&a32(&f[0]), &f[1]).as_bytes(),
                    &f[2][..],
                    "poly {line}"
                );
            }
            "openssh_chachapoly" => {
                let c = ChaCha20Poly1305OpenSsh::new(&f[0].clone().try_into().unwrap());
                let seq = u32::from_be_bytes(f[1].clone().try_into().unwrap());
                let mut p = f[2].clone();
                let tag = c.seal_in_place(seq, &mut p).unwrap();
                let (want, want_tag) = f[3].split_at(f[3].len() - 16);
                assert_eq!(&p[..], want, "openssh {line}");
                assert_eq!(tag.as_bytes(), want_tag, "openssh tag {line}");
                let len = c.decrypt_length(seq, &p[..4].try_into().unwrap()).unwrap();
                assert_eq!(len as usize, f[2].len() - 4);
                c.open_in_place(seq, &mut p, &want_tag.try_into().unwrap())
                    .unwrap();
                assert_eq!(p, f[2]);
            }
            "sha" => {
                assert_eq!(&Sha256::digest(&f[0])[..], &f[1][..]);
                assert_eq!(&Sha384::digest(&f[0])[..], &f[2][..]);
                assert_eq!(&Sha512::digest(&f[0])[..], &f[3][..]);
            }
            "hmac" => {
                assert_eq!(Hmac::<Sha256>::mac(&f[0], &f[1]).as_bytes(), &f[2][..]);
                assert_eq!(Hmac::<Sha384>::mac(&f[0], &f[1]).as_bytes(), &f[3][..]);
                assert_eq!(Hmac::<Sha512>::mac(&f[0], &f[1]).as_bytes(), &f[4][..]);
            }
            "hkdf" => {
                let h = std::str::from_utf8(&f[0]).unwrap();
                let len = u32::from_le_bytes(f[4].clone().try_into().unwrap()) as usize;
                let mut okm = vec![0u8; len];
                match h {
                    "sha256" => Hkdf::<Sha256>::extract(&f[1], &f[2]).expand(&f[3], &mut okm),
                    "sha384" => Hkdf::<Sha384>::extract(&f[1], &f[2]).expand(&f[3], &mut okm),
                    _ => Hkdf::<Sha512>::extract(&f[1], &f[2]).expand(&f[3], &mut okm),
                }
                .unwrap();
                assert_eq!(okm, f[5], "hkdf {line}");
            }
            k => panic!("unknown {k}"),
        }
    }
    eprintln!("{n} oracle vectors ok");
    assert!(n > 1000, "only {n} vectors read from {path}");
}
