//! DHCPv4 client (RFC 2131 / 2132): DISCOVER → OFFER → REQUEST → ACK, renewal at T1
//! (unicast to the server), rebinding at T2 (broadcast), expiry, NAK handling.
//!
//! Retransmissions back off exponentially (1 s, 2 s, 4 s ... capped at 32 s) with a little
//! jitter; once bound, the only timer is T1 (hours with typical leases), so a configured,
//! idle interface takes no wakeups.

use alloc::vec::Vec;

use crate::addr::{Ipv4Addr, MacAddr};
use crate::rng::Rng;
use crate::wire::{be32, put16, put32};

pub const SERVER_PORT: u16 = 67;
pub const CLIENT_PORT: u16 = 68;

const S: u64 = 1_000_000_000;
const MAGIC: u32 = 0x6382_5363;
const FIXED_LEN: usize = 240;

const DISCOVER: u8 = 1;
const OFFER: u8 = 2;
const REQUEST: u8 = 3;
const ACK: u8 = 5;
const NAK: u8 = 6;

const OPT_PAD: u8 = 0;
const OPT_SUBNET: u8 = 1;
const OPT_ROUTER: u8 = 3;
const OPT_DNS: u8 = 6;
const OPT_HOSTNAME: u8 = 12;
const OPT_REQUESTED_IP: u8 = 50;
const OPT_LEASE: u8 = 51;
const OPT_MSG_TYPE: u8 = 53;
const OPT_SERVER_ID: u8 = 54;
const OPT_PARAMS: u8 = 55;
const OPT_MAX_SIZE: u8 = 57;
const OPT_T1: u8 = 58;
const OPT_T2: u8 = 59;
const OPT_CLIENT_ID: u8 = 61;
const OPT_END: u8 = 255;

pub const MAX_DNS: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Init,
    Selecting,
    Requesting,
    Bound,
    Renewing,
    Rebinding,
    /// Not running (static configuration, or no link).
    Stopped,
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            State::Init => "init",
            State::Selecting => "selecting",
            State::Requesting => "requesting",
            State::Bound => "bound",
            State::Renewing => "renewing",
            State::Rebinding => "rebinding",
            State::Stopped => "stopped",
        }
    }
}

/// What the server gave us.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lease {
    pub addr: Ipv4Addr,
    pub prefix: u8,
    pub router: Option<Ipv4Addr>,
    pub dns: [Option<Ipv4Addr>; MAX_DNS],
    pub server: Ipv4Addr,
    /// Lease duration in seconds (`u32::MAX` = infinite).
    pub lease_secs: u32,
    pub t1_at: u64,
    pub t2_at: u64,
    pub expires_at: u64,
}

/// A message to send: UDP payload and destination (`BROADCAST` or the server's unicast
/// address while renewing).
pub struct Outgoing {
    pub dst: Ipv4Addr,
    pub payload: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    None,
    /// A new or renewed lease: (re)configure the interface.
    Bound(Lease),
    /// The lease ended (expired or NAKed): unconfigure.
    Lost,
}

pub struct Client {
    pub state: State,
    mac: MacAddr,
    xid: u32,
    tries: u32,
    retry_at: Option<u64>,
    /// Time the current exchange started (`secs` field).
    started: u64,
    offer: Option<(Ipv4Addr, Ipv4Addr)>,
    pub lease: Option<Lease>,
}

/// Parsed message (only what we use).
struct Msg {
    op: u8,
    xid: u32,
    yiaddr: Ipv4Addr,
    chaddr: [u8; 6],
    kind: u8,
    server: Option<Ipv4Addr>,
    subnet: Option<Ipv4Addr>,
    router: Option<Ipv4Addr>,
    dns: [Option<Ipv4Addr>; MAX_DNS],
    lease: Option<u32>,
    t1: Option<u32>,
    t2: Option<u32>,
}

