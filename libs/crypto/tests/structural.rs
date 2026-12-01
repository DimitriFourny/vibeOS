//! Negative and structural tests: tampering in every byte, wrong lengths, streaming split at
//! every position against one-shot, counter edges, zeroization actually happening, the
//! constant-time helpers' truth tables, and the CSPRNG's construction.

mod common;

use std::mem::MaybeUninit;

use common::{Rng, hex_n};
use vibe_crypto::Error;
use vibe_crypto::aead::ChaCha20Poly1305;
use vibe_crypto::cipher::{ChaCha20, ChaCha20Legacy};
use vibe_crypto::ct::{self, Choice, CtSelect};
use vibe_crypto::ed25519::{Signature, SigningKey, VerifyingKey};
use vibe_crypto::hash::{Hash, Sha256, Sha384, Sha512};
use vibe_crypto::kdf::HkdfSha256;
use vibe_crypto::mac::{HmacSha256, HmacSha512, Poly1305};
use vibe_crypto::rand::Csprng;
use vibe_crypto::x25519::{self, PublicKey, SecretKey};
use vibe_crypto::zeroize::{Zeroize, Zeroizing};

// ---- AEAD tampering and lengths ---------------------------------------------------------------

#[test]
fn aead_rejects_every_single_byte_change() {
    let mut rng = Rng(8439);
    let key: [u8; 32] = rng.bytes();
    let nonce: [u8; 12] = rng.bytes();
    let aad = rng.vec(23);
    let pt = rng.vec(77);
    let aead = ChaCha20Poly1305::new(&key);
    let mut ct = pt.clone();
    let tag = aead
        .encrypt_in_place_detached(&nonce, &aad, &mut ct)
        .unwrap()
        .into_bytes();
    for flip in [0x01u8, 0x80, 0xff] {
        for i in 0..ct.len() {
            let mut c = ct.clone();
            c[i] ^= flip;
            let before = c.clone();
            assert_eq!(
                aead.decrypt_in_place_detached(&nonce, &aad, &mut c, &tag),
                Err(Error::AuthenticationFailed)
            );
            assert_eq!(c, before, "no plaintext released");
        }
        for i in 0..16 {
            let mut t = tag;
            t[i] ^= flip;
            let mut c = ct.clone();
            assert!(
                aead.decrypt_in_place_detached(&nonce, &aad, &mut c, &t)
                    .is_err()
            );
            assert_eq!(c, ct);
        }
        for i in 0..aad.len() {
            let mut a = aad.clone();
            a[i] ^= flip;
            let mut c = ct.clone();
            assert!(
                aead.decrypt_in_place_detached(&nonce, &a, &mut c, &tag)
                    .is_err()
            );
        }
        for i in 0..12 {
            let mut n = nonce;
            n[i] ^= flip;
            let mut c = ct.clone();
            assert!(
                aead.decrypt_in_place_detached(&n, &aad, &mut c, &tag)
                    .is_err()
            );
        }
        for i in 0..32 {
            let mut k = key;
            k[i] ^= flip;
            let mut c = ct.clone();
            assert!(
                ChaCha20Poly1305::new(&k)
                    .decrypt_in_place_detached(&nonce, &aad, &mut c, &tag)
                    .is_err()
            );
        }
    }
    // Truncation, extension, and moving bytes between AAD and ciphertext all fail.
    let mut c = ct[..ct.len() - 1].to_vec();
    assert!(
        aead.decrypt_in_place_detached(&nonce, &aad, &mut c, &tag)
            .is_err()
    );
    let mut c = ct.clone();
    c.push(0);
    assert!(
        aead.decrypt_in_place_detached(&nonce, &aad, &mut c, &tag)
            .is_err()
    );
    let mut a2 = aad.clone();
    a2.push(ct[0]);
    let mut c = ct[1..].to_vec();
    assert!(
        aead.decrypt_in_place_detached(&nonce, &a2, &mut c, &tag)
            .is_err()
    );
    // Untouched: decrypts.
    let mut c = ct.clone();
    aead.decrypt_in_place_detached(&nonce, &aad, &mut c, &tag)
        .unwrap();
    assert_eq!(c, pt);
}

