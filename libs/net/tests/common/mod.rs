//! Test harness: stacks wired together through a virtual Ethernet segment with a fake clock
//! and a seeded impairment model (loss, duplication, reordering, delay).
#![allow(dead_code)]

use vibe_net::wire::{eth, ipv4, tcp as wtcp};
use vibe_net::*;

pub const MS: u64 = 1_000_000;
pub const S: u64 = 1_000_000_000;

pub fn mac(n: u8) -> MacAddr {
    MacAddr([0x02, 0, 0, 0, 0, n])
}

pub fn ip(n: u8) -> Ipv4Addr {
    Ipv4Addr::new(10, 0, 0, n)
}

pub fn sa(n: u8, port: u16) -> SocketAddr {
    SocketAddr::v4(ip(n), port)
}

/// Collects frames a stack transmits; `cap` bounds frames per `process` (a full device).
pub struct VLink {
    pub out: Vec<Vec<u8>>,
    buf: Vec<u8>,
    pub cap: usize,
}

impl VLink {
    pub fn new() -> Self {
        Self {
            out: Vec::new(),
            buf: vec![0; eth::MAX_FRAME],
            cap: usize::MAX,
        }
    }
}

impl Link for VLink {
    fn tx_buffer(&mut self) -> Option<&mut [u8]> {
        if self.out.len() >= self.cap {
            return None;
        }
        Some(&mut self.buf)
    }
    fn commit(&mut self, len: usize) {
        assert!(
            (60..=eth::MAX_FRAME).contains(&len),
            "bad frame length {len}"
        );
        self.out.push(self.buf[..len].to_vec());
    }
}

pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    pub fn chance(&mut self, per_mille: u32) -> bool {
        self.below(1000) < per_mille as u64
    }
}

#[derive(Clone, Copy, Default)]
pub struct Impair {
    /// Per mille.
    pub loss: u32,
    pub dup: u32,
    pub reorder: u32,
    pub delay: u64,
    /// Extra random delay up to this for reordered frames.
    pub jitter: u64,
}

pub struct Host {
    pub stack: Stack,
    pub link: VLink,
    pub mac: MacAddr,
}

pub type Filter = Box<dyn FnMut(u64, usize, &[u8]) -> bool>;

/// A frame in flight to host `to`.
struct Flight {
    at: u64,
    seq: u64,
    to: usize,
    frame: Vec<u8>,
}

pub struct Net {
    pub now: u64,
    pub hosts: Vec<Host>,
    flights: Vec<Flight>,
    seq: u64,
    pub rng: Rng,
    pub impair: Impair,
    /// Every frame put on the wire: (time, from host, frame).
    pub log: Vec<(u64, usize, Vec<u8>)>,
    pub keep_log: bool,
    /// Drop filter: return true to drop (time, from, frame).
    pub filter: Option<Filter>,
    /// Frames for MACs not among the hosts (e.g. a fake DHCP server) land here.
    pub foreign: Vec<Vec<u8>>,
    last_now: u64,
    same_time_steps: u32,
    /// `step` returns right after a frame reached `foreign` (a scripted peer handles it at
    /// the time it was sent).
    pub stop_on_foreign: bool,
}

pub fn config(n: u8) -> Config {
    Config {
        mac: Some(mac(n)),
        ..Config::default()
    }
}

/// A deterministic stack seed for simulations (the kernel draws real ones from its CSPRNG):
/// both parts expanded from `x` with SplitMix64.
pub fn seed(x: u64) -> vibe_net::rng::Seed {
    let mut s = x;
    let mut next = || {
        s = s.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = s;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    };
    let mut seed = vibe_net::rng::Seed {
        isn_key: [0; 16],
        stream: [0; 32],
    };
    for c in seed.isn_key.chunks_mut(8).chain(seed.stream.chunks_mut(8)) {
        c.copy_from_slice(&next().to_le_bytes());
    }
    seed
}

impl Net {
    /// `n` hosts 10.0.0.1.. on one /24, static addresses, seeded.
    pub fn new(n: usize, seed: u64) -> Net {
        Self::with(n, seed, |_, _| {})
    }

    pub fn with(n: usize, seed: u64, mut tweak: impl FnMut(usize, &mut Config)) -> Net {
        let mut hosts = Vec::new();
        for k in 0..n {
            let mut c = config(k as u8 + 1);
            tweak(k, &mut c);
            let mut s = Stack::new(c, &self::seed(seed.wrapping_add(k as u64 * 7919)), 0);
            s.configure_static(Some((ip(k as u8 + 1), 24)), Some(ip(254)), &[])
                .unwrap();
            hosts.push(Host {
                stack: s,
                link: VLink::new(),
                mac: mac(k as u8 + 1),
            });
        }
        Net {
            now: 1_000 * S,
            hosts,
            flights: Vec::new(),
            seq: 0,
            rng: Rng(seed | 1),
            impair: Impair::default(),
            log: Vec::new(),
            keep_log: false,
            filter: None,
            foreign: Vec::new(),
            last_now: 0,
            same_time_steps: 0,
            stop_on_foreign: false,
        }
    }

