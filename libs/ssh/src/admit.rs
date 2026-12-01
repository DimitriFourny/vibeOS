//! Which connections a server keeps when a new one arrives (OpenSSH's `MaxStartups`, in
//! spirit): the glue always accepts what the kernel queued, then asks [`admit`].
//!
//! Policy: a newcomer always gets a slot unless every slot holds an *authenticated*
//! connection. When the unauthenticated slots (or all slots) are full, the oldest
//! unauthenticated connection is dropped. Authenticated connections are never dropped for a
//! newcomer.
//!
//! Why oldest first: a real login takes well under a second, so the connection that has
//! been unauthenticated the longest is the least likely to be one; silent connections cannot
//! lock the owner out (each newcomer pushes the oldest out, and the per-phase deadlines of
//! [`crate::Limits`] end them anyway). To evict a real login, an attacker has to open
//! `max_unauth` connections during it — which, behind a loopback-only port forward, only
//! someone on the owner's machine can do. Random early drop would spread the risk instead
//! (and could hit the owner's connection even under a slow trickle); the deterministic rule
//! is simpler to reason about and to test.

/// One connection, as the policy sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot {
    pub authenticated: bool,
    /// When it was accepted (ms).
    pub since_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admit {
    /// Room for the newcomer.
    Accept,
    /// Drop the connection at this index, then accept.
    Evict(usize),
    /// Every slot is authenticated: close the newcomer.
    Refuse,
}

pub fn admit(slots: &[Slot], max_total: usize, max_unauth: usize) -> Admit {
    let unauth = slots.iter().filter(|s| !s.authenticated).count();
    if slots.len() < max_total && unauth < max_unauth {
        return Admit::Accept;
    }
    slots
        .iter()
        .enumerate()
        .filter(|(_, s)| !s.authenticated)
        .min_by_key(|(_, s)| s.since_ms)
        .map_or(Admit::Refuse, |(i, _)| Admit::Evict(i))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    fn s(authenticated: bool, since_ms: u64) -> Slot {
        Slot {
            authenticated,
            since_ms,
        }
    }

    #[test]
    fn newcomers_push_out_the_oldest_unauthenticated() {
        assert_eq!(admit(&[], 6, 3), Admit::Accept);
        assert_eq!(admit(&[s(false, 5), s(false, 1)], 6, 3), Admit::Accept);
        assert_eq!(
            admit(&[s(false, 5), s(true, 0), s(false, 1), s(false, 9)], 6, 3),
            Admit::Evict(2)
        );
        // All slots taken: an unauthenticated one goes even under the unauthenticated cap.
        let full = [
            s(true, 0),
            s(true, 1),
            s(true, 2),
            s(true, 3),
            s(false, 8),
            s(false, 4),
        ];
        assert_eq!(admit(&full, 6, 3), Admit::Evict(5));
        assert_eq!(admit(&[s(true, 0); 6], 6, 3), Admit::Refuse);
    }

    /// Silent connections arriving one after the other never keep the owner out: the
    /// owner's connection, once accepted, survives until `max_unauth` newer ones arrive.
    #[test]
    fn silent_flood_does_not_lock_the_owner_out() {
        let mut conns: Vec<(Slot, bool)> = Vec::new(); // (slot, is the owner)
        for t in 0..100u64 {
            let slots: Vec<Slot> = conns.iter().map(|c| c.0).collect();
            match admit(&slots, 6, 3) {
                Admit::Accept => {}
                Admit::Evict(i) => {
                    assert!(!conns[i].1, "the owner was dropped at {t}");
                    conns.remove(i);
                }
                Admit::Refuse => panic!("refused"),
            }
            let owner = t == 50;
            conns.push((s(false, t), owner));
            if t == 51 {
                // The owner authenticated before more than two newcomers arrived.
                for c in &mut conns {
                    if c.1 {
                        c.0.authenticated = true;
                    }
                }
            }
        }
        assert!(conns.iter().any(|c| c.1 && c.0.authenticated));
    }
}
