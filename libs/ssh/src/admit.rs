//! Which connections a server keeps when a new one arrives (OpenSSH's `MaxStartups`, in
//! spirit): the glue accepts what the kernel queued (a few per loop turn) and asks [`admit`].
//!
//! **Policy: eviction by progress.** Every connection is in a [`Progress`] class:
//! connected (no identification line yet), key exchange (identification received, the
//! client has not yet proved it holds the new keys), authenticating (a packet from the client
//! passed its tag check under the new keys: it did a real X25519), authenticated. When the unauthenticated slots
//! (or all slots) are full, the victim is chosen at random (from the CSPRNG: nobody can
//! predict or target a given connection) within the lowest class present among the
//! unauthenticated connections, and only the first two classes are evictable: a `Connected`
//! one if there is any, else a `KeyExchange` one. `Authenticating` and `Authenticated`
//! connections are never evicted; when every unauthenticated slot is `Authenticating`, the
//! newcomer is refused. Whenever a victim exists the newcomer is admitted (and has its own
//! deadlines, [`crate::Limits`]).
//!
//! **What it means.** Silent, banner-only and canned key-exchange connections (replayed
//! bytes, NEWKEYS included: no cryptography by the attacker) can only displace each other and
//! connections that have not proved their keys yet. A real client is exposed only during its
//! key exchange (tens of milliseconds; longer under TCG), and only if a newcomer arrives in
//! that window while no `Connected` connection exists. Once its first packet under the new
//! keys has verified, nothing a newcomer does evicts it, however slow the login (passphrase
//! prompt, agent confirmation, security-key touch).
//!
//! **What it does not.** An attacker that completes key exchanges — one real X25519 per
//! connection on its side (and an X25519 and an Ed25519 signature on ours) — and then sits in
//! authentication holds the slots until the login grace ends, and newcomers are refused
//! meanwhile: 3 such key exchanges per 30 s fill them, as with stock OpenSSH's
//! `MaxStartups`. Against that only network controls help (a port reachable only from where
//! the owner is: `cargo xtask run --ssh` forwards from 127.0.0.1 only).

use vibe_crypto::rand::CryptoRng;

