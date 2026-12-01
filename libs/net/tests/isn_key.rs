//! Regression test for a confirmed defect (security review of the crypto branch): the TCP
//! ISN / port SipHash key was derived from a xorshift64* stream whose next outputs went on the
//! wire as DHCP transaction ids. xorshift64* is invertible, so observed ids recovered the
//! stream state and, running it backwards, the key.
//!
//! The fixed design (`vibe_net::rng`) takes the key and the wire stream as two independent
//! inputs. These tests check that independence on the real wire (DHCP frames from a `Stack`),
//! and replay the attack: given a full 64-bit stream output (more than the 32 bits a DHCP id
//! shows) the old generator gave up its state and key instantly; the new one gives nothing.
//! The full-strength replay (two 32-bit ids, 2^32 search, as in the review) is ignored by
//! default:
//!
//! ```sh
//! cargo test -p vibe-net --release --test isn_key -- --ignored --nocapture
//! ```

mod common;

use common::*;
use vibe_net::dhcp;
use vibe_net::rng::{Rng, Seed};
use vibe_net::wire::{eth, ipv4, udp};
use vibe_net::*;

fn seed(isn: u8, stream: u8) -> Seed {
    Seed {
        isn_key: [isn; 16],
        stream: [stream; 32],
    }
}

/// The DHCP transaction ids a stack broadcasts over four exchanges.
fn wire_xids(s: &Seed) -> Vec<u32> {
    let mut st = Stack::new(config(1), s, 0);
    st.configure_static(None, None, &[]).unwrap();
    let mut link = VLink::new();
    let mut now = S;
    for _ in 0..4 {
        st.start_dhcp(now);
        st.process(&mut link, now);
        now += S;
    }
    let mut xids = Vec::new();
    for f in &link.out {
        let Some(e) = eth::parse(f) else { continue };
        let Ok((h, p)) = ipv4::parse(e.payload) else {
            continue;
        };
        let Some(u) = udp::parse(p, h.src, h.dst) else {
            continue;
        };
        if u.dst_port == 67 && dhcp::message_type(u.payload).is_some() {
            xids.push(u32::from_be_bytes(u.payload[4..8].try_into().unwrap()));
        }
    }
    assert!(xids.len() >= 4, "{} DHCP messages", xids.len());
    xids
}

const VICTIM: [u8; 12] = [10, 0, 2, 15, 0xc3, 0x50, 93, 184, 216, 34, 0, 80];

/// What goes on the wire is a function of the stream seed alone, and the ISN key of the key
/// alone: no amount of observed ids says anything about the key.
#[test]
fn wire_values_are_independent_of_the_isn_key() {
    assert_eq!(wire_xids(&seed(1, 9)), wire_xids(&seed(2, 9)));
    assert_ne!(wire_xids(&seed(1, 9)), wire_xids(&seed(1, 8)));
    let h = |s: &Seed| Rng::new(s).hash(&VICTIM);
    assert_ne!(h(&seed(1, 9)), h(&seed(2, 9)));
    assert_eq!(h(&seed(1, 9)), h(&seed(1, 8)));
    // Port draws and other stream values too.
    let draws = |s: &Seed| {
        let mut r = Rng::new(s);
        (0..64).map(|_| r.next_u64()).collect::<Vec<_>>()
    };
    assert_eq!(draws(&seed(1, 9)), draws(&seed(7, 9)));
}

const C: u64 = 0x2545_f491_4f6c_dd1d;

fn step(mut x: u64) -> u64 {
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    x
}

fn unstep(mut x: u64) -> u64 {
    x ^= (x >> 27) ^ (x >> 54);
    x ^= (x << 25) ^ (x << 50);
    x ^= (x >> 12) ^ (x >> 24) ^ (x >> 36) ^ (x >> 48) ^ (x >> 60);
    x
}

fn inv_mod_2_64(a: u64) -> u64 {
    let mut x = a;
    for _ in 0..6 {
        x = x.wrapping_mul(2u64.wrapping_sub(a.wrapping_mul(x)));
    }
    x
}

/// An `Rng` whose ISN key is `key` (the hash depends on nothing else).
fn hash_with_key(key: (u64, u64)) -> u64 {
    let mut isn_key = [0u8; 16];
    isn_key[..8].copy_from_slice(&key.0.to_le_bytes());
    isn_key[8..].copy_from_slice(&key.1.to_le_bytes());
    Rng::new(&Seed {
        isn_key,
        stream: [0; 32],
    })
    .hash(&VICTIM)
}

/// The review's attack, with a full 64-bit output observed (no search): against xorshift64*
/// this recovers the state, predicts the next output and finds the key among the outputs
/// before. Here the prediction must fail and no candidate key may match.
#[test]
fn stream_inversion_attack_fails() {
    assert_eq!(unstep(step(0x1234_5678_9abc_def1)), 0x1234_5678_9abc_def1);
    let cinv = inv_mod_2_64(C);
    let mut seed = seed(0, 0);
    for (i, b) in seed
        .isn_key
        .iter_mut()
        .chain(seed.stream.iter_mut())
        .enumerate()
    {
        *b = (i as u8).wrapping_mul(97).wrapping_add(13);
    }
    let mut rng = Rng::new(&seed);
    let truth = rng.hash(&VICTIM);
    for _ in 0..50 {
        let o = rng.next_u64();
        let next = rng.next_u64();
        let x = o.wrapping_mul(cinv);
        assert_ne!(step(x).wrapping_mul(C), next, "stream output predicted");
        // The old design's key was two consecutive outputs somewhere before: try a window.
        let mut back = Vec::new();
        let mut y = x;
        for _ in 0..16 {
            back.push(y.wrapping_mul(C));
            y = unstep(y);
        }
        for w in back.windows(2) {
            assert_ne!(hash_with_key((w[1], w[0])), truth, "ISN key recovered");
        }
    }
}

/// The review's proof of concept at full strength, on the real wire: two DHCP transaction
/// ids, a 2^32 search for the hidden half of the first draw, candidates filtered by the
/// second id. Against the new design the true key can never be among the candidates.
#[test]
#[ignore]
fn review_poc_two_dhcp_xids() {
    let cinv = inv_mod_2_64(C);
    let s = seed(0x5a, 0xc3);
    let xids = wire_xids(&s);
    let truth = Rng::new(&s).hash(&VICTIM);
    let (xid1, xid2) = (xids[0], xids[1]);
    let t = std::time::Instant::now();
    let mut cands = Vec::new();
    for low in 0u64..(1 << 32) {
        let x = ((xid1 as u64) << 32 | low).wrapping_mul(cinv);
        let mut y = x;
        for _ in 0..8 {
            y = step(y);
            if (y.wrapping_mul(C) >> 32) as u32 == xid2 {
                cands.push(x);
                break;
            }
        }
    }
    eprintln!("{} candidate states in {:?}", cands.len(), t.elapsed());
    for &x in &cands {
        let mut y = x;
        let mut back = Vec::new();
        for _ in 0..12 {
            y = unstep(y);
            back.push(y.wrapping_mul(C));
        }
        for w in back.windows(2) {
            assert_ne!(hash_with_key((w[1], w[0])), truth, "ISN key recovered");
            assert_ne!(hash_with_key((w[0], w[1])), truth, "ISN key recovered");
        }
    }
}
