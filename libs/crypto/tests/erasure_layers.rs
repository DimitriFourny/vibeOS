//! The erasure layers of AEAD keying and tagging, checked deterministically through the
//! `testing` probes (`vibe_crypto::testing`): the AES key schedule's temporaries (`w`, `q`,
//! `comp`) and the GCM tag's pre-image are all zero after their erasure, AES-GCM keying and
//! every seal and open (AES-GCM, ChaCha20-Poly1305, and `chacha20-poly1305@openssh.com` with
//! its length decryption too) scrub their dead stack. Each would
//! survive its removal in the dead-stack residue tests alone (the other layers hide it); here
//! each removal changes a count. `user/tests` (`crypto::erasure_layers`) runs the same checks
//! on the target.
//!
//! One test in this file on purpose: the probes are process-wide counters, and a second test
//! running concurrently could add to them.

use std::sync::atomic::Ordering::Relaxed;

use vibe_crypto::aead::{
    Aes128Gcm, Aes256Gcm, ChaCha20Poly1305, ChaCha20Poly1305OpenSsh, OpeningKey, SealingKey,
};
use vibe_crypto::testing::{ERASURES_CHECKED, ERASURES_MISSED, STACK_SCRUBS};

#[test]
fn aes_gcm_erasure_layers() {
    let (checked, scrubs) = (ERASURES_CHECKED.load(Relaxed), STACK_SCRUBS.load(Relaxed));
    let mut k = Box::new(SealingKey::new(Aes128Gcm::unkeyed(), &[7; 12]));
    k.set_key(&[0x3c; 16]).unwrap();
    // Keying: three temporaries probed, one scrub.
    assert_eq!(ERASURES_CHECKED.load(Relaxed) - checked, 3);
    assert_eq!(
        STACK_SCRUBS.load(Relaxed) - scrubs,
        1,
        "set_key must scrub its stack"
    );
    let mut buf = [0x55u8; 100];
    k.seal_in_place(b"aad", &mut buf).unwrap();
    // Sealing: the tag's pre-image `s`, and a record scrub.
    assert_eq!(ERASURES_CHECKED.load(Relaxed) - checked, 4);
    assert_eq!(
        STACK_SCRUBS.load(Relaxed) - scrubs,
        2,
        "seal must scrub its stack"
    );
    let mut k = Box::new(SealingKey::new(Aes256Gcm::unkeyed(), &[7; 12]));
    k.set_key(&[0x3c; 32]).unwrap();
    k.seal_in_place(b"", &mut buf).unwrap();
    assert_eq!(ERASURES_CHECKED.load(Relaxed) - checked, 8);
    // A second keying and seal: two more scrubs; an open: one more.
    assert_eq!(STACK_SCRUBS.load(Relaxed) - scrubs, 4);
    let mut o = Box::new(OpeningKey::new(Aes256Gcm::unkeyed(), &[7; 12]));
    o.set_key(&[0x3c; 32]).unwrap();
    let _ = o.open_in_place(b"", &mut buf, &[0; 16]);
    assert_eq!(
        STACK_SCRUBS.load(Relaxed) - scrubs,
        6,
        "open must scrub its stack, even when the tag is wrong"
    );
    // ChaCha20-Poly1305: keying copies the key (nothing to scrub); seal and open scrub.
    let mut c = Box::new(SealingKey::new(ChaCha20Poly1305::unkeyed(), &[7; 12]));
    c.set_key(&[0x3c; 32]).unwrap();
    assert_eq!(STACK_SCRUBS.load(Relaxed) - scrubs, 6);
    c.seal_in_place(b"", &mut buf).unwrap();
    assert_eq!(
        STACK_SCRUBS.load(Relaxed) - scrubs,
        7,
        "chacha20-poly1305 seal must scrub its stack"
    );
    let mut o = Box::new(OpeningKey::new(ChaCha20Poly1305::unkeyed(), &[7; 12]));
    o.set_key(&[0x3c; 32]).unwrap();
    let _ = o.open_in_place(b"", &mut buf, &[0; 16]);
    assert_eq!(
        STACK_SCRUBS.load(Relaxed) - scrubs,
        8,
        "chacha20-poly1305 open must scrub its stack, even when the tag is wrong"
    );
    // chacha20-poly1305@openssh.com: keying copies the key; seal, open and the length each
    // scrub; seal and open erase the Poly1305 one-time key (probed).
    let mut s = Box::new(ChaCha20Poly1305OpenSsh::unkeyed());
    s.set_key(&[0x3c; 64]);
    assert_eq!(STACK_SCRUBS.load(Relaxed) - scrubs, 8);
    let mut p = [0u8; 4 + 32];
    p[..4].copy_from_slice(&32u32.to_be_bytes());
    let tag = s.seal_in_place(0, &mut p).unwrap().into_bytes();
    assert_eq!(
        STACK_SCRUBS.load(Relaxed) - scrubs,
        9,
        "openssh seal must scrub"
    );
    assert_eq!(s.decrypt_length(0, p[..4].try_into().unwrap()), Ok(32));
    assert_eq!(
        STACK_SCRUBS.load(Relaxed) - scrubs,
        10,
        "openssh decrypt_length must scrub"
    );
    let _ = s.open_in_place(0, &mut p, &[0; 16]);
    assert_eq!(
        STACK_SCRUBS.load(Relaxed) - scrubs,
        11,
        "openssh open must scrub, even when the tag is wrong"
    );
    s.open_in_place(0, &mut p, &tag).unwrap();
    assert_eq!(STACK_SCRUBS.load(Relaxed) - scrubs, 12);
    // The AES-256 opening key's three schedule temporaries and its tag pre-image (12 in
    // all with the above); ChaCha20-Poly1305 has no probed temporaries; the OpenSSH cipher's
    // three tags erased three one-time keys.
    assert_eq!(ERASURES_CHECKED.load(Relaxed) - checked, 15);
    assert_eq!(
        ERASURES_MISSED.load(Relaxed),
        0,
        "a temporary was not erased"
    );
}