/// How far a connection got (ordered).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Progress {
    /// Accepted; no identification line yet. A newcomer is here.
    Connected,
    /// Identification received; no packet protected by the new keys yet (NEWKEYS itself is
    /// in the clear and proves nothing).
    KeyExchange,
    /// The client's first packet under the new keys passed its tag check; not authenticated.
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
    // The lowest evictable class present.
    let Some(class) = [Progress::Connected, Progress::KeyExchange]
        .into_iter()
        .find(|c| slots.iter().any(|s| s.progress == *c))
    else {
        return Admit::Refuse;
    };
    let victims = slots.iter().filter(|s| s.progress == class).count();
    let mut r = [0u8; 8];
    rng.fill_bytes(&mut r);
    // The bias of a modulo by at most a handful is negligible here.
    let k = (u64::from_le_bytes(r) % victims as u64) as usize;
    slots
        .iter()
        .enumerate()
        .filter(|(_, s)| s.progress == class)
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
        // No connection without progress: one still in key exchange goes.
        let kex = [s(KeyExchange), s(Authenticating), s(Authenticating)];
        assert_eq!(admit(&kex, 6, 3, &mut rng), Admit::Evict(0));
        // Keys in place everywhere: the newcomer is refused.
        let busy = [s(Authenticating); 3];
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
        let three = [s(KeyExchange), s(Authenticating), s(KeyExchange)];
        let mut seen = [0; 3];
        for _ in 0..300 {
            let Admit::Evict(i) = admit(&three, 6, 3, &mut rng) else {
                panic!()
            };
            seen[i] += 1;
        }
        assert!(seen[0] > 100 && seen[1] == 0 && seen[2] > 100, "{seen:?}");
    }

    /// A simulated connection: when it was accepted and its schedule of progress.
    struct Sim {
        slot: Slot,
        owner: bool,
        start: u64,
    }

    /// The owner's key exchange (from accept to keys in place), ms.
    const OWNER_KEX: u64 = 50;

    /// The owner's progress `t` ms after its accept: identification within one loop turn,
    /// keys after [`OWNER_KEX`], authenticated after `needs`.
    fn owner_progress(t: u64, needs: u64) -> Progress {
        if t >= needs {
            Authenticated
        } else if t >= OWNER_KEX {
            Authenticating
        } else {
            KeyExchange
        }
    }

    /// The reviewer's flood (a plain TCP connection every `gap` ms, never sending anything)
    /// against an owner whose login takes `owner_needs` ms: its login completes whatever the
    /// flood. Over many seeds.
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
                    c.slot.progress = owner_progress(t - c.start, owner_needs);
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

    /// Banner-only (or canned key exchange: see `tests::review::canned_key_exchange_stays_
    /// evictable`, both are `KeyExchange`) holders: an attacker opens 3 connections every 10 s
    /// that never prove they hold keys (each lasts until its 10 s key-exchange deadline). An owner arriving at a random moment evicts one of them and logs in: it is
    /// exposed only if a renewal lands inside its 50 ms key exchange.
    fn banner_holders(seed: u64, owner_needs: u64) -> bool {
        let mut rng = TestRng(seed);
        let mut timing = TestRng(seed ^ 0x5eed);
        let owner_at = 10 * (1 + timing.below(2_900));
        let mut conns: Vec<Sim> = Vec::new();
        let mut owner_in = false;
        let mut t = 0u64;
        while t < 40_000 {
            for c in &mut conns {
                c.slot.progress = if c.owner {
                    owner_progress(t - c.start, owner_needs)
                } else {
                    KeyExchange
                };
            }
            conns.retain(|c| c.owner || (t < c.start + 10_000));
            owner_in |= conns
                .iter()
                .any(|c| c.owner && c.slot.progress == Authenticated);
            let mut arrivals = Vec::new();
            if t.is_multiple_of(10_000) {
                arrivals.extend([false; 3]);
            }
            if t == owner_at {
                arrivals.push(true);
            }
            for owner in arrivals {
                let slots: Vec<Slot> = conns.iter().map(|c| c.slot).collect();
                match admit(&slots, 6, 3, &mut rng) {
                    Admit::Accept => {}
                    Admit::Evict(i) => {
                        if conns[i].owner {
                            return false;
                        }
                        conns.remove(i);
                    }
                    Admit::Refuse => {
                        if owner {
                            return false;
                        }
                        continue;
                    }
                }
                conns.push(Sim {
                    slot: s(Connected),
                    owner,
                    start: t,
                });
            }
            t += 10;
        }
        owner_in
    }

    #[test]
    fn logins_get_past_banner_only_holders() {
        for needs in [400, 4_000] {
            let ok = (0..400).filter(|&seed| banner_holders(seed, needs)).count();
            assert!(ok >= 396, "{needs} ms login got in {ok} times out of 400");
        }
    }

    /// Random arrivals, progress and departures: only `Connected` connections, or
    /// `KeyExchange` ones when no `Connected` exists, are ever evicted (so an authenticated
    /// or authenticating one never is), the newcomer is refused only when every
    /// unauthenticated slot has its keys, the caps hold, no slot leaks.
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
                            match conns[i] {
                                Connected => {}
                                KeyExchange => assert!(!conns.contains(&Connected)),
                                other => panic!("{other:?} evicted"),
                            }
                            conns.remove(i);
                            conns.push(Connected);
                        }
                        Admit::Refuse => {
                            let unauth: Vec<_> =
                                conns.iter().filter(|&&p| p != Authenticated).collect();
                            assert!(conns.len() == 6 || unauth.len() == 3);
                            assert!(unauth.iter().all(|&&p| p == Authenticating));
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
