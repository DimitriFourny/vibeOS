//! The erasure layers of making record keys, counted through vibe-crypto's `testing` probes:
//! `Sealer::new`/`Opener::new` scrub the dead stack of the key derivation (HKDF/HMAC frames
//! hold the traffic key) on top of AES-GCM keying's own scrub, and every seal and open scrubs
//! its record work. The residue check (`src/tests/residue.rs`) cannot tell these layers apart:
//! each hides another's removal; here each removal changes a count.
//!
//! One test in this file on purpose: the probes are process-wide counters, and a second test
//! running concurrently could add to them.

use std::sync::atomic::Ordering::Relaxed;

use vibe_crypto::testing::STACK_SCRUBS;
use vibe_tls::CipherSuite;
use vibe_tls::testing::{make_record_keys, seal_and_open_record};

#[test]
fn record_key_scrubs() {
    for (suite, n, keys) in [
        (CipherSuite::Aes128GcmSha256, 32, 4),
        (CipherSuite::Aes256GcmSha384, 48, 4),
        (CipherSuite::ChaCha20Poly1305Sha256, 32, 2),
    ] {
        let secret = vec![0x5a; n];
        let before = STACK_SCRUBS.load(Relaxed);
        assert!(make_record_keys(suite, &secret));
        // A sealing and an opening key: the derivation's scrub each, plus AES-GCM keying's.
        assert_eq!(STACK_SCRUBS.load(Relaxed) - before, keys, "{suite:?} keys");
        let before = STACK_SCRUBS.load(Relaxed);
        assert!(seal_and_open_record(suite, &secret));
        // The same, and one record scrub each for the seal and the open.
        assert_eq!(
            STACK_SCRUBS.load(Relaxed) - before,
            keys + 2,
            "{suite:?} seal and open"
        );
    }
}
