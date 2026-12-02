//! The misuse-resistant AEAD layer: constant-time tags, sealing/opening keys that own the
//! nonce sequence, and the structure of `chacha20-poly1305@openssh.com` (its known answers are
//! in `oracle.rs`, its interoperability with OpenSSH in `ssh_interop.rs`).

mod common;

use common::Rng;
use vibe_crypto::Error;
use vibe_crypto::aead::{ChaCha20Poly1305, ChaCha20Poly1305OpenSsh, OpeningKey, SealingKey};
use vibe_crypto::cipher::ChaCha20Legacy;
use vibe_crypto::hash::Sha256;
use vibe_crypto::mac::{Hmac, Poly1305, Tag16};

#[test]
fn tags_compare_in_constant_time_and_by_value() {
    let t = Poly1305::mac(&[7; 32], b"message");
    let bytes: [u8; 16] = t.as_bytes().try_into().unwrap();
    assert!(t == bytes);
    assert!(t == Tag16::new(bytes));
    for i in 0..16 {
        let mut b = bytes;
        b[i] ^= 0x80;
        assert!(t != b && t != Tag16::new(b));
    }
    assert!(t.ct_eq(&bytes) && !t.ct_eq(&bytes[..15]));
    let h = Hmac::<Sha256>::mac(b"k", b"m");
    assert_eq!(h.len(), 32);
    assert!(h == h.clone().into_bytes());
    // A tag may be key material: never printed.
    assert_eq!(format!("{t:?}"), "Tag(..)");
    assert_eq!(format!("{h:?}"), "Tag(..)");
}

fn aead() -> ChaCha20Poly1305 {
    ChaCha20Poly1305::new(&[0x42; 32])
}

const IV: [u8; 12] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];

