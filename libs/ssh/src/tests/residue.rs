//! Dead-stack residue of a whole session (`crate::testing`): after each phase — the initial
//! exchange, authentication, channel data both ways, client- and server-initiated re-keys,
//! the end — the stack below the session holds no direction key, shared secret or ephemeral
//! private key. `user/tests` (`ssh::session_residue`) runs the same check on the target.

use std::vec;
use std::vec::Vec;

use vibe_crypto::testing::{copy_dead_stack, paint_stack};

use crate::testing::{PHASES, Session, find_needles, session_needles};

const REGION: usize = 64 * 1024;

#[test]
fn session_leaves_no_key_material_on_the_stack() {
    let mut snapshots: Vec<Vec<u8>> = (0..PHASES.len()).map(|_| vec![0u8; REGION]).collect();
    let mut s = Session::new();
    for (i, dead) in snapshots.iter_mut().enumerate() {
        paint_stack::<REGION>(0);
        let r = s.phase(i);
        // SAFETY: host test threads have 2 MiB of stack, far more than REGION below this frame.
        unsafe { copy_dead_stack(dead) };
        r.unwrap_or_else(|e| panic!("{}: {e:?}", PHASES[i]));
    }
    let rec = s.record();
    assert_eq!(rec.hashes.len(), 4, "exchanges");
    assert!(
        rec.up > 10_000 && rec.down > 100_000,
        "{} {}",
        rec.up,
        rec.down
    );
    let needles = session_needles(&rec).unwrap();
    let mut total = 0;
    for (phase, dead) in PHASES.iter().zip(&snapshots) {
        let found = find_needles(&needles, dead);
        for (i, at) in &found {
            let n = &needles[*i];
            std::eprintln!(
                "after {phase}: exchange {} {} ({} bytes) {} bytes below the frame",
                n.exchange,
                n.what,
                n.bytes.len(),
                REGION - at
            );
        }
        total += found.len();
    }
    assert_eq!(total, 0, "needles found in dead stack");
}
