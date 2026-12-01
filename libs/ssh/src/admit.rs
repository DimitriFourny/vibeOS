//! Which connections a server keeps when a new one arrives (OpenSSH's `MaxStartups`, in
//! spirit): the glue accepts what the kernel queued (a few per loop turn) and asks [`admit`].
//!
//! **Policy: eviction by progress.** Every connection is in a [`Progress`] class:
//! connected (no identification line yet), key exchange, authentication, authenticated. A
//! newcomer has made no progress. When the unauthenticated slots (or all slots) are full:
//! * if some unauthenticated connections have made no progress either, one of *them* is
//!   dropped, chosen at random (from the CSPRNG): a patient attacker cannot predict or target
//!   a given connection;
//! * otherwise every unauthenticated slot is held by a connection that got further than the
//!   newcomer, and the **newcomer** is refused;
//! * an authenticated connection is never dropped, and a connection is never dropped for
//!   one that has got less far.
//!
//! **What it guarantees.** Plain TCP connections (connect, send nothing: no CPU cost to the
//! attacker) can only displace each other: a real client sends its identification line at
//! once, leaves the "connected" class within one loop turn, and then nothing a newcomer does
//! evicts it, however slow its login (passphrase prompt, agent confirmation, security-key
//! touch, TCG). Each phase still has its deadline ([`crate::Limits`]).
//!
//! **What it does not.** Flooding remains possible, as with stock OpenSSH's `MaxStartups`:
//! an attacker that completes key exchanges (real CPU work on both sides per attempt: X25519,
//! an Ed25519 signature) and then sits in authentication holds slots until the login grace
//! ends, and newcomers are refused meanwhile. With 3 unauthenticated slots and a 30 s grace
//! that costs the attacker 3 completed key exchanges per 30 s; against that only network
//! controls help (a port reachable only from where the owner is: `cargo xtask run --ssh`
//! forwards from 127.0.0.1 only).

use vibe_crypto::rand::CryptoRng;

/// How far a connection got (ordered).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Progress {
    /// Accepted; no identification line yet. A newcomer is here.
    Connected,
    /// Identification received; the first key exchange is not finished.
    KeyExchange,
    /// Keys in place; not authenticated.
    Authenticating,
    Authenticated,
}

/// One connection, as the policy sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot {
    pub progress: Progress,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admit {
    /// Room for the newcomer.
    Accept,
    /// Drop the connection at this index, then accept.
    Evict(usize),
    /// Close the newcomer.
    Refuse,
}