    pub fn s(&mut self, h: usize) -> &mut Stack {
        &mut self.hosts[h].stack
    }

    /// Lets every stack work, puts their frames on the wire.
    pub fn pump(&mut self) {
        let now = self.now;
        for h in 0..self.hosts.len() {
            let host = &mut self.hosts[h];
            host.stack.process(&mut host.link, now);
            let frames = std::mem::take(&mut host.link.out);
            for f in frames {
                self.wire(h, f);
            }
        }
    }

    fn wire(&mut self, from: usize, f: Vec<u8>) {
        if self.keep_log {
            self.log.push((self.now, from, f.clone()));
        }
        if let Some(flt) = &mut self.filter
            && flt(self.now, from, &f)
        {
            return;
        }
        let im = self.impair;
        if self.rng.chance(im.loss) {
            return;
        }
        let copies = if self.rng.chance(im.dup) { 2 } else { 1 };
        let dst = MacAddr([f[0], f[1], f[2], f[3], f[4], f[5]]);
        for _ in 0..copies {
            let mut at = self.now + im.delay;
            if self.rng.chance(im.reorder) {
                at += self.rng.below(im.jitter.max(1));
            }
            let targets: Vec<usize> = (0..self.hosts.len())
                .filter(|&t| t != from && (dst.is_broadcast() || self.hosts[t].mac == dst))
                .collect();
            if targets.is_empty() || dst.is_broadcast() {
                self.foreign.push(f.clone());
            }
            for t in targets {
                self.seq += 1;
                self.flights.push(Flight {
                    at,
                    seq: self.seq,
                    to: t,
                    frame: f.clone(),
                });
            }
        }
    }

    /// Injects a raw frame to host `to` now.
    pub fn inject(&mut self, to: usize, frame: Vec<u8>) {
        let now = self.now;
        self.hosts[to].stack.ingest(&frame, now);
    }

    /// Advances to the next event (frame delivery or deadline), at most until `limit`.
    /// Returns false if nothing is scheduled before `limit`.
    pub fn step(&mut self, limit: u64) -> bool {
        self.pump();
        // A deadline in the past that nothing consumes would spin a real kernel thread.
        if self.now == self.last_now {
            self.same_time_steps += 1;
            assert!(self.same_time_steps < 100_000, "livelock at t={}", self.now);
        } else {
            self.last_now = self.now;
            self.same_time_steps = 0;
        }
        if self.stop_on_foreign && !self.foreign.is_empty() {
            return true;
        }
        let next_flight = self.flights.iter().map(|f| f.at).min();
        let next_deadline = self
            .hosts
            .iter()
            .filter_map(|h| h.stack.next_deadline())
            .min();
        let next = match (next_flight, next_deadline) {
            (Some(a), Some(b)) => a.min(b),
            (a, b) => match a.or(b) {
                Some(x) => x,
                None => return false,
            },
        };
        if next > limit {
            self.now = self.now.max(limit);
            return false;
        }
        self.now = self.now.max(next);
        // Deliver everything due, in (time, seq) order.
        let now = self.now;
        let mut due: Vec<Flight> = Vec::new();
        let mut k = 0;
        while k < self.flights.len() {
            if self.flights[k].at <= now {
                due.push(self.flights.swap_remove(k));
            } else {
                k += 1;
            }
        }
        due.sort_by_key(|f| (f.at, f.seq));
        for f in due {
            self.hosts[f.to].stack.ingest(&f.frame, now);
        }
        true
    }

    /// Runs until `cond` holds (checked after every step) or `max` ns of simulated time.
    pub fn run_until(&mut self, max: u64, mut cond: impl FnMut(&mut Net) -> bool) -> bool {
        let limit = self.now + max;
        loop {
            if cond(self) {
                return true;
            }
            if !self.step(limit) {
                self.pump();
                if cond(self) {
                    return true;
                }
                if self.now >= limit {
                    return false;
                }
                // Nothing scheduled: time only moves by our hand.
                self.now = limit;
            }
        }
    }

    /// Runs for `d` of simulated time.
    pub fn run_for(&mut self, d: u64) {
        let limit = self.now + d;
        while self.step(limit) {}
        self.now = limit;
        self.pump();
    }

    /// Opens a connection from host `a` to a listener on host `b` port `port`; returns
    /// (client socket, server-side accepted socket, listener).
    pub fn connect_pair(
        &mut self,
        a: usize,
        b: usize,
        port: u16,
    ) -> (SocketId, SocketId, SocketId) {
        let l = self.s(b).socket(Kind::Tcp).unwrap();
        self.s(b)
            .bind(l, SocketAddr::v4(Ipv4Addr::UNSPECIFIED, port))
            .unwrap();
        self.s(b).listen(l, 16).unwrap();
        let c = self.s(a).socket(Kind::Tcp).unwrap();
        let now = self.now;
        let dst = sa(b as u8 + 1, port);
        self.s(a).connect(c, dst, now).unwrap();
        let mut acc = None;
        let ok = self.run_until(60 * S, |n| {
            if acc.is_none()
                && let Ok((s, _)) = n.s(b).accept(l)
            {
                acc = Some(s);
            }
            acc.is_some() && n.s(a).connect_status(c).is_ok()
        });
        assert!(
            ok,
            "connection did not establish: {:?}",
            self.s(a).connect_status(c)
        );
        (c, acc.unwrap(), l)
    }