/// Record n is sealed with nonce IV ^ be64(n) in the last 8 bytes (RFC 8446 section 5.3).
#[test]
fn sealing_key_nonce_sequence() {
    let mut s = SealingKey::new(aead(), &IV);
    let raw = aead();
    for n in 0u64..5 {
        assert_eq!(s.sequence(), n);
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
fn sealing_and_opening_in_order() {
    let mut s = SealingKey::new(aead(), &IV);
    let mut o = OpeningKey::new(aead(), &IV);
    let mut rng = Rng(9);
    for _ in 0..20 {
        let n = rng.below(100) as usize;
        let pt = rng.vec(n);
        let mut buf = pt.clone();
        let tag = s.seal_in_place(b"aad", &mut buf).unwrap().into_bytes();
        o.open_in_place(b"aad", &mut buf, &tag).unwrap();
        assert_eq!(buf, pt);
    }
    assert_eq!((s.sequence(), o.sequence()), (20, 20));
}

/// A record opened out of order fails, and the key then refuses everything (forgery is fatal).
#[test]
fn opening_key_dies_after_a_bad_record() {
    let mut s = SealingKey::new(aead(), &IV);
    let mut o = OpeningKey::new(aead(), &IV);
    let mut r0 = b"zero".to_vec();
    let t0 = s.seal_in_place(b"", &mut r0).unwrap().into_bytes();
    let mut r1 = b"one".to_vec();
    let t1 = s.seal_in_place(b"", &mut r1).unwrap().into_bytes();
    let before = r1.clone();
    assert_eq!(
        o.open_in_place(b"", &mut r1, &t1),
        Err(Error::AuthenticationFailed)
    );
    assert_eq!(r1, before, "no plaintext released");
    assert_eq!(
        o.open_in_place(b"", &mut r0, &t0),
        Err(Error::NonceExhausted)
    );
    assert_eq!(o.sequence(), 0);
}

#[test]
fn sequence_never_wraps() {
    let mut s = SealingKey::new_at(aead(), &IV, u64::MAX - 1);
    let mut o = OpeningKey::new_at(aead(), &IV, u64::MAX - 1);
    let mut b = b"last".to_vec();
    let t = s.seal_in_place(b"", &mut b).unwrap().into_bytes();
    o.open_in_place(b"", &mut b, &t).unwrap();
    let mut c = b"one too many".to_vec();
    assert_eq!(s.seal_in_place(b"", &mut c), Err(Error::NonceExhausted));
    assert_eq!(c, b"one too many", "nothing encrypted");
    assert_eq!(
        o.open_in_place(b"", &mut c, &[0; 16]),
        Err(Error::NonceExhausted)
    );
}

// ---- chacha20-poly1305@openssh.com ---------------------------------------------------------------

/// The construction written out with the primitives, following OpenSSH's
/// PROTOCOL.chacha20poly1305 step by step.
fn openssh_by_hand(key: &[u8; 64], seq: u32, packet: &[u8]) -> (Vec<u8>, [u8; 16]) {
    let k2: [u8; 32] = key[..32].try_into().unwrap();
    let k1: [u8; 32] = key[32..].try_into().unwrap();
    let nonce = (seq as u64).to_be_bytes();
    let mut out = packet.to_vec();
    ChaCha20Legacy::new(&k1, &nonce, 0)
        .apply_keystream(&mut out[..4])
        .unwrap();
    ChaCha20Legacy::new(&k2, &nonce, 1)
        .apply_keystream(&mut out[4..])
        .unwrap();
    let mut block0 = [0u8; 64];
    ChaCha20Legacy::new(&k2, &nonce, 0)
        .apply_keystream(&mut block0)
        .unwrap();
    let tag = Poly1305::mac(&block0[..32].try_into().unwrap(), &out).into_bytes();
    (out, tag)
}

#[test]
fn openssh_construction_matches_its_definition() {
    let mut rng = Rng(4344);
    for seq in [0u32, 1, 3, 255, 65536, u32::MAX] {
        let key: [u8; 64] = rng.bytes();
        let c = ChaCha20Poly1305OpenSsh::new(&key);
        let n = 4 + rng.below(300) as usize;
        let mut packet = rng.vec(n);
        packet[..4].copy_from_slice(&((n - 4) as u32).to_be_bytes());
        let plain = packet.clone();
        let (want, want_tag) = openssh_by_hand(&key, seq, &packet);
        let tag = c.seal_in_place(seq, &mut packet).unwrap();
        assert_eq!(packet, want);
        assert!(tag == want_tag);
        // The receiver learns the length first, then opens.
        assert_eq!(
            c.decrypt_length(seq, packet[..4].try_into().unwrap()),
            Ok((n - 4) as u32)
        );
        c.open_in_place(seq, &mut packet, &want_tag).unwrap();
        assert_eq!(packet, plain);
    }
}

#[test]
fn openssh_rejects_tampering_before_decrypting() {
    let key = [0x5a; 64];
    let c = ChaCha20Poly1305OpenSsh::new(&key);
    let mut packet = vec![0, 0, 0, 12, 4, 21, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
    let tag = c.seal_in_place(7, &mut packet).unwrap().into_bytes();
    // Every byte, the length field included, and every tag byte.
    for i in 0..packet.len() {
        let mut p = packet.clone();
        p[i] ^= 1;
        let before = p.clone();
        assert_eq!(
            c.open_in_place(7, &mut p, &tag),
            Err(Error::AuthenticationFailed)
        );
        assert_eq!(p, before);
    }
    for i in 0..16 {
        let mut t = tag;
        t[i] ^= 1;
        assert!(c.open_in_place(7, &mut packet.clone(), &t).is_err());
    }
    // Wrong sequence number, wrong key half.
    assert!(c.open_in_place(8, &mut packet.clone(), &tag).is_err());
    let mut other = key;
    other[40] ^= 1; // K_1 only: the length decrypts differently, the tag still covers it
    let c2 = ChaCha20Poly1305OpenSsh::new(&other);
    assert_ne!(
        c2.decrypt_length(7, packet[..4].try_into().unwrap())
            .unwrap(),
        c.decrypt_length(7, packet[..4].try_into().unwrap())
            .unwrap()
    );
    assert!(c.seal_in_place(0, &mut [0u8; 3]).is_err());
    let mut ok = packet.clone();
    c.open_in_place(7, &mut ok, &tag).unwrap();
    assert_eq!(&ok[..4], &[0, 0, 0, 12]);
}

/// Keyed in place: an unkeyed (or cleared) cipher refuses everything, never a zero key; a
/// keyed one works like `new`, and re-keying in place switches keys.
#[test]
fn openssh_unkeyed_refuses_and_set_key_keys_in_place() {
    let key = [0x5a; 64];
    let mut c = Box::new(ChaCha20Poly1305OpenSsh::unkeyed());
    assert!(!c.is_keyed());
    let mut packet = vec![0, 0, 0, 12, 4, 21, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
    let before = packet.clone();
    assert_eq!(c.seal_in_place(1, &mut packet), Err(Error::NoKey));
    assert_eq!(c.open_in_place(1, &mut packet, &[0; 16]), Err(Error::NoKey));
    assert_eq!(c.decrypt_length(1, &[0; 4]), Err(Error::NoKey));
    assert_eq!(packet, before, "nothing touched while unkeyed");
    c.set_key(&key);
    assert!(c.is_keyed());
    let tag = c.seal_in_place(1, &mut packet).unwrap().into_bytes();
    let by_value = ChaCha20Poly1305OpenSsh::new(&key);
    let mut p2 = before.clone();
    assert!(by_value.seal_in_place(1, &mut p2).unwrap() == tag);
    assert_eq!(packet, p2);
    let mut other = key;
    other[0] ^= 1;
    c.set_key(&other);
    assert!(c.open_in_place(1, &mut packet.clone(), &tag).is_err());
    c.clear();
    assert!(!c.is_keyed());
    assert_eq!(c.decrypt_length(1, &[0; 4]), Err(Error::NoKey));
}