pub fn admit(
    slots: &[Slot],
    max_total: usize,
    max_unauth: usize,
    rng: &mut impl CryptoRng,
) -> Admit {
    let unauth = slots
        .iter()
        .filter(|s| s.progress != Progress::Authenticated)
        .count();
    if slots.len() < max_total && unauth < max_unauth {
        return Admit::Accept;
    }
    // Only connections that have made no more progress than the newcomer (none) may go.
    let victims = slots
        .iter()
        .filter(|s| s.progress == Progress::Connected)
        .count();
    if victims == 0 {
        return Admit::Refuse;
    }
    let mut r = [0u8; 8];
    rng.fill_bytes(&mut r);
    // The bias of a modulo by at most a handful is negligible here.
    let k = (u64::from_le_bytes(r) % victims as u64) as usize;
    slots
        .iter()
        .enumerate()
        .filter(|(_, s)| s.progress == Progress::Connected)
        .nth(k)
        .map_or(Admit::Refuse, |(i, _)| Admit::Evict(i))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::TestRng;
    use Progress::*;
    use alloc::vec::Vec;

    fn s(progress: Progress) -> Slot {
        Slot { progress }
    }

    #[test]
    fn rules() {
        let mut rng = TestRng(1);
        assert_eq!(admit(&[], 6, 3, &mut rng), Admit::Accept);
        assert_eq!(
            admit(&[s(Connected), s(KeyExchange)], 6, 3, &mut rng),
            Admit::Accept
        );
        // Full: only the connection with no progress may go.
        let full = [
            s(KeyExchange),
            s(Authenticated),
            s(Connected),
            s(Authenticating),
        ];
        for _ in 0..20 {
            assert_eq!(admit(&full, 6, 3, &mut rng), Admit::Evict(2));
        }
        // Everyone got further than a newcomer: the newcomer is refused.
        let busy = [s(KeyExchange), s(Authenticating), s(Authenticating)];
        assert_eq!(admit(&busy, 6, 3, &mut rng), Admit::Refuse);
        assert_eq!(admit(&[s(Authenticated); 6], 6, 3, &mut rng), Admit::Refuse);
        // All slots taken, unauthenticated cap not reached: still progress-based.
        let all = [
            s(Authenticated),
            s(Authenticated),
            s(Authenticated),
            s(Authenticated),
            s(Connected),
            s(KeyExchange),
        ];
        assert_eq!(admit(&all, 6, 3, &mut rng), Admit::Evict(4));
        // The choice among equals is spread.
        let three = [s(Connected); 3];
        let mut seen = [0; 3];
        for _ in 0..300 {
            let Admit::Evict(i) = admit(&three, 6, 3, &mut rng) else {
                panic!()
            };
            seen[i] += 1;
        }
        assert!(seen.iter().all(|&n| n > 50), "{seen:?}");
    }

    /// A simulated connection: when it was accepted and its schedule of progress.
    struct Sim {
        slot: Slot,
        owner: bool,
        start: u64,
    }

    /// The reviewer's flood (a plain TCP connection every `gap` ms, never sending anything)
    /// against an owner whose login takes `owner_needs` ms: the owner's identification line
    /// arrives within one loop turn (here: before the next arrival), its login completes
    /// whatever the flood. Over many seeds.
    fn flood(seed: u64, gap: u64, owner_needs: u64) -> bool {
        let mut rng = TestRng(seed);
        let mut conns: Vec<Sim> = Vec::new();
        let owner_at = 1_000u64;
        let mut t = 0u64;
        let mut owner_in = false;
        while t < owner_at + owner_needs + 2_000 {
            // Progress and deadlines first (the identification deadline of 5 s).
            for c in &mut conns {
                if c.owner {
                    c.slot.progress = if t >= c.start + owner_needs {
                        Authenticated
                    } else {
                        Authenticating
                    };
                }
            }
            conns.retain(|c| c.owner || t < c.start + 5_000);
            owner_in |= conns
                .iter()
                .any(|c| c.owner && c.slot.progress == Authenticated);
            let slots: Vec<Slot> = conns.iter().map(|c| c.slot).collect();
            match admit(&slots, 6, 3, &mut rng) {
                Admit::Accept => {}
                Admit::Evict(i) => {
                    assert!(!conns[i].owner, "the owner was evicted at {t}");
                    conns.remove(i);
                }
                Admit::Refuse => {
                    t += gap;
                    continue;
                }
            }
            conns.push(Sim {
                slot: s(Connected),
                owner: t == owner_at,
                start: t,
            });
            t += gap;
        }
        owner_in
    }

    #[test]
    fn slow_logins_survive_a_connection_flood() {
        for seed in 0..200 {
            assert!(flood(seed, 100, 400), "400 ms login, seed {seed}");
            assert!(flood(seed, 100, 4_000), "4 s login, seed {seed}");
            assert!(flood(seed, 10, 2_000), "100/s flood, seed {seed}");
        }
    }

    /// Random arrivals, progress and departures: an authenticated connection is never
    /// evicted, the caps hold, and the set never holds more than it was given (no leak).
    #[test]
    fn property_authenticated_never_evicted_and_no_leak() {
        let mut rng = TestRng(77);
        let mut pick = TestRng(78);
        let mut conns: Vec<Progress> = Vec::new();
        for _ in 0..100_000 {
            match pick.below(4) {
                0 => {
                    let slots: Vec<Slot> = conns.iter().map(|&p| s(p)).collect();
                    match admit(&slots, 6, 3, &mut rng) {
                        Admit::Accept => conns.push(Connected),
                        Admit::Evict(i) => {
                            assert_eq!(conns[i], Connected);
                            conns.remove(i);
                            conns.push(Connected);
                        }
                        Admit::Refuse => {
                            let unauth: Vec<_> =
                                conns.iter().filter(|&&p| p != Authenticated).collect();
                            assert!(conns.len() == 6 || unauth.len() == 3);
                            assert!(!conns.contains(&Connected));
                        }
                    }
                }
                1 if !conns.is_empty() => {
                    let i = pick.below(conns.len() as u64) as usize;
                    conns[i] = match conns[i] {
                        Connected => KeyExchange,
                        KeyExchange => Authenticating,
                        _ => Authenticated,
                    };
                    // Authenticating beyond the total is fine; the cap is for newcomers.
                }
                2 if !conns.is_empty() => {
                    let i = pick.below(conns.len() as u64) as usize;
                    conns.remove(i);
                }
                _ => {}
            }
            assert!(conns.len() <= 6);
            assert!(conns.iter().filter(|&&p| p != Authenticated).count() <= 3);
        }
    }
}