    /// Moves `data` from `from`'s socket `tx` to `to`'s socket `rx`, reading as it arrives.
    /// Returns what was received (until EOF if `close_after`).
    #[allow(clippy::too_many_arguments)]
    pub fn transfer(
        &mut self,
        from: usize,
        tx: SocketId,
        to: usize,
        rx: SocketId,
        data: &[u8],
        close_after: bool,
        max: u64,
    ) -> Vec<u8> {
        let mut sent = 0;
        let mut got = Vec::new();
        let mut buf = vec![0u8; 8192];
        let mut eof = false;
        let mut closed = false;
        let limit = self.now + max;
        loop {
            let now = self.now;
            while sent < data.len() {
                match self.s(from).send(tx, &data[sent..], now) {
                    Ok(n) => sent += n,
                    Err(Error::WouldBlock) => break,
                    Err(e) => panic!("send: {e:?}"),
                }
            }
            if sent == data.len() && close_after && !closed {
                self.s(from).shutdown(tx, Shutdown::Write).unwrap();
                closed = true;
            }
            loop {
                match self.s(to).recv(rx, &mut buf) {
                    Ok(0) => {
                        eof = true;
                        break;
                    }
                    Ok(n) => got.extend_from_slice(&buf[..n]),
                    Err(Error::WouldBlock) => break,
                    Err(e) => panic!("recv: {e:?} after {} bytes", got.len()),
                }
            }
            if (close_after && eof) || (!close_after && got.len() >= data.len()) {
                return got;
            }
            if !self.step(limit) && self.now >= limit {
                panic!(
                    "transfer stalled: sent {sent}/{}, received {} at t={}",
                    data.len(),
                    got.len(),
                    self.now
                );
            }
        }
    }
}

pub fn pattern(n: usize, seed: u64) -> Vec<u8> {
    let mut r = Rng(seed | 1);
    (0..n).map(|_| r.next() as u8).collect()
}

/// Builds a raw TCP/IPv4/Ethernet frame.
#[allow(clippy::too_many_arguments)]
pub fn tcp_frame(
    src_mac: MacAddr,
    dst_mac: MacAddr,
    src: SocketAddr,
    dst: SocketAddr,
    seq: u32,
    ack: u32,
    flags: u8,
    payload: &[u8],
) -> Vec<u8> {
    let r = wtcp::Repr {
        src_port: src.port,
        dst_port: dst.port,
        seq,
        ack,
        flags,
        window: 65535,
        opts: wtcp::Options {
            mss: (flags & wtcp::SYN != 0).then_some(1460),
            wscale: None,
        },
    };
    let hl = wtcp::header_len(&r.opts);
    let mut f = vec![0u8; eth::HEADER_LEN + ipv4::HEADER_LEN + hl + payload.len()];
    let o = eth::HEADER_LEN + ipv4::HEADER_LEN;
    f[o + hl..].copy_from_slice(payload);
    wtcp::emit(&mut f[o..], &r, src.ip.v4(), dst.ip.v4(), payload.len());
    ipv4::emit(
        &mut f[eth::HEADER_LEN..],
        src.ip.v4(),
        dst.ip.v4(),
        ipv4::PROTO_TCP,
        64,
        1,
        hl + payload.len(),
    );
    eth::emit(&mut f, dst_mac, src_mac, eth::TYPE_IPV4);
    f
}

/// Parsed view of a TCP frame (tests).
pub fn parse_tcp(f: &[u8]) -> Option<(SocketAddr, SocketAddr, u32, u32, u8, usize)> {
    let e = eth::parse(f)?;
    if e.ethertype != eth::TYPE_IPV4 {
        return None;
    }
    let (h, p) = ipv4::parse(e.payload).ok()?;
    if h.proto != ipv4::PROTO_TCP {
        return None;
    }
    let s = wtcp::parse(p, h.src, h.dst)?;
    Some((
        SocketAddr::v4(h.src, s.src_port),
        SocketAddr::v4(h.dst, s.dst_port),
        s.seq,
        s.ack,
        s.flags,
        s.payload.len(),
    ))
}

/// Compares byte streams, panicking with a short description (not the whole buffers).
#[track_caller]
pub fn same(got: &[u8], want: &[u8]) {
    if got == want {
        return;
    }
    let first = got.iter().zip(want).position(|(a, b)| a != b);
    panic!(
        "stream differs: got {} bytes, want {}; first difference at {:?}",
        got.len(),
        want.len(),
        first
    );
}