#[test]
fn aead_buffer_api_lengths_and_failure_output() {
    let aead = ChaCha20Poly1305::new(&[7; 32]);
    let n = [1; 12];
    for len in [0usize, 1, 15, 16, 17, 63, 64, 65, 1000] {
        let pt: Vec<u8> = (0..len).map(|i| i as u8).collect();
        let mut sealed = vec![0u8; len + 16];
        aead.encrypt(&n, b"ad", &pt, &mut sealed).unwrap();
        let mut opened = vec![0u8; len];
        aead.decrypt(&n, b"ad", &sealed, &mut opened).unwrap();
        assert_eq!(opened, pt);
        // Bad tag: out is zero-filled, not plaintext.
        sealed[len] ^= 1;
        let mut out = vec![0xaa; len];
        assert_eq!(
            aead.decrypt(&n, b"ad", &sealed, &mut out),
            Err(Error::AuthenticationFailed)
        );
        assert!(out.iter().all(|&b| b == 0));
        // Wrong output sizes.
        assert_eq!(
            aead.encrypt(&n, b"", &pt, &mut vec![0; len + 15]),
            Err(Error::InvalidLength)
        );
        assert_eq!(
            aead.encrypt(&n, b"", &pt, &mut vec![0; len + 17]),
            Err(Error::InvalidLength)
        );
        assert_eq!(
            aead.decrypt(&n, b"", &sealed, &mut vec![0; len + 1]),
            Err(Error::InvalidLength)
        );
    }
    for short in 0..16 {
        assert_eq!(
            aead.decrypt(&n, b"", &vec![0; short], &mut []),
            Err(Error::InvalidLength)
        );
    }
}

// ---- streaming versus one-shot ------------------------------------------------------------------

fn split_everywhere<H: Hash>(msg: &[u8]) {
    let one = H::digest(msg);
    for cut in 0..=msg.len() {
        let mut h = H::new();
        h.update(&msg[..cut]);
        h.update(&msg[cut..]);
        assert_eq!(h.finalize().as_ref(), one.as_ref(), "cut {cut}");
    }
    // Byte at a time, and with empty updates sprinkled in.
    let mut h = H::new();
    for b in msg {
        h.update(&[]);
        h.update(&[*b]);
    }
    assert_eq!(h.finalize().as_ref(), one.as_ref());
}

#[test]
fn hashes_split_at_every_position() {
    let mut rng = Rng(180);
    for len in [0, 1, 55, 56, 63, 64, 65, 111, 112, 127, 128, 129, 300] {
        let m = rng.vec(len);
        split_everywhere::<Sha256>(&m);
        split_everywhere::<Sha384>(&m);
        split_everywhere::<Sha512>(&m);
    }
}

#[test]
fn macs_split_at_every_position() {
    let mut rng = Rng(2104);
    let msg = rng.vec(200);
    let key = rng.vec(40);
    let one = HmacSha256::mac(&key, &msg);
    let one512 = HmacSha512::mac(&key, &msg);
    let pkey: [u8; 32] = rng.bytes();
    let ptag = Poly1305::mac(&pkey, &msg);
    for cut in 0..=msg.len() {
        let mut h = HmacSha256::new(&key);
        h.update(&msg[..cut]);
        h.update(&msg[cut..]);
        assert_eq!(h.finalize(), one);
        let mut h = HmacSha512::new(&key);
        h.update(&msg[..cut]);
        h.update(&msg[cut..]);
        assert_eq!(h.finalize(), one512);
        let mut p = Poly1305::new(&pkey);
        p.update(&msg[..cut]);
        p.update(&msg[cut..]);
        assert_eq!(p.finalize(), ptag);
        for cut2 in [cut / 2, (cut + msg.len()) / 2] {
            let (a, b) = (cut.min(cut2), cut.max(cut2));
            let mut p = Poly1305::new(&pkey);
            p.update(&msg[..a]);
            p.update(&msg[a..b]);
            p.update(&msg[b..]);
            assert_eq!(p.finalize(), ptag);
        }
    }
    // A cloned keyed HMAC state reuses the key.
    let keyed = HmacSha256::new(&key);
    let mut a = keyed.clone();
    a.update(&msg);
    assert_eq!(a.finalize(), one);
    let mut b = keyed.clone();
    b.update(&msg);
    assert_eq!(b.verify(one.as_bytes()), Ok(()));
    let mut c = keyed;
    c.update(&msg);
    assert_eq!(c.verify(&one.as_bytes()[..31]), Err(Error::InvalidLength));
}

