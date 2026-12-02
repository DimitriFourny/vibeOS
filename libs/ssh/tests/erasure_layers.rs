//! The erasure layers of a key exchange, counted (`vibe_ssh::testing`): the server's and the
//! client's exchange steps each scrub their dead stack (`kex::scrub_exchange`), and the
//! derivation's temporaries (`K1`, `K2` of each direction key, both keys after installation,
//! the shared secret's encoding) are all zero right after their erasure. The dead-stack
//! residue check (`src/tests/residue.rs`) cannot tell these layers apart — each hides another's
//! removal — here each removal changes a count. `user/tests` (`ssh::session_residue`) checks
//! the same counts on the target.
//!
//! One test in this file on purpose: the counters are process-wide, and a second test running
//! concurrently could add to them.

use std::sync::atomic::Ordering::Relaxed;

use vibe_ssh::testing::{
    ERASURES_CHECKED, ERASURES_MISSED, EXCHANGE_SCRUBS, PHASES, Session, exchange_counts,
};

#[test]
fn key_exchange_erasure_layers() {
    let mut s = Session::new();
    let mut exchanges = 0;
    for (i, phase) in PHASES.iter().enumerate() {
        let (scrubs, checked) = (
            EXCHANGE_SCRUBS.load(Relaxed),
            ERASURES_CHECKED.load(Relaxed),
        );
        s.phase(i).unwrap_or_else(|e| panic!("{phase}: {e:?}"));
        let n = s.record().hashes.len() - exchanges;
        exchanges += n;
        let (want_scrubs, want_checked) = exchange_counts(n);
        assert_eq!(
            EXCHANGE_SCRUBS.load(Relaxed) - scrubs,
            want_scrubs,
            "{phase}: scrubs"
        );
        assert_eq!(
            ERASURES_CHECKED.load(Relaxed) - checked,
            want_checked,
            "{phase}: erasures"
        );
    }
    assert_eq!(exchanges, 4);
    assert_eq!(
        ERASURES_MISSED.load(Relaxed),
        0,
        "a temporary was not erased"
    );
}
