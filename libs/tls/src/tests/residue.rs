//! No record key, AES key schedule word or GHASH `H` is left in dead stack after the record
//! keys are made, or made and used (a seal and an open), for the three suites. The same check
//! runs on the target (`user/tests`, `t_tls`).

use alloc::vec;

use crate::suite::CipherSuite;
use crate::testing::{make_record_keys, record_key_needles, seal_and_open_record};
use vibe_crypto::testing::{copy_dead_stack, paint_stack};

const REGION: usize = 64 * 1024;

#[test]
fn record_keys_leave_no_residue() {
    for (suite, n) in [
        (CipherSuite::Aes128GcmSha256, 32),
        (CipherSuite::Aes256GcmSha384, 48),
        (CipherSuite::ChaCha20Poly1305Sha256, 32),
    ] {
        let secret: alloc::vec::Vec<u8> = (0..n)
            .map(|i| (i as u8).wrapping_mul(37).wrapping_add(11))
            .collect();
        let needles = record_key_needles(suite, &secret);
        for (what, f) in [
            ("make", make_record_keys as fn(CipherSuite, &[u8]) -> bool),
            ("seal and open", seal_and_open_record),
        ] {
            paint_stack::<REGION>(0);
            let ok = f(suite, &secret);
            let mut dead = vec![0u8; REGION];
            // SAFETY: test threads have megabytes of stack below this frame.
            unsafe { copy_dead_stack(&mut dead) };
            assert!(core::hint::black_box(ok), "{suite:?} {what}");
            for (i, n) in needles.iter().enumerate() {
                assert!(
                    !dead.windows(n.len()).any(|w| w == &n[..]),
                    "{suite:?} {what}: needle {i} in dead stack"
                );
            }
        }
    }
}