#[test]
fn chacha20_split_at_every_position() {
    let mut rng = Rng(20);
    let key: [u8; 32] = rng.bytes();
    let nonce: [u8; 12] = rng.bytes();
    let n8: [u8; 8] = rng.bytes();
    let msg = rng.vec(300);
    let mut one = msg.clone();
    ChaCha20::new(&key, &nonce, 5)
        .apply_keystream(&mut one)
        .unwrap();
    let mut one_l = msg.clone();
    ChaCha20Legacy::new(&key, &n8, 5)
        .apply_keystream(&mut one_l)
        .unwrap();
    for cut in 0..=msg.len() {
        let mut m = msg.clone();
        let mut c = ChaCha20::new(&key, &nonce, 5);
        let (a, b) = m.split_at_mut(cut);
        c.apply_keystream(a).unwrap();
        c.apply_keystream(b).unwrap();
        assert_eq!(m, one, "cut {cut}");
        let mut m = msg.clone();
        let mut c = ChaCha20Legacy::new(&key, &n8, 5);
        let (a, b) = m.split_at_mut(cut);
        c.apply_keystream(a).unwrap();
        c.apply_keystream(&mut []).unwrap();
        c.apply_keystream(b).unwrap();
        assert_eq!(m, one_l, "legacy cut {cut}");
    }
    // Decryption is the same operation.
    ChaCha20::new(&key, &nonce, 5)
        .apply_keystream(&mut one)
        .unwrap();
    assert_eq!(one, msg);
}

// ---- counters ---------------------------------------------------------------------------------------

#[test]
fn chacha20_counter_limits() {
    let key = [3u8; 32];
    // IETF: the last block is counter 0xffffffff; one byte more fails and changes nothing.
    let mut c = ChaCha20::new(&key, &[0; 12], u32::MAX);
    let mut b = vec![0u8; 65];
    assert_eq!(c.apply_keystream(&mut b), Err(Error::KeystreamExhausted));
    assert!(b.iter().all(|&x| x == 0));
    c.apply_keystream(&mut b[..60]).unwrap();
    c.apply_keystream(&mut b[60..64]).unwrap();
    assert_eq!(
        c.apply_keystream(&mut [0u8; 1]),
        Err(Error::KeystreamExhausted)
    );
    assert_eq!(c.apply_keystream(&mut []), Ok(()));
    // Legacy: the counter carries from word 12 into word 13.
    let mut a = vec![0u8; 128];
    ChaCha20Legacy::new(&key, &[9; 8], 0xffff_ffff)
        .apply_keystream(&mut a)
        .unwrap();
    let mut second = vec![0u8; 64];
    ChaCha20Legacy::new(&key, &[9; 8], 1 << 32)
        .apply_keystream(&mut second)
        .unwrap();
    assert_eq!(&a[64..], &second[..]);
    let mut wrong = vec![0u8; 64];
    ChaCha20Legacy::new(&key, &[9; 8], 0)
        .apply_keystream(&mut wrong)
        .unwrap();
    assert_ne!(&a[64..], &wrong[..], "no carry would repeat block 0");
    // Legacy: the last block is counter 2^64 - 1.
    let mut c = ChaCha20Legacy::new(&key, &[0; 8], u64::MAX);
    assert_eq!(
        c.apply_keystream(&mut [0u8; 65]),
        Err(Error::KeystreamExhausted)
    );
    c.apply_keystream(&mut [0u8; 64]).unwrap();
    assert_eq!(
        c.apply_keystream(&mut [0u8; 1]),
        Err(Error::KeystreamExhausted)
    );
}