fn ip_at(b: &[u8], i: usize) -> Ipv4Addr {
    Ipv4Addr([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

fn parse(b: &[u8]) -> Option<Msg> {
    if b.len() < FIXED_LEN || be32(b, 236) != MAGIC || b[1] != 1 || b[2] != 6 {
        return None;
    }
    let mut chaddr = [0u8; 6];
    chaddr.copy_from_slice(&b[28..34]);
    let mut m = Msg {
        op: b[0],
        xid: be32(b, 4),
        yiaddr: ip_at(b, 16),
        chaddr,
        kind: 0,
        server: None,
        subnet: None,
        router: None,
        dns: [None; MAX_DNS],
        lease: None,
        t1: None,
        t2: None,
    };
    let mut o = &b[FIXED_LEN..];
    while let Some(&code) = o.first() {
        match code {
            OPT_PAD => {
                o = &o[1..];
                continue;
            }
            OPT_END => break,
            _ => {}
        }
        let Some(&len) = o.get(1) else { break };
        let len = len as usize;
        let Some(v) = o.get(2..2 + len) else { break };
        let ip = (len >= 4).then(|| ip_at(v, 0));
        let u32v = (len == 4).then(|| be32(v, 0));
        match code {
            OPT_MSG_TYPE if len == 1 => m.kind = v[0],
            OPT_SERVER_ID if len == 4 => m.server = ip,
            OPT_SUBNET if len == 4 => m.subnet = ip,
            OPT_ROUTER => m.router = ip,
            OPT_DNS => {
                for (i, slot) in m.dns.iter_mut().enumerate() {
                    if len >= 4 * (i + 1) {
                        *slot = Some(ip_at(v, 4 * i));
                    }
                }
            }
            OPT_LEASE => m.lease = u32v,
            OPT_T1 => m.t1 = u32v,
            OPT_T2 => m.t2 = u32v,
            _ => {}
        }
        o = &o[2 + len..];
    }
    Some(m)
}

impl Client {
    pub fn new(mac: MacAddr) -> Self {
        Client {
            state: State::Stopped,
            mac,
            xid: 0,
            tries: 0,
            retry_at: None,
            started: 0,
            offer: None,
            lease: None,
        }
    }

    /// (Re)starts from scratch: DISCOVER now.
    pub fn start(&mut self, now: u64, rng: &mut Rng) {
        self.state = State::Init;
        self.lease = None;
        self.offer = None;
        self.new_exchange(now, rng);
    }

    /// The link came back: renew the lease we have (if any) right away.
    pub fn link_up(&mut self, now: u64, rng: &mut Rng) {
        match self.state {
            State::Stopped => {}
            State::Bound | State::Renewing | State::Rebinding => {
                self.state = State::Renewing;
                self.new_exchange(now, rng);
            }
            _ => self.start(now, rng),
        }
    }

    pub fn stop(&mut self) {
        self.state = State::Stopped;
        self.retry_at = None;
    }

    fn new_exchange(&mut self, now: u64, rng: &mut Rng) {
        self.xid = rng.next_u32();
        self.tries = 0;
        self.started = now;
        self.retry_at = Some(now);
    }

    pub fn next_deadline(&self) -> Option<u64> {
        if self.state == State::Stopped {
            return None;
        }
        self.retry_at
    }

    /// Backoff for the next retransmission (RFC 2131 4.1: 4 s doubling up to 64 s with ±1 s;
    /// we start at 1 s so a lost first packet does not cost seconds of boot).
    fn backoff(&self, rng: &mut Rng) -> u64 {
        // `tries` counts the message just sent (>= 1).
        let base = S << self.tries.saturating_sub(1).min(5);
        base + rng.below(S / 4)
    }

    /// Timer work: returns a message to send when one is due.
    pub fn poll(&mut self, now: u64, rng: &mut Rng) -> (Option<Outgoing>, Event) {
        let Some(at) = self.retry_at else {
            return (None, Event::None);
        };
        if now < at {
            return (None, Event::None);
        }
        // Lease timers first.
        if let Some(l) = self.lease {
            if now >= l.expires_at {
                self.start(now, rng);
                return (Some(self.message(DISCOVER, now)), Event::Lost);
            }
            if self.state == State::Bound && now >= l.t1_at {
                self.state = State::Renewing;
                self.new_exchange(now, rng);
            }
            if self.state == State::Renewing && now >= l.t2_at {
                self.state = State::Rebinding;
                self.new_exchange(now, rng);
            }
        }
        let msg = match self.state {
            State::Init | State::Selecting => {
                self.state = State::Selecting;
                Some(self.message(DISCOVER, now))
            }
            State::Requesting => {
                if self.tries >= 4 {
                    // The server went silent after offering: start over.
                    self.start(now, rng);
                    Some(self.message(DISCOVER, now))
                } else {
                    Some(self.message(REQUEST, now))
                }
            }
            State::Renewing | State::Rebinding => Some(self.message(REQUEST, now)),
            State::Bound | State::Stopped => None,
        };
        self.tries += 1;
        self.retry_at = match (self.state, self.lease) {
            (State::Bound, Some(l)) => Some(l.t1_at),
            // RFC 2131 4.4.5: retry at half the remaining time, at least a minute apart, but
            // never past the next stage.
            (State::Renewing, Some(l)) => Some(retry_before(now, l.t2_at)),
            (State::Rebinding, Some(l)) => Some(retry_before(now, l.expires_at)),
            _ => Some(now + self.backoff(rng)),
        };
        (msg, Event::None)
    }

    /// Handles a message received on the client port.
    pub fn input(&mut self, payload: &[u8], now: u64) -> (Option<Outgoing>, Event) {
        let Some(m) = parse(payload) else {
            return (None, Event::None);
        };
        if m.op != 2 || m.xid != self.xid || m.chaddr != self.mac.0 {
            return (None, Event::None);
        }
        match (self.state, m.kind) {
            (State::Selecting, OFFER) => {
                let Some(server) = m.server else {
                    return (None, Event::None);
                };
                if !m.yiaddr.is_unicast() {
                    return (None, Event::None);
                }
                self.offer = Some((m.yiaddr, server));
                self.state = State::Requesting;
                self.tries = 1;
                self.retry_at = Some(now + S);
                (Some(self.message(REQUEST, now)), Event::None)
            }
            (State::Requesting | State::Renewing | State::Rebinding, ACK) => {
                if !m.yiaddr.is_unicast() {
                    return (None, Event::None);
                }
                let secs = m.lease.unwrap_or(3600).max(10);
                let at = |s: u64| now.saturating_add(s.saturating_mul(S));
                let (t1, t2) = if secs == u32::MAX {
                    (u64::MAX, u64::MAX)
                } else {
                    let s = secs as u64;
                    let t1 = m.t1.map_or(s / 2, |v| v as u64).min(s);
                    let t2 = m.t2.map_or(s * 7 / 8, |v| v as u64).clamp(t1, s);
                    (at(t1), at(t2))
                };
                let prefix = m
                    .subnet
                    .and_then(|s| s.mask_prefix())
                    .unwrap_or(24)
                    .clamp(1, 30);
                let server = m
                    .server
                    .or(self.offer.map(|o| o.1))
                    .unwrap_or(Ipv4Addr::BROADCAST);
                let lease = Lease {
                    addr: m.yiaddr,
                    prefix,
                    router: m.router.filter(|r| r.is_unicast()),
                    dns: m.dns.map(|d| d.filter(|a| a.is_unicast())),
                    server,
                    lease_secs: secs,
                    t1_at: t1,
                    t2_at: t2,
                    expires_at: if secs == u32::MAX {
                        u64::MAX
                    } else {
                        at(secs as u64)
                    },
                };
                self.lease = Some(lease);
                self.state = State::Bound;
                self.retry_at = Some(lease.t1_at);
                (None, Event::Bound(lease))
            }
            (State::Requesting | State::Renewing | State::Rebinding, NAK) => {
                let had = self.lease.is_some();
                self.state = State::Init;
                self.lease = None;
                self.offer = None;
                self.retry_at = Some(now);
                (None, if had { Event::Lost } else { Event::None })
            }
            _ => (None, Event::None),
        }
    }

    fn message(&self, kind: u8, now: u64) -> Outgoing {
        let mut b = Vec::with_capacity(FIXED_LEN + 64);
        b.resize(FIXED_LEN, 0);
        b[0] = 1; // BOOTREQUEST
        b[1] = 1;
        b[2] = 6;
        put32(&mut b, 4, self.xid);
        let secs = ((now.saturating_sub(self.started)) / S).min(0xffff) as u16;
        put16(&mut b, 8, secs);
        let renewing = matches!(self.state, State::Renewing | State::Rebinding);
        if renewing && let Some(l) = self.lease {
            b[12..16].copy_from_slice(&l.addr.0); // ciaddr
        } else {
            put16(&mut b, 10, 0x8000); // reply by broadcast: we have no address yet
        }
        b[28..34].copy_from_slice(&self.mac.0);
        put32(&mut b, 236, MAGIC);
        b.extend_from_slice(&[OPT_MSG_TYPE, 1, kind]);
        b.extend_from_slice(&[OPT_CLIENT_ID, 7, 1]);
        b.extend_from_slice(&self.mac.0);
        if kind == REQUEST
            && self.state == State::Requesting
            && let Some((addr, server)) = self.offer
        {
            b.extend_from_slice(&[OPT_REQUESTED_IP, 4]);
            b.extend_from_slice(&addr.0);
            b.extend_from_slice(&[OPT_SERVER_ID, 4]);
            b.extend_from_slice(&server.0);
        }
        b.extend_from_slice(&[OPT_MAX_SIZE, 2, 0x05, 0xdc]);
        b.extend_from_slice(&[OPT_HOSTNAME, 6]);
        b.extend_from_slice(b"vibeos");
        b.extend_from_slice(&[
            OPT_PARAMS, 5, OPT_SUBNET, OPT_ROUTER, OPT_DNS, OPT_LEASE, OPT_T1,
        ]);
        b.push(OPT_END);
        // Some servers ignore BOOTP messages shorter than 300 bytes.
        if b.len() < 300 {
            b.resize(300, 0);
        }
        let dst = match (self.state, self.lease) {
            (State::Renewing, Some(l)) if l.server.is_unicast() => l.server,
            _ => Ipv4Addr::BROADCAST,
        };
        Outgoing { dst, payload: b }
    }
}

fn retry_before(now: u64, limit: u64) -> u64 {
    let left = limit.saturating_sub(now);
    (now + (left / 2).max(60 * S)).min(limit).max(now + S / 10)
}

/// Builds a server reply (used by tests to play the DHCP server).
#[allow(clippy::too_many_arguments)]
pub fn server_reply(
    request: &[u8],
    kind: u8,
    yiaddr: Ipv4Addr,
    server: Ipv4Addr,
    mask: Ipv4Addr,
    router: Ipv4Addr,
    dns: Ipv4Addr,
    lease_secs: u32,
) -> Option<Vec<u8>> {
    let r = parse(request)?;
    if r.op != 1 {
        return None;
    }
    let mut b = alloc::vec![0u8; FIXED_LEN];
    b[0] = 2;
    b[1] = 1;
    b[2] = 6;
    put32(&mut b, 4, r.xid);
    b[16..20].copy_from_slice(&yiaddr.0);
    b[28..34].copy_from_slice(&r.chaddr);
    put32(&mut b, 236, MAGIC);
    b.extend_from_slice(&[OPT_MSG_TYPE, 1, kind]);
    b.extend_from_slice(&[OPT_SERVER_ID, 4]);
    b.extend_from_slice(&server.0);
    b.extend_from_slice(&[OPT_SUBNET, 4]);
    b.extend_from_slice(&mask.0);
    b.extend_from_slice(&[OPT_ROUTER, 4]);
    b.extend_from_slice(&router.0);
    b.extend_from_slice(&[OPT_DNS, 4]);
    b.extend_from_slice(&dns.0);
    b.extend_from_slice(&[OPT_LEASE, 4]);
    b.extend_from_slice(&lease_secs.to_be_bytes());
    b.push(OPT_END);
    Some(b)
}

/// Message type of a client message (tests).
pub fn message_type(b: &[u8]) -> Option<u8> {
    parse(b).map(|m| m.kind)
}

pub mod kind {
    pub const DISCOVER: u8 = super::DISCOVER;
    pub const OFFER: u8 = super::OFFER;
    pub const REQUEST: u8 = super::REQUEST;
    pub const ACK: u8 = super::ACK;
    pub const NAK: u8 = super::NAK;
}
