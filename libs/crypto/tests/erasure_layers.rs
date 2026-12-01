//! The erasure layers of AES-GCM keying and tagging, checked deterministically through the
//! `testing` probes (`vibe_crypto::testing`): the key schedule's temporaries (`w`, `q`,
//! `comp`) and the tag's pre-image are all zero after their erasure, and keying scrubs its
//! dead stack. Each would survive its removal in the dead-stack residue tests alone (the other
//! layers hide it); here each removal changes a count.
//!
//! One test in this file on purpose: the probes are process-wide counters, and a second test
//! running concurrently could add to them.

use std::sync::atomic::Ordering::Relaxed;

use vibe_crypto::aead::{Aes128Gcm, Aes256Gcm, SealingKey};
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
    // Sealing: the tag's pre-image `s`.
    assert_eq!(ERASURES_CHECKED.load(Relaxed) - checked, 4);
    let mut k = Box::new(SealingKey::new(Aes256Gcm::unkeyed(), &[7; 12]));
    k.set_key(&[0x3c; 32]).unwrap();
    k.seal_in_place(b"", &mut buf).unwrap();
    assert_eq!(ERASURES_CHECKED.load(Relaxed) - checked, 8);
    assert_eq!(STACK_SCRUBS.load(Relaxed) - scrubs, 2);
    assert_eq!(
        ERASURES_MISSED.load(Relaxed),
        0,
        "a temporary was not erased"
    );
}