// ---- KDF / MAC lengths -----------------------------------------------------------------------------

#[test]
fn hkdf_length_limits() {
    let k = HkdfSha256::extract(b"salt", b"ikm");
    let mut big = vec![0u8; 255 * 32];
    k.expand(b"info", &mut big).unwrap();
    let mut small = vec![0u8; 100];
    k.expand(b"info", &mut small).unwrap();
    assert_eq!(
        &big[..100],
        &small[..],
        "outputs are prefixes of each other"
    );
    let mut over = vec![0u8; 255 * 32 + 1];
    assert_eq!(k.expand(b"info", &mut over), Err(Error::InvalidLength));
    k.expand(b"info", &mut []).unwrap();
    assert!(HkdfSha256::from_prk(&[0; 31]).is_err());
    assert!(HkdfSha256::from_prk(&[0; 33]).is_err());
    assert!(HkdfSha256::from_prk(&[0; 32]).is_ok());
}

// ---- X25519 and Ed25519 misuse -------------------------------------------------------------------

#[test]
fn x25519_rejects_low_order_peers() {
    let p_minus_1 = "ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f";
    let low = [
        "0000000000000000000000000000000000000000000000000000000000000000", // 0
        "0100000000000000000000000000000000000000000000000000000000000000", // 1
        "e0eb7a7c3b41b8ae1656e3faf19fc46ada098deb9c32b1fd866205165f49b800", // order 8
        "5f9c95bca3508c24b1d0b1559c83ef5b04445cc4581c8e86d8224eddd09f1157", // order 8
        p_minus_1,                                                          // p - 1
        "edffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f", // p (= 0)
        "eeffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f", // p + 1 (= 1)
    ];
    let mut rng = Rng(7748);
    for _ in 0..8 {
        let sk = SecretKey::from_bytes(&rng.bytes());
        for u in low {
            assert_eq!(
                sk.diffie_hellman(&PublicKey(hex_n(u))).unwrap_err(),
                Error::ZeroSharedSecret,
                "{u}"
            );
            // The top bit is ignored: the same points with it set are rejected too.
            let mut v: [u8; 32] = hex_n(u);
            v[31] |= 0x80;
            assert!(sk.diffie_hellman(&PublicKey(v)).is_err());
        }
    }
    // agree() lends the same secret as diffie_hellman() and refuses the all-zero one.
    let a = SecretKey::from_bytes(&rng.bytes());
    let b = SecretKey::from_bytes(&rng.bytes());
    let lent = a.agree(&b.public_key(), |s| *s).unwrap();
    assert_eq!(&lent, a.diffie_hellman(&b.public_key()).unwrap().as_bytes());
    let mut called = false;
    assert_eq!(
        a.agree(&PublicKey([0; 32]), |_| called = true),
        Err(Error::ZeroSharedSecret)
    );
    assert!(!called, "the kdf must not see an all-zero secret");
    // A normal exchange agrees both ways.
    let a = SecretKey::from_bytes(&rng.bytes());
    let b = SecretKey::from_bytes(&rng.bytes());
    assert_eq!(
        a.diffie_hellman(&b.public_key()).unwrap().as_bytes(),
        b.diffie_hellman(&a.public_key()).unwrap().as_bytes()
    );
    assert_eq!(
        x25519::x25519_unchecked(&[0; 32], &x25519::BASEPOINT).len(),
        32
    );
}

