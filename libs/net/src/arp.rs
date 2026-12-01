//! The neighbour (ARP) cache: bounded, entries expire, resolution retries are rate-limited.
//!
//! Expiry is lazy (checked on lookup), so a cache full of entries arms no timer. Only an
//! unanswered request does: it is retried [`RETRY`] apart up to [`MAX_TRIES`] times, then the
//! address is marked failed for [`FAIL_HOLD`] (packets for it are dropped meanwhile; TCP's
//! own retransmissions try again later).

use alloc::vec::Vec;

use crate::addr::{Ipv4Addr, MacAddr};

const S: u64 = 1_000_000_000;
/// How long a learned mapping is trusted.
pub const REACHABLE: u64 = 60 * S;
pub const RETRY: u64 = S;
pub const MAX_TRIES: u32 = 3;
pub const FAIL_HOLD: u64 = 3 * S;
pub const MAX_ENTRIES: usize = 64;
const MAX_PENDING: usize = 32;

#[derive(Clone, Copy, Debug)]
struct Entry {
    ip: Ipv4Addr,
    mac: MacAddr,
    expires: u64,
}

#[derive(Clone, Copy, Debug)]
struct Pending {
    ip: Ipv4Addr,
    /// When the next request may go out (or, once failed, when the failure is forgotten).
    next: u64,
    tries: u32,
    /// The failure was reported by [`Cache::take_failures`].
    reported: bool,
}

#[derive(Default)]
pub struct Cache {
    entries: Vec<Entry>,
    pending: Vec<Pending>,
}

/// What to do about an unresolved address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolve {
    Known(MacAddr),
    /// Send a request now.
    Request,
    /// A request is outstanding: wait.
    Wait,
    /// Resolution failed recently: drop the packet.
    Failed,
}

impl Cache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn lookup(&mut self, ip: Ipv4Addr, now: u64) -> Option<MacAddr> {
        let i = self.entries.iter().position(|e| e.ip == ip)?;
        if now >= self.entries[i].expires {
            self.entries.swap_remove(i);
            return None;
        }
        Some(self.entries[i].mac)
    }

    /// Records a mapping (answer, or a request from a neighbour). Returns true if `ip` was
    /// being resolved (queued packets can go now).
    pub fn insert(&mut self, ip: Ipv4Addr, mac: MacAddr, now: u64) -> bool {
        if !mac.is_unicast() || !ip.is_unicast() {
            return false;
        }
        let expires = now + REACHABLE;
        match self.entries.iter_mut().find(|e| e.ip == ip) {
            Some(e) => {
                e.mac = mac;
                e.expires = expires;
            }
            None => {
                if self.entries.len() >= MAX_ENTRIES {
                    // Evict the entry closest to expiry.
                    if let Some(i) =
                        (0..self.entries.len()).min_by_key(|&i| self.entries[i].expires)
                    {
                        self.entries.swap_remove(i);
                    }
                }
                if self.entries.try_reserve(1).is_ok() {
                    self.entries.push(Entry { ip, mac, expires });
                }
            }
        }
        let was = self.pending.iter().position(|p| p.ip == ip);
        if let Some(i) = was {
            self.pending.swap_remove(i);
        }
        was.is_some()
    }

    /// Refreshes an existing entry only (gratuitous traffic must not fill the cache).
    pub fn refresh(&mut self, ip: Ipv4Addr, mac: MacAddr, now: u64) -> bool {
        if self.entries.iter().any(|e| e.ip == ip) || self.pending.iter().any(|p| p.ip == ip) {
            self.insert(ip, mac, now)
        } else {
            false
        }
    }

    /// Decides what to do to reach `ip`.
    pub fn resolve(&mut self, ip: Ipv4Addr, now: u64) -> Resolve {
        if let Some(m) = self.lookup(ip, now) {
            return Resolve::Known(m);
        }
        if let Some(p) = self.pending.iter_mut().find(|p| p.ip == ip) {
            if p.tries >= MAX_TRIES {
                if now < p.next.saturating_sub(FAIL_HOLD) {
                    return Resolve::Wait; // the last request may still be answered
                }
                if now < p.next {
                    return Resolve::Failed;
                }
                p.tries = 0; // failure forgotten: try again
                p.reported = false;
            }
            if now >= p.next {
                p.tries += 1;
                p.next = now
                    + if p.tries >= MAX_TRIES {
                        RETRY + FAIL_HOLD
                    } else {
                        RETRY
                    };
                return Resolve::Request;
            }
            return Resolve::Wait;
        }
        if self.pending.len() >= MAX_PENDING {
            self.pending.remove(0);
        }
        if self.pending.try_reserve(1).is_err() {
            return Resolve::Failed;
        }
        self.pending.push(Pending {
            ip,
            next: now + RETRY,
            tries: 1,
            reported: false,
        });
        Resolve::Request
    }

    /// True if resolving `ip` has failed (all tries unanswered).
    pub fn failed(&self, ip: Ipv4Addr, now: u64) -> bool {
        self.pending
            .iter()
            .any(|p| p.ip == ip && p.tries >= MAX_TRIES && now >= p.next.saturating_sub(FAIL_HOLD))
    }

    /// Earliest retry of an outstanding request.
    pub fn next_deadline(&self) -> Option<u64> {
        self.pending
            .iter()
            .filter_map(|p| {
                if p.tries < MAX_TRIES {
                    Some(p.next)
                } else if !p.reported {
                    Some(p.next.saturating_sub(FAIL_HOLD)) // when the failure becomes final
                } else {
                    None
                }
            })
            .min()
    }

    /// Addresses whose resolution just failed (each reported once).
    pub fn take_failures(&mut self, now: u64, out: &mut Vec<Ipv4Addr>) {
        for p in self.pending.iter_mut() {
            if p.tries >= MAX_TRIES && !p.reported && now >= p.next.saturating_sub(FAIL_HOLD) {
                p.reported = true;
                out.push(p.ip);
            }
        }
    }

    /// Outstanding requests whose retry is due.
    pub fn due(&self, now: u64, out: &mut Vec<Ipv4Addr>) {
        out.extend(
            self.pending
                .iter()
                .filter(|p| p.tries < MAX_TRIES && now >= p.next)
                .map(|p| p.ip),
        );
    }

    /// Stops resolving `ip` (nothing waits for it any more).
    pub fn forget(&mut self, ip: Ipv4Addr) {
        self.pending.retain(|p| p.ip != ip);
    }

    /// Addresses still being resolved (requests outstanding).
    pub fn is_pending(&self, ip: Ipv4Addr) -> bool {
        self.pending
            .iter()
            .any(|p| p.ip == ip && p.tries < MAX_TRIES)
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.pending.clear();
    }
}