#[test]
fn ed25519_misuse() {
    let mut rng = Rng(25);
    for _ in 0..20 {
        let sk = SigningKey::from_seed(&rng.bytes());
        let n = rng.below(200) as usize;
        let msg = rng.vec(n);
        let sig = sk.sign(&msg);
        let vk = VerifyingKey::from_bytes(sk.verifying_key().as_bytes()).unwrap();
        assert_eq!(&vk, sk.verifying_key());
        vk.verify_vartime(&msg, &sig).unwrap();
        // Deterministic.
        assert_eq!(sk.sign(&msg), sig);
        // S + L (same residue, non-canonical) is rejected: no malleability.
        let mut s = sig.to_bytes();
        let mut carry = 0u16;
        for (i, l) in vibe_crypto::curve25519::scalar::L_BYTES.iter().enumerate() {
            let v = s[32 + i] as u16 + *l as u16 + carry;
            s[32 + i] = v as u8;
            carry = v >> 8;
        }
        assert_eq!(
            vk.verify_vartime(&msg, &Signature(s)),
            Err(Error::InvalidSignature)
        );
        // Another key does not verify it.
        let other = SigningKey::from_seed(&rng.bytes());
        assert!(other.verifying_key().verify_vartime(&msg, &sig).is_err());
        // Secrets never show up in Debug output.
        let dbg = format!("{sk:?}");
        let seed_hex = common::to_hex(sk.seed());
        assert!(!dbg.contains(&seed_hex[..16]), "{dbg}");
    }
    // Public keys that are not points, or not canonical.
    let mut found_bad = 0;
    for _ in 0..200 {
        let b: [u8; 32] = rng.bytes();
        if VerifyingKey::from_bytes(&b).is_err() {
            found_bad += 1;
        }
    }
    assert!(found_bad > 50);
    assert!(VerifyingKey::from_bytes(&[0xff; 32]).is_err()); // y >= p
    assert_eq!(
        format!("{:?}", SecretKey::from_bytes(&[1; 32])),
        "x25519::SecretKey(..)"
    );
}

// ---- zeroization -----------------------------------------------------------------------------------

/// Drops `v` in place and returns the bytes that were its memory.
fn bytes_after_drop<T>(v: T) -> Vec<u8> {
    let mut slot = MaybeUninit::new(v);
    let p = slot.as_mut_ptr();
    // SAFETY: `slot` holds an initialized `T`; it is dropped exactly once here and never
    // used as a `T` again (MaybeUninit does not drop its contents).
    unsafe { core::ptr::drop_in_place(p) };
    let n = core::mem::size_of::<T>();
    let base = p as *const u8;
    // SAFETY: the storage is still owned by `slot` and `n` bytes long; every field of these
    // types is a plain integer array, so the bytes are initialized. Volatile reads keep the
    // compiler from reasoning about memory of a dropped value.
    (0..n)
        .map(|i| unsafe { core::ptr::read_volatile(base.add(i)) })
        .collect()
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

#[test]
fn secrets_are_erased_on_drop() {
    let secret = [0x5au8; 32];
    // x25519::SecretKey
    let mem = bytes_after_drop(SecretKey::from_bytes(&secret));
    assert!(mem.iter().all(|&b| b == 0));
    // ed25519::SigningKey: seed, prefix and scalar gone; only the public key may remain.
    let sk = SigningKey::from_seed(&secret);
    let public = *sk.verifying_key().as_bytes();
    let prefix: [u8; 32] = Sha512::digest(&secret)[32..].try_into().unwrap();
    let mem = bytes_after_drop(sk);
    assert!(!contains(&mem, &secret[..8]));
    assert!(!contains(&mem, &prefix[..8]));
    assert!(contains(&mem, &public), "the test sees the right memory");
    // Shared secret.
    let a = SecretKey::from_bytes(&[1; 32]);
    let ss = a
        .diffie_hellman(&SecretKey::from_bytes(&[2; 32]).public_key())
        .unwrap();
    let copy = *ss.as_bytes();
    let mem = bytes_after_drop(ss);
    assert!(!contains(&mem, &copy[..8]));
    // AEAD key, CSPRNG state, HKDF PRK, Poly1305 key, hash state, Zeroizing buffers.
    assert!(
        bytes_after_drop(ChaCha20Poly1305::new(&secret))
            .iter()
            .all(|&b| b == 0)
    );
    let mut rng = Csprng::new(&secret);
    let mut x = [0u8; 10];
    rng.fill(&mut x);
    assert!(bytes_after_drop(rng).iter().take(32 + 224).all(|&b| b == 0));
    let k = HkdfSha256::extract(b"s", &secret);
    let prk: Vec<u8> = k.prk().to_vec();
    assert!(!contains(&bytes_after_drop(k), &prk[..8]));
    let mut p = Poly1305::new(&secret);
    p.update(b"abc");
    let mem = bytes_after_drop(p);
    assert!(!contains(&mem, &secret[16..24]));
    let mut h = Sha256::new();
    h.update(&secret[..20]); // stays in the block buffer
    assert!(!contains(&bytes_after_drop(h), &secret[..8]));
    // A MAC tag (often a key: HMAC outputs feed HKDF and TLS Finished).
    let t = vibe_crypto::mac::HmacSha256::mac(&secret, b"m");
    let tb: Vec<u8> = t.as_bytes().to_vec();
    assert!(!contains(&bytes_after_drop(t), &tb[..8]));
    let z = Zeroizing::new(secret);
    assert!(bytes_after_drop(z).iter().all(|&b| b == 0));
    let mut a = [0x77u64; 9];
    a.zeroize();
    assert_eq!(a, [0; 9]);
}

// ---- constant-time helpers ---------------------------------------------------------------------------

#[test]
fn ct_truth_tables() {
    let vals = [
        0u64,
        1,
        2,
        0x7fff_ffff_ffff_ffff,
        0x8000_0000_0000_0000,
        u64::MAX - 1,
        u64::MAX,
    ];
    for &a in &vals {
        assert_eq!(ct::is_zero_u64(a).into_bool(), a == 0);
        for &b in &vals {
            assert_eq!(ct::eq_u64(a, b).into_bool(), a == b, "{a} == {b}");
            assert_eq!(ct::lt_u64(a, b).into_bool(), a < b, "{a} < {b}");
            for c in [Choice::TRUE, Choice::FALSE] {
                let want = if c.into_bool() { a } else { b };
                assert_eq!(u64::ct_select(c, &a, &b), want);
                let (mut x, mut y) = (a, b);
                u64::ct_swap(c, &mut x, &mut y);
                assert_eq!((x, y), if c.into_bool() { (b, a) } else { (a, b) });
            }
        }
    }
    assert!((Choice::TRUE & Choice::TRUE).into_bool());
    assert!(!(Choice::TRUE & Choice::FALSE).into_bool());
    assert!((Choice::FALSE | Choice::TRUE).into_bool());
    assert!((!Choice::FALSE).into_bool());
    assert_eq!(Choice::TRUE.mask_u64(), u64::MAX);
    assert_eq!(Choice::FALSE.mask_u64(), 0);
    assert!(ct::eq_bytes(b"abc", b"abc").into_bool());
    assert!(!ct::eq_bytes(b"abc", b"abd").into_bool());
    assert!(!ct::eq_bytes(b"abc", b"ab").into_bool());
    assert!(ct::eq_bytes(b"", b"").into_bool());
    for i in 0..32 {
        let mut a = [0u8; 32];
        assert!(ct::is_zero_bytes(&a).into_bool());
        a[i] = 1 << (i % 8);
        assert!(!ct::is_zero_bytes(&a).into_bool());
        assert!(!ct::eq_bytes(&a, &[0; 32]).into_bool());
    }
    let mut d = [1u8; 4];
    ct::ct_copy(Choice::FALSE, &mut d, &[2; 4]);
    assert_eq!(d, [1; 4]);
    ct::ct_copy(Choice::TRUE, &mut d, &[2; 4]);
    assert_eq!(d, [2; 4]);
}

// ---- CSPRNG ------------------------------------------------------------------------------------------

/// The construction, checked against the public ChaCha20: the first refill uses the seed
/// as the key and hands out keystream bytes 32..256; a large request takes block 0's first
/// half as the next key and streams the rest directly.
#[test]
fn csprng_construction() {
    let seed = [0x11u8; 32];
    let ks = |key: &[u8; 32], n: usize| {
        let mut v = vec![0u8; n];
        ChaCha20::new(key, &[0; 12], 0)
            .apply_keystream(&mut v)
            .unwrap();
        v
    };
    // Small requests: from the buffer.
    let mut r = Csprng::new(&seed);
    let mut a = [0u8; 100];
    r.fill(&mut a);
    let s0 = ks(&seed, 256);
    assert_eq!(&a[..], &s0[32..132]);
    let mut b = [0u8; 124];
    r.fill(&mut b);
    assert_eq!(&b[..], &s0[132..256]);
    // Buffer empty: next refill under the key taken from block 0.
    let k1: [u8; 32] = s0[..32].try_into().unwrap();
    let mut c = [0u8; 10];
    r.fill(&mut c);
    assert_eq!(&c[..], &ks(&k1, 42)[32..42]);
    // A large request from a fresh generator: direct path.
    let mut r = Csprng::new(&seed);
    let mut big = vec![0u8; 5000];
    r.fill(&mut big);
    assert_eq!(&big[..], &ks(&seed, 5032)[32..]);
    let mut next = [0u8; 8];
    r.fill(&mut next);
    assert_eq!(&next[..], &ks(&k1, 40)[32..]);
}

#[test]
fn csprng_properties() {
    let mut a = Csprng::new(&[1; 32]);
    let mut b = Csprng::new(&[1; 32]);
    let mut c = Csprng::new(&[2; 32]);
    let (mut x, mut y, mut z) = ([0u8; 64], [0u8; 64], [0u8; 64]);
    a.fill(&mut x);
    b.fill(&mut y);
    c.fill(&mut z);
    assert_eq!(x, y, "deterministic in the seed");
    assert_ne!(x, z);
    b.reseed(b"more entropy");
    a.fill(&mut x);
    b.fill(&mut y);
    assert_ne!(x, y, "reseeding changes the stream");
    // No 16-byte block repeats over many mixed-size requests, and byte values are spread
    // evenly (a loose chi-square bound: 255 degrees of freedom, mean 255, sd ~22.6).
    let mut r = Csprng::new(&[9; 32]);
    let mut seen = std::collections::HashSet::new();
    let mut counts = [0u64; 256];
    let mut rng = Rng(1);
    let mut total = 0u64;
    for _ in 0..3000 {
        let mut v = vec![0u8; 16 * (1 + rng.below(40) as usize)];
        r.fill(&mut v);
        for chunk in v.chunks(16) {
            assert!(seen.insert(chunk.to_vec()), "repeated block");
        }
        for b in &v {
            counts[*b as usize] += 1;
        }
        total += v.len() as u64;
    }
    let e = total as f64 / 256.0;
    let chi: f64 = counts.iter().map(|&c| (c as f64 - e).powi(2) / e).sum();
    assert!(chi < 400.0, "chi-square {chi}");
    let mut empty: [u8; 0] = [];
    r.fill(&mut empty);
    // rekey: in place, the same as a fresh generator from that seed (buffer discarded).
    let mut r = Csprng::new(&[5; 32]);
    r.fill(&mut [0u8; 7]);
    r.rekey(&[6; 32]);
    let mut fresh = Csprng::new(&[6; 32]);
    let (mut a, mut b) = ([0u8; 300], [0u8; 300]);
    r.fill(&mut a);
    fresh.fill(&mut b);
    assert_eq!(a, b);
}

/// An unkeyed generator produces nothing (a forgotten `rekey` must not yield the public
/// keystream of the zero key), not even after a reseed; `rekey` makes it a normal generator.
#[test]
#[should_panic(expected = "before it was keyed")]
fn csprng_unkeyed_refuses_output() {
    let mut r = Csprng::unkeyed();
    assert!(!r.is_keyed());
    r.reseed(b"entropy");
    assert!(!r.is_keyed(), "reseed must not count as keying");
    r.fill(&mut [0u8; 16]);
}

#[test]
fn csprng_unkeyed_then_rekeyed() {
    let mut r = Csprng::unkeyed();
    r.rekey(&[3; 32]);
    assert!(r.is_keyed());
    let (mut a, mut b) = ([0u8; 100], [0u8; 100]);
    r.fill(&mut a);
    Csprng::new(&[3; 32]).fill(&mut b);
    assert_eq!(a, b);
    assert!(Csprng::new(&[0; 32]).is_keyed());
}
