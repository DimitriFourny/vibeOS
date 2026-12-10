//! The stack: up to [`MAX_IFACES`] Ethernet interfaces plus loopback, the socket table,
//! demux, routing, timers, and transmit scheduling.
//!
//! ## Host model
//!
//! Receiving uses the **weak host model** (like Linux): an IPv4 packet addressed to any of
//! this stack's configured interface addresses is accepted regardless of which Ethernet
//! interface it arrived on. Replies and new outbound traffic follow the routing table
//! (connected routes by longest prefix, then default routes by lowest metric and lowest
//! [`IfaceId`]), and unbound sockets pick the address of the chosen outgoing interface.
//! ARP and DHCP remain strictly isolated per interface.

use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::vec;
use alloc::vec::Vec;

use crate::Error;
use crate::addr::{IpAddr, Ipv4Addr, MacAddr, SocketAddr};
use crate::arp::{self, Resolve};
use crate::dhcp::{self, Lease};
use crate::ring::PAGE;
use crate::rng::Rng;
use crate::tcp::{self, State as TcpState, Tcb};
use crate::wire::{self, eth, icmp, ipv4, udp};

/// What the stack needs from a network device.
pub trait Link {
    /// A buffer for one frame of up to `eth::MAX_FRAME` bytes, or `None` when the device's
    /// transmit queue is full (the stack retries on its next `process`). Calling it again
    /// without [`commit`](Link::commit) returns the same buffer.
    fn tx_buffer(&mut self) -> Option<&mut [u8]>;
    /// Sends the first `len` bytes of the buffer last returned by `tx_buffer`.
    fn commit(&mut self, len: usize);
}

/// A link that accepts nothing (machines without a NIC).
pub struct NoLink;

impl Link for NoLink {
    fn tx_buffer(&mut self) -> Option<&mut [u8]> {
        None
    }
    fn commit(&mut self, _len: usize) {}
}

#[derive(Clone, Copy, Debug)]
pub struct Config {
    /// The Ethernet interface's address; `None` = loopback only.
    pub mac: Option<MacAddr>,
    pub mtu: usize,
    pub loopback_mtu: usize,
    /// Sockets of all kinds (TIME-WAIT connections and listener children included).
    pub max_sockets: usize,
    pub tcp: tcp::Params,
    /// Receive queue of a UDP / ping socket, in bytes.
    pub udp_rx_buf: usize,
    /// Total bytes of socket buffers (TCP rings, datagram queues) allowed at once.
    pub buffer_budget: usize,
    /// Listen backlog limit (established connections awaiting `accept`).
    pub max_backlog: usize,
    /// Half-open (SYN-RECEIVED) connections per listener; the oldest is dropped beyond it.
    pub max_half_open: usize,
    /// Ephemeral port range, inclusive (RFC 6335's dynamic ports by default).
    pub ephemeral: (u16, u16),
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mac: None,
            mtu: 1500,
            loopback_mtu: 16384,
            max_sockets: 1024,
            tcp: tcp::Params::default(),
            udp_rx_buf: 64 * 1024,
            buffer_budget: 32 << 20,
            max_backlog: 128,
            max_half_open: 64,
            ephemeral: (49152, 65535),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Tcp,
    Udp,
    /// ICMP echo ("ping socket"): send echo requests, receive the matching replies.
    Ping,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SocketId(pub u32);

impl SocketId {
    fn new(index: usize, generation: u16) -> Self {
        SocketId(((generation as u32) << 16) | index as u32)
    }
    fn index(self) -> usize {
        (self.0 & 0xffff) as usize
    }
    fn generation(self) -> u16 {
        (self.0 >> 16) as u16
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Readiness {
    pub readable: bool,
    pub writable: bool,
    /// The peer is gone (FIN received, reset, closed) — or an error is pending.
    pub hangup: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shutdown {
    Read,
    Write,
    Both,
}

/// Where a datagram came from.
#[derive(Clone, Copy, Debug, Default)]
pub struct DatagramMeta {
    pub from: SocketAddr,
    /// IP TTL it arrived with.
    pub ttl: u8,
    /// The datagram did not fit the buffer (the rest was discarded).
    pub truncated: bool,
    /// Full length of the datagram.
    pub len: usize,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SocketInfo {
    pub kind: Option<Kind>,
    pub tcp_state: Option<TcpState>,
    pub local: SocketAddr,
    pub remote: Option<SocketAddr>,
    pub recv_queued: usize,
    pub send_queued: usize,
    pub error: Option<Error>,
    pub mss: u32,
    pub cwnd: u32,
    pub srtt_ns: u64,
    pub rto_ns: u64,
    pub retransmits: u64,
}

/// One socket as [`Stack::sockets`] lists it.
#[derive(Clone, Copy, Debug)]
pub struct SocketSummary {
    pub id: SocketId,
    pub kind: Kind,
    pub tcp_state: Option<TcpState>,
    pub local: SocketAddr,
    pub remote: Option<SocketAddr>,
    /// The application holds it (false: an orphan finishing its close, or a connection
    /// still waiting in a listener's queue).
    pub open: bool,
    /// Established by a listener but not accepted yet.
    pub unaccepted: bool,
    pub recv_queued: usize,
    pub send_queued: usize,
    /// Socket buffers allocated to it.
    pub buffer_bytes: usize,
    /// Stack time it was created.
    pub created: u64,
    /// Its next timer.
    pub deadline: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Counters {
    pub rx_frames: u64,
    pub rx_bytes: u64,
    pub tx_frames: u64,
    pub tx_bytes: u64,
    /// Frames/packets discarded: malformed, bad checksum, not for us, queue overflow.
    pub rx_dropped: u64,
    pub tx_dropped: u64,
    pub rx_errors: u64,
    pub fragments_dropped: u64,
    pub arp_failures: u64,
    pub loopback_packets: u64,
    pub tcp_active_opens: u64,
    pub tcp_passive_opens: u64,
    pub tcp_resets_sent: u64,
    pub tcp_retransmits: u64,
    pub tcp_timeouts: u64,
    /// SYNs or handshakes dropped (backlog full, half-open limit, no memory).
    pub tcp_listen_drops: u64,
    pub udp_no_port: u64,
    pub icmp_echo_replies: u64,
}

/// Maximum number of Ethernet interfaces held simultaneously (plus loopback).
pub const MAX_IFACES: usize = 4;

/// Default route metric assigned to newly added Ethernet interfaces (lower wins).
pub const DEFAULT_METRIC: u32 = 100;

/// Identifier of an Ethernet interface slot (`0..MAX_IFACES`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IfaceId(pub u8);

impl IfaceId {
    /// The primary interface slot (used by the single-interface compatibility methods).
    pub const PRIMARY: IfaceId = IfaceId(0);

    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

/// One routing-table entry reported by [`Stack::routes`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RouteEntry {
    /// Network destination (`0.0.0.0` with `prefix == 0` for a default route).
    pub dst: Ipv4Addr,
    pub prefix: u8,
    /// `None` for a directly connected subnet route, `Some(gw)` for a gateway route.
    pub gateway: Option<Ipv4Addr>,
    pub iface: IfaceId,
    pub metric: u32,
}

/// Interface state, for `NET_INFO` and per-interface queries ([`Stack::iface_info`],
/// [`Stack::ifaces`]).
#[derive(Clone, Copy, Debug, Default)]
pub struct IfaceInfo {
    pub id: IfaceId,
    pub present: bool,
    pub link_up: bool,
    pub mac: MacAddr,
    pub mtu: usize,
    pub metric: u32,
    pub addr: Option<(Ipv4Addr, u8)>,
    pub gateway: Option<Ipv4Addr>,
    pub dns: [Option<Ipv4Addr>; dhcp::MAX_DNS],
    pub dhcp: Option<dhcp::State>,
    pub lease: Option<Lease>,
    pub sockets: usize,
    pub tcp_connections: usize,
    pub buffer_bytes: usize,
    pub counters: Counters,
}

// ------------------------------------------------------------------------------------------
// Sockets
// ------------------------------------------------------------------------------------------

struct Datagram {
    from: SocketAddr,
    ttl: u8,
    data: Vec<u8>,
}

struct DgramSock {
    local: SocketAddr,
    remote: Option<SocketAddr>,
    rxq: VecDeque<Datagram>,
    rx_bytes: usize,
    error: Option<Error>,
}

struct Listener {
    backlog: usize,
    /// Established children waiting for `accept`.
    accept_q: VecDeque<u16>,
    /// SYN-RECEIVED children, oldest first.
    half_open: VecDeque<u16>,
}

enum TcpMode {
    /// Fresh or bound socket.
    Idle,
    Listen(Listener),
    Conn(TcbBox),
}

/// A TCB on the heap, allocated fallibly (anyone's SYN makes one).
struct TcbBox(alloc::boxed::Box<[Tcb]>);

impl TcbBox {
    fn new(t: Tcb) -> Option<TcbBox> {
        let mut v = Vec::new();
        v.try_reserve_exact(1).ok()?;
        v.push(t);
        Some(TcbBox(v.into_boxed_slice()))
    }
}

impl core::ops::Deref for TcbBox {
    type Target = Tcb;
    fn deref(&self) -> &Tcb {
        &self.0[0]
    }
}

impl core::ops::DerefMut for TcbBox {
    fn deref_mut(&mut self) -> &mut Tcb {
        &mut self.0[0]
    }
}

struct TcpSock {
    local: SocketAddr,
    mode: TcpMode,
    /// Listener of a child not yet accepted.
    parent: Option<u16>,
    /// Holds a reservation of `local.port` in `tcp_ports`.
    port_held: bool,
    /// Error of a connect that failed before a TCB existed.
    error: Option<Error>,
}

enum Proto {
    Tcp(TcpSock),
    Dgram(Kind, DgramSock),
}

struct Socket {
    proto: Proto,
    /// The application holds it (false: orphan, freed once its connection is done).
    open: bool,
    timer: Option<u64>,
    in_txq: bool,
    dirty: bool,
    buf_bytes: usize,
    last_ready: Readiness,
    /// Stack time it was created (diagnostics).
    created: u64,
}

struct Slot {
    generation: u16,
    sock: Option<Socket>,
}

/// The socket table: slots in page-sized chunks taken as it grows (one contiguous table
/// for a thousand sockets would need a block of over 100 KiB).
struct Slots {
    chunks: Vec<alloc::boxed::Box<[Slot]>>,
    len: usize,
}

impl Slots {
    const PER_CHUNK: usize = PAGE / core::mem::size_of::<Slot>();

    const fn new() -> Slots {
        Slots {
            chunks: Vec::new(),
            len: 0,
        }
    }

    fn get(&self, i: usize) -> Option<&Slot> {
        (i < self.len).then(|| &self.chunks[i / Self::PER_CHUNK][i % Self::PER_CHUNK])
    }

    fn get_mut(&mut self, i: usize) -> Option<&mut Slot> {
        (i < self.len).then(|| &mut self.chunks[i / Self::PER_CHUNK][i % Self::PER_CHUNK])
    }

    fn iter(&self) -> impl Iterator<Item = &Slot> {
        self.chunks.iter().flat_map(|c| c.iter()).take(self.len)
    }

    /// One more slot (empty, generation 1); its index, or `None` if memory ran out.
    fn grow(&mut self) -> Option<usize> {
        if self.len == self.chunks.len() * Self::PER_CHUNK {
            self.chunks.try_reserve(1).ok()?;
            let mut c = Vec::new();
            c.try_reserve_exact(Self::PER_CHUNK).ok()?;
            c.resize_with(Self::PER_CHUNK, || Slot {
                generation: 1,
                sock: None,
            });
            self.chunks.push(c.into_boxed_slice());
        }
        self.len += 1;
        Some(self.len - 1)
    }
}

impl core::ops::Index<usize> for Slots {
    type Output = Slot;
    fn index(&self, i: usize) -> &Slot {
        self.get(i).expect("slot index in range")
    }
}

impl core::ops::IndexMut<usize> for Slots {
    fn index_mut(&mut self, i: usize) -> &mut Slot {
        self.get_mut(i).expect("slot index in range")
    }
}

/// A packet waiting to be sent (ICMP, UDP, DHCP, RSTs): `ipv4::HEADER_LEN` bytes of room
/// for the IP header (loopback hands the buffer on as it is), then the transport packet.
struct CtlPkt {
    /// Pinned outgoing interface (used by per-interface DHCP); `None` routes normally.
    iface: Option<IfaceId>,
    src: Ipv4Addr,
    dst: Ipv4Addr,
    proto: u8,
    data: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    Loopback,
    Broadcast(IfaceId),
    Via(IfaceId, Ipv4Addr),
}

/// One Ethernet interface: MAC, MTU, carrier state, IPv4 configuration, metric, isolated
/// ARP cache, isolated DHCP client, and per-interface counters.
///
/// Every allocation owned by an `Iface` (`arp::Cache` entries/pending, `arp_out`) stays
/// strictly below one 4 KiB page.
struct Iface {
    id: IfaceId,
    mac: MacAddr,
    mtu: usize,
    link_up: bool,
    metric: u32,
    addr: Option<(Ipv4Addr, u8)>,
    gateway: Option<Ipv4Addr>,
    dns: [Option<Ipv4Addr>; dhcp::MAX_DNS],
    mode: AddrMode,
    dhcp: dhcp::Client,
    arp: arp::Cache,
    arp_out: VecDeque<wire::arp::Packet>,
    counters: Counters,
}

const _: () = assert!(core::mem::size_of::<Iface>() <= PAGE);

impl Iface {
    fn new(id: IfaceId, mac: MacAddr, mtu: usize, metric: u32) -> Self {
        Self {
            id,
            mac,
            mtu,
            link_up: true,
            metric,
            addr: None,
            gateway: None,
            dns: [None; dhcp::MAX_DNS],
            mode: AddrMode::Static,
            dhcp: dhcp::Client::new(mac),
            arp: arp::Cache::new(),
            arp_out: VecDeque::new(),
            counters: Counters::default(),
        }
    }

    fn info(&self, sockets: usize, tcp_connections: usize, buffer_bytes: usize) -> IfaceInfo {
        IfaceInfo {
            id: self.id,
            present: true,
            link_up: self.link_up,
            mac: self.mac,
            mtu: self.mtu,
            metric: self.metric,
            addr: self.addr,
            gateway: self.gateway,
            dns: self.dns,
            dhcp: (self.mode == AddrMode::Dhcp).then_some(self.dhcp.state),
            lease: self.dhcp.lease,
            sockets,
            tcp_connections,
            buffer_bytes,
            counters: self.counters,
        }
    }
}

const MAX_CTL: usize = 128;

/// A zeroed control packet buffer for a transport packet of `len` bytes (see [`CtlPkt`]).
fn ctl_buf(len: usize) -> Option<Vec<u8>> {
    let mut v = Vec::new();
    v.try_reserve_exact(ipv4::HEADER_LEN + len).ok()?;
    v.resize(ipv4::HEADER_LEN + len, 0);
    Some(v)
}
const MAX_CTL_BYTES: usize = 256 * 1024;
const MAX_ARP_OUT: usize = 32;
const MAX_LOOP: usize = 512;

#[derive(Clone, Copy, PartialEq, Eq)]
enum AddrMode {
    Dhcp,
    Static,
}

pub struct Stack {
    cfg: Config,
    rng: Rng,
    // interfaces (slot index == IfaceId.0)
    ifaces: [Option<Iface>; MAX_IFACES],
    // sockets
    slots: Slots,
    free_slots: Vec<u16>,
    live: usize,
    tcp_conns: BTreeMap<(SocketAddr, SocketAddr), u16>,
    tcp_listen: BTreeMap<(u16, IpAddr), u16>,
    tcp_ports: BTreeMap<(u16, IpAddr), u32>,
    udp_ports: BTreeMap<(u16, IpAddr), u16>,
    ping_ids: BTreeMap<u16, u16>,
    timers: BTreeSet<(u64, u16)>,
    txq: VecDeque<u16>,
    /// TCP sockets waiting for a neighbour to resolve on a specific interface.
    arp_wait: Vec<(IfaceId, Ipv4Addr, u16)>,
    changed: Vec<u16>,
    buffer_used: usize,
    port_counter: u32,
    // queues
    ctlq: VecDeque<CtlPkt>,
    ctl_bytes: usize,
    loopq: VecDeque<Vec<u8>>,
    pub counters: Counters,
    scratch: Vec<Ipv4Addr>,
    /// Latest time any call told us (stamps sockets made by calls that take no `now`).
    clock: u64,
}

impl Stack {
    /// `seed`: the stack's randomness (see [`crate::rng`]); the caller erases its copy.
    pub fn new(cfg: Config, seed: &crate::rng::Seed, now: u64) -> Stack {
        let mut ifaces: [Option<Iface>; MAX_IFACES] = [None, None, None, None];
        if let Some(mac) = cfg.mac {
            ifaces[0] = Some(Iface::new(IfaceId::PRIMARY, mac, cfg.mtu, DEFAULT_METRIC));
        }
        Stack {
            cfg,
            rng: Rng::new(seed),
            ifaces,
            slots: Slots::new(),
            free_slots: Vec::new(),
            live: 0,
            tcp_conns: BTreeMap::new(),
            tcp_listen: BTreeMap::new(),
            tcp_ports: BTreeMap::new(),
            udp_ports: BTreeMap::new(),
            ping_ids: BTreeMap::new(),
            timers: BTreeSet::new(),
            txq: VecDeque::new(),
            arp_wait: Vec::new(),
            changed: Vec::new(),
            buffer_used: 0,
            port_counter: 0,
            ctlq: VecDeque::new(),
            ctl_bytes: 0,
            loopq: VecDeque::new(),
            counters: Counters::default(),
            scratch: Vec::new(),
            clock: now,
        }
    }

    // --------------------------------------------------------------------------------------
    // Interface lifecycle and configuration
    // --------------------------------------------------------------------------------------

    fn iface(&self, id: IfaceId) -> Option<&Iface> {
        self.ifaces.get(id.index())?.as_ref()
    }

    fn iface_mut(&mut self, id: IfaceId) -> Option<&mut Iface> {
        self.ifaces.get_mut(id.index())?.as_mut()
    }

    fn has_any_iface(&self) -> bool {
        self.ifaces.iter().any(Option::is_some)
    }

    fn has_any_link_up(&self) -> bool {
        self.ifaces.iter().flatten().any(|i| i.link_up)
    }

    fn has_any_addr(&self) -> bool {
        self.ifaces.iter().flatten().any(|i| i.addr.is_some())
    }

    /// Registers a new Ethernet interface at runtime (up to [`MAX_IFACES`]). Starts with
    /// `link_up = true`, static unconfigured address, and [`DEFAULT_METRIC`].
    pub fn add_iface(&mut self, mac: MacAddr, mtu: usize) -> Result<IfaceId, Error> {
        if !mac.is_unicast() || !(68..=eth::MAX_FRAME - eth::HEADER_LEN).contains(&mtu) {
            return Err(Error::Invalid);
        }
        let Some(slot) = self.ifaces.iter().position(Option::is_none) else {
            return Err(Error::NoBuffers);
        };
        let id = IfaceId(slot as u8);
        self.ifaces[slot] = Some(Iface::new(id, mac, mtu, DEFAULT_METRIC));
        Ok(id)
    }

    /// Removes Ethernet interface `id`. Its connected and default routes disappear, its
    /// queued interface-pinned packets and ARP waiters are cleaned up, and sockets bound to
    /// its IPv4 address receive `Error::NetDown` (with `hangup` set, `PEER_CLOSED`-style).
    pub fn remove_iface(&mut self, id: IfaceId) -> Result<(), Error> {
        let Some(slot) = self.ifaces.get_mut(id.index()) else {
            return Err(Error::Invalid);
        };
        let Some(old) = slot.take() else {
            return Err(Error::Invalid);
        };
        // Drop control packets pinned specifically to this interface (e.g. its DHCP).
        let mut k = 0;
        while k < self.ctlq.len() {
            if self.ctlq[k].iface == Some(id) {
                self.drop_ctl(k);
            } else {
                k += 1;
            }
        }
        // Detach TCP sockets waiting on ARP on the removed interface.
        let waiting: Vec<u16> = self
            .arp_wait
            .iter()
            .filter(|w| w.0 == id)
            .map(|w| w.2)
            .collect();
        self.arp_wait.retain(|w| w.0 != id);
        let now = self.clock;
        for i in waiting {
            let dst = match self.proto(i) {
                Some(Proto::Tcp(TcpSock {
                    mode: TcpMode::Conn(tcb),
                    ..
                })) => Some(tcb.remote.ip.v4()),
                _ => None,
            };
            let reroutable = dst.is_some_and(|d| self.route(d).is_ok());
            if !reroutable
                && let Some(tcb) = self.tcb_mut(i)
            {
                if tcb.state == TcpState::SynSent {
                    tcb.error = Some(Error::NetDown);
                    let _ = tcb.abort();
                } else {
                    tcb.ensure_timer(now);
                }
            }
            if reroutable
                && let Some(s) = self.sock_mut(i)
                && !s.in_txq
            {
                s.in_txq = true;
                self.txq.push_back(i);
            }
            self.touched(i);
        }
        if let Some((old_ip, _)) = old.addr
            && !self
                .ifaces
                .iter()
                .flatten()
                .any(|ifx| ifx.addr.is_some_and(|(a, _)| a == old_ip))
        {
            self.abort_removed_addr(old_ip);
        }
        Ok(())
    }

    /// Sets the route metric of interface `id` (lower metric wins for default routes and
    /// tied connected routes).
    pub fn set_metric(&mut self, id: IfaceId, metric: u32) -> Result<(), Error> {
        let ifx = self.iface_mut(id).ok_or(Error::Invalid)?;
        ifx.metric = metric;
        Ok(())
    }

    /// Starts DHCP on interface `id`.
    pub fn start_dhcp_on(&mut self, id: IfaceId, now: u64) -> Result<(), Error> {
        self.clock = self.clock.max(now);
        let Some(slot) = self.ifaces.get_mut(id.index()) else {
            return Err(Error::Invalid);
        };
        let Some(ifx) = slot.as_mut() else {
            return Err(Error::Invalid);
        };
        ifx.mode = AddrMode::Dhcp;
        if ifx.link_up {
            ifx.dhcp.start(now, &mut self.rng);
        } else {
            ifx.dhcp.state = dhcp::State::Init;
        }
        Ok(())
    }

    /// Static IPv4 configuration on interface `id` (stops DHCP on `id`).
    pub fn configure_static_on(
        &mut self,
        id: IfaceId,
        addr: Option<(Ipv4Addr, u8)>,
        gateway: Option<Ipv4Addr>,
        dns: &[Ipv4Addr],
    ) -> Result<(), Error> {
        Self::validate_static_config(addr, gateway, dns)?;
        if self.iface(id).is_none() {
            return Err(Error::Invalid);
        }
        if let Some(ifx) = self.iface_mut(id) {
            ifx.mode = AddrMode::Static;
            ifx.dhcp.stop();
        }
        self.set_addr_on(id, addr);
        if let Some(ifx) = self.iface_mut(id) {
            ifx.gateway = gateway;
            ifx.dns = [None; dhcp::MAX_DNS];
            for (s, d) in ifx.dns.iter_mut().zip(dns) {
                *s = Some(*d);
            }
        }
        Ok(())
    }

    fn validate_static_config(
        addr: Option<(Ipv4Addr, u8)>,
        gateway: Option<Ipv4Addr>,
        dns: &[Ipv4Addr],
    ) -> Result<(), Error> {
        if let Some((a, p)) = addr
            && (!a.is_unicast() || a.is_loopback() || p == 0 || p > 32)
        {
            return Err(Error::Invalid);
        }
        if gateway.is_some_and(|g| !g.is_unicast()) || dns.len() > dhcp::MAX_DNS {
            return Err(Error::Invalid);
        }
        Ok(())
    }

    /// Link carrier state on interface `id`.
    pub fn set_link_on(&mut self, id: IfaceId, up: bool, now: u64) -> Result<(), Error> {
        self.clock = self.clock.max(now);
        let Some(slot) = self.ifaces.get_mut(id.index()) else {
            return Err(Error::Invalid);
        };
        let Some(ifx) = slot.as_mut() else {
            return Err(Error::Invalid);
        };
        if up == ifx.link_up {
            return Ok(());
        }
        ifx.link_up = up;
        if up {
            ifx.arp.clear();
            if ifx.mode == AddrMode::Dhcp {
                ifx.dhcp.link_up(now, &mut self.rng);
            }
        }
        Ok(())
    }

    /// Sets DNS servers on interface `id`.
    pub fn set_dns_on(&mut self, id: IfaceId, dns: &[Ipv4Addr]) -> Result<(), Error> {
        let ifx = self.iface_mut(id).ok_or(Error::Invalid)?;
        ifx.dns = [None; dhcp::MAX_DNS];
        for (s, d) in ifx.dns.iter_mut().zip(dns) {
            *s = Some(*d);
        }
        Ok(())
    }

    /// Starts DHCP on interface 0 (single-interface compatibility wrapper).
    pub fn start_dhcp(&mut self, now: u64) {
        let _ = self.start_dhcp_on(IfaceId::PRIMARY, now);
    }

    /// Static configuration on interface 0 (single-interface compatibility wrapper).
    pub fn configure_static(
        &mut self,
        addr: Option<(Ipv4Addr, u8)>,
        gateway: Option<Ipv4Addr>,
        dns: &[Ipv4Addr],
    ) -> Result<(), Error> {
        Self::validate_static_config(addr, gateway, dns)?;
        if self.iface(IfaceId::PRIMARY).is_none() {
            return Ok(());
        }
        self.configure_static_on(IfaceId::PRIMARY, addr, gateway, dns)
    }

    /// Link state on interface 0 (single-interface compatibility wrapper).
    pub fn set_link(&mut self, up: bool, now: u64) {
        let _ = self.set_link_on(IfaceId::PRIMARY, up, now);
    }

    /// DNS servers on interface 0 (single-interface compatibility wrapper).
    pub fn set_dns(&mut self, dns: &[Ipv4Addr]) {
        let _ = self.set_dns_on(IfaceId::PRIMARY, dns);
    }

    fn set_addr_on(&mut self, id: IfaceId, addr: Option<(Ipv4Addr, u8)>) {
        let old = self.iface(id).and_then(|ifx| ifx.addr);
        if let Some(ifx) = self.iface_mut(id) {
            ifx.addr = addr;
        }
        if old.map(|a| a.0) != addr.map(|a| a.0)
            && let Some((old_ip, _)) = old
            && !self
                .ifaces
                .iter()
                .flatten()
                .any(|ifx| ifx.addr.is_some_and(|(a, _)| a == old_ip))
        {
            // Connections bound to the old address cannot survive.
            self.abort_local_addr(old_ip);
        }
    }

    fn abort_local_addr(&mut self, old: Ipv4Addr) {
        let keys: Vec<u16> = self
            .tcp_conns
            .iter()
            .filter(|((l, _), _)| l.ip == IpAddr::V4(old))
            .map(|(_, &i)| i)
            .collect();
        for i in keys {
            if let Some(Proto::Tcp(t)) = self.proto_mut(i)
                && let TcpMode::Conn(tcb) = &mut t.mode
            {
                let _ = tcb.abort();
                tcb.error = Some(Error::NetDown);
            }
            self.touched(i);
        }
    }

    /// Fails every socket bound to `old` (TCP connections, idle/listening TCP sockets, UDP
    /// and ping sockets) with `Error::NetDown` when its interface is removed.
    fn abort_removed_addr(&mut self, old: Ipv4Addr) {
        self.abort_local_addr(old);
        let bound: Vec<u16> = self
            .slots
            .iter()
            .enumerate()
            .filter_map(|(i, slot)| {
                let s = slot.sock.as_ref()?;
                let matches = match &s.proto {
                    Proto::Tcp(t) => {
                        !matches!(t.mode, TcpMode::Conn(_)) && t.local.ip == IpAddr::V4(old)
                    }
                    Proto::Dgram(_, d) => d.local.ip == IpAddr::V4(old),
                };
                matches.then_some(i as u16)
            })
            .collect();
        for i in bound {
            match self.proto_mut(i) {
                Some(Proto::Tcp(t)) => {
                    t.error = Some(Error::NetDown);
                }
                Some(Proto::Dgram(_, d)) => {
                    d.error = Some(Error::NetDown);
                }
                None => continue,
            }
            self.touched(i);
        }
    }

    /// State of interface 0 (single-interface compatibility wrapper, returning stack-wide
    /// counters as before).
    pub fn info(&self) -> IfaceInfo {
        if let Some(ifx) = self.iface(IfaceId::PRIMARY) {
            let mut info = ifx.info(self.live, self.tcp_conns.len(), self.buffer_used);
            info.counters = self.counters;
            info
        } else {
            IfaceInfo {
                id: IfaceId::PRIMARY,
                present: false,
                mtu: self.cfg.mtu,
                sockets: self.live,
                tcp_connections: self.tcp_conns.len(),
                buffer_bytes: self.buffer_used,
                counters: self.counters,
                ..IfaceInfo::default()
            }
        }
    }

    /// State and per-interface counters of interface `id`.
    pub fn iface_info(&self, id: IfaceId) -> Option<IfaceInfo> {
        self.iface(id)
            .map(|ifx| ifx.info(self.live, self.tcp_conns.len(), self.buffer_used))
    }

    /// Lists every present Ethernet interface in ascending [`IfaceId`] order.
    pub fn ifaces(&self, out: &mut Vec<IfaceInfo>) {
        for ifx in self.ifaces.iter().flatten() {
            if out.try_reserve(1).is_err() {
                break;
            }
            out.push(ifx.info(self.live, self.tcp_conns.len(), self.buffer_used));
        }
    }

    /// IPv4 address/prefix of interface 0 (single-interface compatibility wrapper).
    pub fn addr(&self) -> Option<(Ipv4Addr, u8)> {
        self.iface_addr(IfaceId::PRIMARY)
    }

    /// IPv4 address/prefix of interface `id`.
    pub fn iface_addr(&self, id: IfaceId) -> Option<(Ipv4Addr, u8)> {
        self.iface(id).and_then(|ifx| ifx.addr)
    }

    /// Lists active routes (connected routes of link-up configured interfaces, then default
    /// routes ordered by `(metric, id)`).
    pub fn routes(&self, out: &mut Vec<RouteEntry>) {
        for ifx in self.ifaces.iter().flatten() {
            if !ifx.link_up {
                continue;
            }
            if let Some((a, p)) = ifx.addr {
                if out.try_reserve(1).is_err() {
                    return;
                }
                let net = Ipv4Addr::from_u32(a.to_u32() & Ipv4Addr::mask(p).to_u32());
                out.push(RouteEntry {
                    dst: net,
                    prefix: p,
                    gateway: None,
                    iface: ifx.id,
                    metric: ifx.metric,
                });
            }
        }
        let mut defaults: [Option<RouteEntry>; MAX_IFACES] = [None; MAX_IFACES];
        let mut n = 0;
        for ifx in self.ifaces.iter().flatten() {
            if ifx.link_up
                && ifx.addr.is_some()
                && let Some(gw) = ifx.gateway
            {
                defaults[n] = Some(RouteEntry {
                    dst: Ipv4Addr::UNSPECIFIED,
                    prefix: 0,
                    gateway: Some(gw),
                    iface: ifx.id,
                    metric: ifx.metric,
                });
                n += 1;
            }
        }
        defaults[..n].sort_by_key(|r| {
            let r = r.expect("filled");
            (r.metric, r.iface)
        });
        for r in defaults[..n].iter().flatten() {
            if out.try_reserve(1).is_err() {
                return;
            }
            out.push(*r);
        }
    }

    // --------------------------------------------------------------------------------------
    // Socket table
    // --------------------------------------------------------------------------------------

    fn alloc_slot(&mut self, proto: Proto) -> Result<u16, Error> {
        if self.live >= self.cfg.max_sockets.min(0xffff) {
            self.reclaim_time_wait();
            if self.live >= self.cfg.max_sockets.min(0xffff) {
                return Err(Error::NoBuffers);
            }
        }
        let sock = Socket {
            proto,
            open: true,
            timer: None,
            in_txq: false,
            dirty: false,
            buf_bytes: 0,
            last_ready: Readiness::default(),
            created: self.clock,
        };
        let idx = match self.free_slots.pop() {
            Some(i) => i,
            None => self.slots.grow().ok_or(Error::NoMemory)? as u16,
        };
        self.slots[idx as usize].sock = Some(sock);
        self.live += 1;
        Ok(idx)
    }

    /// Frees the oldest TIME-WAIT connection (the table is full).
    fn reclaim_time_wait(&mut self) {
        let victim = self
            .tcp_conns
            .values()
            .copied()
            .filter(|&i| {
                matches!(self.proto(i), Some(Proto::Tcp(TcpSock { mode: TcpMode::Conn(t), .. })) if t.state == TcpState::TimeWait)
            })
            .min_by_key(|&i| self.slots[i as usize].sock.as_ref().and_then(|s| s.timer).unwrap_or(0));
        if let Some(i) = victim {
            self.free_socket(i);
        }
    }

    fn id_of(&self, idx: u16) -> SocketId {
        SocketId::new(idx as usize, self.slots[idx as usize].generation)
    }

    fn lookup(&self, id: SocketId) -> Result<u16, Error> {
        let i = id.index();
        match self.slots.get(i) {
            Some(s)
                if s.generation == id.generation() && s.sock.as_ref().is_some_and(|s| s.open) =>
            {
                Ok(i as u16)
            }
            _ => Err(Error::BadSocket),
        }
    }

    fn sock(&self, i: u16) -> Option<&Socket> {
        self.slots.get(i as usize)?.sock.as_ref()
    }

    fn sock_mut(&mut self, i: u16) -> Option<&mut Socket> {
        self.slots.get_mut(i as usize)?.sock.as_mut()
    }

    fn proto(&self, i: u16) -> Option<&Proto> {
        self.sock(i).map(|s| &s.proto)
    }

    fn proto_mut(&mut self, i: u16) -> Option<&mut Proto> {
        self.sock_mut(i).map(|s| &mut s.proto)
    }

    fn tcb_mut(&mut self, i: u16) -> Option<&mut Tcb> {
        match self.proto_mut(i)? {
            Proto::Tcp(TcpSock {
                mode: TcpMode::Conn(t),
                ..
            }) => Some(t),
            _ => None,
        }
    }

    /// Releases everything a socket holds and its slot.
    fn free_socket(&mut self, i: u16) {
        let Some(mut s) = self.slots[i as usize].sock.take() else {
            return;
        };
        if let Some(t) = s.timer.take() {
            self.timers.remove(&(t, i));
        }
        self.buffer_used -= s.buf_bytes;
        self.arp_wait.retain(|&(_, _, j)| j != i);
        match &mut s.proto {
            Proto::Tcp(t) => {
                if t.port_held {
                    self.release_tcp_port(t.local.ip, t.local.port);
                }
                match &mut t.mode {
                    TcpMode::Conn(tcb) => {
                        if self.tcp_conns.get(&(tcb.local, tcb.remote)) == Some(&i) {
                            self.tcp_conns.remove(&(tcb.local, tcb.remote));
                        }
                    }
                    TcpMode::Listen(l) => {
                        if self.tcp_listen.get(&(t.local.port, t.local.ip)) == Some(&i) {
                            self.tcp_listen.remove(&(t.local.port, t.local.ip));
                        }
                        let children: Vec<u16> =
                            l.accept_q.drain(..).chain(l.half_open.drain(..)).collect();
                        for c in children {
                            if let Some(tcb) = self.tcb_mut(c) {
                                let rst = tcb.abort();
                                let (l, r) = (tcb.local, tcb.remote);
                                if let Some(rst) = rst {
                                    self.queue_rst(l, r, rst);
                                }
                            }
                            self.free_socket(c);
                        }
                    }
                    TcpMode::Idle => {}
                }
                if let Some(p) = t.parent {
                    self.unlink_child(p, i);
                }
            }
            Proto::Dgram(k, d) => {
                if *k == Kind::Udp {
                    if self.udp_ports.get(&(d.local.port, d.local.ip)) == Some(&i) {
                        self.udp_ports.remove(&(d.local.port, d.local.ip));
                    }
                } else if self.ping_ids.get(&d.local.port) == Some(&i) {
                    self.ping_ids.remove(&d.local.port);
                }
            }
        }
        let slot = &mut self.slots[i as usize];
        slot.generation = slot.generation.wrapping_add(1).max(1);
        self.free_slots.push(i);
        self.live -= 1;
    }

    fn unlink_child(&mut self, parent: u16, child: u16) {
        if let Some(Proto::Tcp(TcpSock {
            mode: TcpMode::Listen(l),
            ..
        })) = self.proto_mut(parent)
        {
            l.accept_q.retain(|&c| c != child);
            l.half_open.retain(|&c| c != child);
        }
    }

    /// Bookkeeping after anything changed on socket `i`: timer, transmit queue, readiness
    /// notification, buffer accounting, and freeing finished orphans.
    fn touched(&mut self, i: u16) {
        let Some(s) = self.slots.get_mut(i as usize).and_then(|s| s.sock.as_mut()) else {
            return;
        };
        let (deadline, wants_tx, bytes, finished) = match &s.proto {
            Proto::Tcp(t) => match &t.mode {
                TcpMode::Conn(tcb) => (
                    tcb.next_deadline(),
                    tcb.wants_output(),
                    tcb.buffer_bytes(),
                    tcb.state == TcpState::Closed,
                ),
                _ => (None, false, 0, false),
            },
            Proto::Dgram(_, d) => (None, false, d.rx_bytes, false),
        };
        let free_it =
            finished && (!s.open || matches!(&s.proto, Proto::Tcp(t) if t.parent.is_some()));
        if s.timer != deadline {
            if let Some(t) = s.timer {
                self.timers.remove(&(t, i));
            }
            if let Some(t) = deadline {
                self.timers.insert((t, i));
            }
            s.timer = deadline;
        }
        if wants_tx && !s.in_txq {
            s.in_txq = true;
            self.txq.push_back(i);
        }
        self.buffer_used = self.buffer_used - s.buf_bytes + bytes;
        s.buf_bytes = bytes;
        if s.open && !s.dirty {
            s.dirty = true;
            self.changed.push(i);
        }
        if free_it {
            self.free_socket(i);
        }
    }

    fn readiness_of(&self, i: u16) -> Readiness {
        let Some(s) = self.sock(i) else {
            return Readiness {
                readable: true,
                writable: true,
                hangup: true,
            };
        };
        match &s.proto {
            Proto::Tcp(t) => match &t.mode {
                TcpMode::Idle => Readiness {
                    readable: t.error.is_some(),
                    writable: t.error.is_some(),
                    hangup: t.error.is_some(),
                },
                TcpMode::Listen(l) => Readiness {
                    readable: !l.accept_q.is_empty() || t.error.is_some(),
                    writable: false,
                    hangup: t.error.is_some(),
                },
                TcpMode::Conn(tcb) => Readiness {
                    readable: tcb.readable(),
                    writable: tcb.writable(),
                    hangup: tcb.peer_closed(),
                },
            },
            Proto::Dgram(_, d) => Readiness {
                readable: !d.rxq.is_empty() || d.error.is_some(),
                writable: true,
                hangup: d.error == Some(Error::NetDown),
            },
        }
    }

    /// Readiness of a socket now.
    pub fn readiness(&self, id: SocketId) -> Readiness {
        match self.lookup(id) {
            Ok(i) => self.readiness_of(i),
            Err(_) => Readiness {
                readable: true,
                writable: true,
                hangup: true,
            },
        }
    }

    /// Sockets whose readiness may have changed since the last call, with their readiness.
    pub fn take_events(&mut self, out: &mut Vec<(SocketId, Readiness)>) {
        self.take_events_max(out, usize::MAX);
    }

    /// Like [`take_events`](Self::take_events), but at most `max` sockets, and only as many
    /// as `out` has room for beyond what it holds: no allocation (unless `max` is
    /// `usize::MAX`). `true` if some are left for another call.
    pub fn take_events_max(&mut self, out: &mut Vec<(SocketId, Readiness)>, max: usize) -> bool {
        let n = if max == usize::MAX {
            self.changed.len()
        } else {
            self.changed.len().min(max).min(out.capacity() - out.len())
        };
        for k in 0..n {
            let i = self.changed[k];
            let r = self.readiness_of(i);
            let id = self.id_of(i);
            if let Some(s) = self.sock_mut(i) {
                s.dirty = false;
                if s.open && s.last_ready != r {
                    s.last_ready = r;
                    out.push((id, r));
                }
            }
        }
        self.changed.drain(..n);
        !self.changed.is_empty()
    }

    pub fn socket_count(&self) -> usize {
        self.live
    }

    /// Checks the socket table's invariants (tests and debugging; it walks everything):
    ///
    /// * `tcp_ports` counts, per local port, the sockets holding it (`port_held`): bound
    ///   sockets, listeners, active opens. Accepted connections hold no port: they share
    ///   their listener's, and may outlive it (TIME-WAIT, an orphan finishing its close), so
    ///   a free port can still be part of a live 4-tuple. Port choice for a connect checks
    ///   `tcp_conns` for that reason.
    /// * `tcp_listen` maps each listening port to its listener (which holds the port).
    /// * `tcp_conns` maps each connection's (local, remote) to the one socket that has it,
    ///   and every connection is there.
    /// * A child not yet accepted is in its listener's accept or half-open queue.
    pub fn check_consistency(&self) -> Result<(), &'static str> {
        let mut held: BTreeMap<(u16, IpAddr), u32> = BTreeMap::new();
        let mut conns = 0;
        for (i, slot) in self.slots.iter().enumerate() {
            let Some(s) = &slot.sock else { continue };
            let Proto::Tcp(t) = &s.proto else { continue };
            if t.port_held {
                *held.entry((t.local.port, t.local.ip)).or_insert(0) += 1;
            }
            match &t.mode {
                TcpMode::Idle => {}
                TcpMode::Listen(_) => {
                    if self.tcp_listen.get(&(t.local.port, t.local.ip)) != Some(&(i as u16)) {
                        return Err("listener missing from tcp_listen");
                    }
                    if !t.port_held {
                        return Err("listener holds no port");
                    }
                }
                TcpMode::Conn(tcb) => {
                    conns += 1;
                    if self.tcp_conns.get(&(tcb.local, tcb.remote)) != Some(&(i as u16)) {
                        return Err("connection missing from tcp_conns");
                    }
                    if t.port_held && t.local != tcb.local {
                        return Err("connection holds another address/port than its own");
                    }
                }
            }
            if let Some(p) = t.parent {
                let queued = match self.proto(p) {
                    Some(Proto::Tcp(TcpSock {
                        mode: TcpMode::Listen(l),
                        ..
                    })) => l.accept_q.contains(&(i as u16)) || l.half_open.contains(&(i as u16)),
                    _ => false,
                };
                if !queued {
                    return Err("unaccepted child not queued by its listener");
                }
            }
        }
        if held != self.tcp_ports {
            return Err("tcp_ports differs from the ports sockets hold");
        }
        if conns != self.tcp_conns.len() {
            return Err("tcp_conns has entries no connection owns");
        }
        if self.tcp_listen.iter().any(|(&(port, ip), &i)| {
            !matches!(
                self.proto(i),
                Some(Proto::Tcp(TcpSock { mode: TcpMode::Listen(_), local, .. }))
                    if local.port == port && local.ip == ip
            )
        }) {
            return Err("tcp_listen entry is not a listener on that address/port");
        }
        Ok(())
    }

    pub fn buffer_bytes(&self) -> usize {
        self.buffer_used
    }

    // --------------------------------------------------------------------------------------
    // Socket API
    // --------------------------------------------------------------------------------------

    pub fn socket(&mut self, kind: Kind) -> Result<SocketId, Error> {
        let proto = match kind {
            Kind::Tcp => Proto::Tcp(TcpSock {
                local: SocketAddr::UNSPECIFIED,
                mode: TcpMode::Idle,
                parent: None,
                port_held: false,
                error: None,
            }),
            k => Proto::Dgram(
                k,
                DgramSock {
                    local: SocketAddr::UNSPECIFIED,
                    remote: None,
                    rxq: VecDeque::new(),
                    rx_bytes: 0,
                    error: None,
                },
            ),
        };
        let i = self.alloc_slot(proto)?;
        self.touched(i);
        Ok(self.id_of(i))
    }

    fn local_ip_ok(&self, ip: IpAddr) -> bool {
        let a = ip.v4();
        a.is_unspecified()
            || a.is_loopback()
            || self
                .ifaces
                .iter()
                .flatten()
                .any(|ifx| ifx.addr.is_some_and(|(x, _)| x == a))
    }

    fn port_conflicts<V>(map: &BTreeMap<(u16, IpAddr), V>, ip: IpAddr, port: u16) -> bool {
        let any = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
        if ip.is_unspecified() {
            map.range((port, any)..=(port, IpAddr::V4(Ipv4Addr::BROADCAST)))
                .next()
                .is_some()
        } else {
            map.contains_key(&(port, ip)) || map.contains_key(&(port, any))
        }
    }

    fn tcp_port_conflicts(&self, ip: IpAddr, port: u16) -> bool {
        Self::port_conflicts(&self.tcp_ports, ip, port)
            || Self::port_conflicts(&self.tcp_listen, ip, port)
    }

    fn take_tcp_port(&mut self, ip: IpAddr, port: u16) {
        *self.tcp_ports.entry((port, ip)).or_insert(0) += 1;
    }

    fn release_tcp_port(&mut self, ip: IpAddr, port: u16) {
        if let Some(c) = self.tcp_ports.get_mut(&(port, ip)) {
            *c -= 1;
            if *c == 0 {
                self.tcp_ports.remove(&(port, ip));
            }
        }
    }

    fn ephemeral_span(&self) -> u32 {
        let (lo, hi) = self.cfg.ephemeral;
        hi.saturating_sub(lo) as u32 + 1
    }

    /// A free ephemeral port for `kind` on `ip` (random start, linear probe).
    fn ephemeral(&mut self, kind: Kind, ip: IpAddr) -> Result<u16, Error> {
        let start = self.rng.below(self.ephemeral_span() as u64) as u32;
        self.ephemeral_from(kind, ip, start, None)
    }

    /// Port for a connection to `remote` (RFC 6056 algorithm 3: a keyed hash of the
    /// destination plus a counter). Consecutive connections to one server walk through the
    /// whole range before a port comes back, so a port is never reused while the server
    /// may still hold the previous connection in TIME-WAIT (a SYN that hits one is
    /// typically answered with RST: "connection refused"; QEMU's user networking does).
    ///
    /// The counter advances for every port tried, not once per connection (as in the RFC):
    /// a connection that skipped a busy port would otherwise leave the port it took as the
    /// next connection's first choice, and once it is closed that next connection to the
    /// same server would get the very 4-tuple the server holds in TIME-WAIT.
    ///
    /// A free port is not enough: the 4-tuple must be free too (RFC 6056 3.3.3). An
    /// accepted connection holds no port of its own (its listener does) and can outlive
    /// the listener, so `(src:port, remote)` may still be a live connection's, typically
    /// one in TIME-WAIT, while `port` is free.
    fn ephemeral_for(&mut self, src: IpAddr, remote: SocketAddr) -> Result<u16, Error> {
        let mut k = [0u8; 6];
        k[..4].copy_from_slice(&remote.ip.v4().0);
        k[4..].copy_from_slice(&remote.port.to_be_bytes());
        let span = self.ephemeral_span();
        let offset = (self.rng.hash(&k) % span as u64) as u32;
        let start = (offset + self.port_counter % span) % span;
        let r = self.ephemeral_from(Kind::Tcp, src, start, Some((src, remote)));
        // `ephemeral_from` takes `start + k` after k busy ports: the next search starts
        // after the port it returned (a failed one tried the whole range).
        let tried = match r {
            Ok(p) => (p.wrapping_sub(self.cfg.ephemeral.0) as u32 + span - start) % span + 1,
            Err(_) => span,
        };
        self.port_counter = (self.port_counter % span + tried) % span;
        r
    }

    /// First port from `start` (an offset in the range) that no conflicting socket of `kind`
    /// holds on `ip` and, with `conn`, that leaves the 4-tuple `(conn.0:port, conn.1)` unused.
    fn ephemeral_from(
        &self,
        kind: Kind,
        ip: IpAddr,
        start: u32,
        conn: Option<(IpAddr, SocketAddr)>,
    ) -> Result<u16, Error> {
        let span = self.ephemeral_span();
        for k in 0..span {
            let p = self
                .cfg
                .ephemeral
                .0
                .wrapping_add(((start + k) % span) as u16);
            let used = match kind {
                Kind::Tcp => {
                    self.tcp_port_conflicts(ip, p)
                        || conn.is_some_and(|(cip, r)| {
                            self.tcp_conns.contains_key(&(SocketAddr::new(cip, p), r))
                        })
                }
                Kind::Udp => Self::port_conflicts(&self.udp_ports, ip, p),
                Kind::Ping => self.ping_ids.contains_key(&p),
            };
            if !used {
                return Ok(p);
            }
        }
        Err(Error::AddrInUse)
    }

    pub fn bind(&mut self, id: SocketId, addr: SocketAddr) -> Result<(), Error> {
        let i = self.lookup(id)?;
        if !self.local_ip_ok(addr.ip) {
            return Err(Error::Unreachable);
        }
        match self.proto(i) {
            Some(Proto::Tcp(t)) => {
                if !matches!(t.mode, TcpMode::Idle) || t.port_held {
                    return Err(Error::BadState);
                }
                let port = match addr.port {
                    0 => self.ephemeral(Kind::Tcp, addr.ip)?,
                    p if self.tcp_port_conflicts(addr.ip, p) => {
                        return Err(Error::AddrInUse);
                    }
                    p => p,
                };
                self.take_tcp_port(addr.ip, port);
                if let Some(Proto::Tcp(t)) = self.proto_mut(i) {
                    t.local = SocketAddr::new(addr.ip, port);
                    t.port_held = true;
                }
            }
            Some(Proto::Dgram(k, d)) => {
                let k = *k;
                if d.local.port != 0 {
                    return Err(Error::BadState);
                }
                let port = match addr.port {
                    0 => self.ephemeral(k, addr.ip)?,
                    p => p,
                };
                if k == Kind::Udp {
                    if Self::port_conflicts(&self.udp_ports, addr.ip, port) {
                        return Err(Error::AddrInUse);
                    }
                    self.udp_ports.insert((port, addr.ip), i);
                } else {
                    if self.ping_ids.contains_key(&port) {
                        return Err(Error::AddrInUse);
                    }
                    self.ping_ids.insert(port, i);
                }
                if let Some(Proto::Dgram(_, d)) = self.proto_mut(i) {
                    d.local = SocketAddr::new(addr.ip, port);
                }
            }
            None => return Err(Error::BadSocket),
        }
        Ok(())
    }

    /// Route MTU for a resolved [`Route`].
    fn mtu_for_route(&self, route: Route) -> usize {
        match route {
            Route::Loopback => self.cfg.loopback_mtu,
            Route::Broadcast(id) | Route::Via(id, _) => {
                self.iface(id).map_or(self.cfg.mtu, |ifx| ifx.mtu)
            }
        }
    }

    /// Route MTU towards `dst`.
    fn mtu_to(&self, dst: Ipv4Addr) -> usize {
        match self.route(dst) {
            Ok(r) => self.mtu_for_route(r),
            Err(_) => self.cfg.mtu,
        }
    }

    /// Routing table lookup:
    /// 1. Loopback (`127.0.0.0/8` or any configured interface's own IPv4 address).
    /// 2. Limited broadcast (`255.255.255.255`): lowest `(configured?, metric, id)` link-up iface.
    /// 3. Connected subnet routes across link-up configured interfaces: longest prefix wins,
    ///    then lowest metric, then lowest [`IfaceId`].
    /// 4. Default routes across link-up configured interfaces with a gateway: lowest metric
    ///    wins, then lowest [`IfaceId`].
    fn route(&self, dst: Ipv4Addr) -> Result<Route, Error> {
        if dst.is_loopback()
            || self
                .ifaces
                .iter()
                .flatten()
                .any(|ifx| ifx.addr.is_some_and(|(a, _)| a == dst))
        {
            return Ok(Route::Loopback);
        }
        if !self.has_any_iface() || !self.has_any_link_up() {
            return Err(Error::NetDown);
        }
        if dst.is_broadcast() {
            let best = self
                .ifaces
                .iter()
                .flatten()
                .filter(|ifx| ifx.link_up)
                .min_by_key(|ifx| (ifx.addr.is_none(), ifx.metric, ifx.id))
                .expect("at least one link-up interface");
            return Ok(Route::Broadcast(best.id));
        }
        if !dst.is_unicast() {
            return Err(Error::Unreachable);
        }
        // Connected routes: longest prefix, then lowest metric, then lowest IfaceId.
        let mut connected: Option<&Iface> = None;
        for ifx in self.ifaces.iter().flatten() {
            if !ifx.link_up {
                continue;
            }
            let Some((a, p)) = ifx.addr else { continue };
            if !a.same_net(dst, p) {
                continue;
            }
            let better = match connected {
                None => true,
                Some(prev) => {
                    let prev_p = prev.addr.map_or(0, |(_, pp)| pp);
                    (core::cmp::Reverse(p), ifx.metric, ifx.id)
                        < (core::cmp::Reverse(prev_p), prev.metric, prev.id)
                }
            };
            if better {
                connected = Some(ifx);
            }
        }
        if let Some(ifx) = connected {
            let (a, p) = ifx.addr.expect("checked above");
            let bcast = Ipv4Addr::from_u32(a.to_u32() | !Ipv4Addr::mask(p).to_u32());
            if dst == bcast {
                return Ok(Route::Broadcast(ifx.id));
            }
            return Ok(Route::Via(ifx.id, dst));
        }
        // Default routes: lowest metric wins; tie: lowest IfaceId.
        let default = self
            .ifaces
            .iter()
            .flatten()
            .filter(|ifx| ifx.link_up && ifx.addr.is_some() && ifx.gateway.is_some())
            .min_by_key(|ifx| (ifx.metric, ifx.id));
        match default {
            Some(ifx) => Ok(Route::Via(ifx.id, ifx.gateway.expect("checked above"))),
            None => Err(Error::Unreachable),
        }
    }

    /// Routes a packet pinned to a specific interface (used for per-interface DHCP so
    /// broadcasts and unicast renewals always leave on that interface).
    fn route_on(&self, id: IfaceId, dst: Ipv4Addr) -> Result<Route, Error> {
        let Some(ifx) = self.iface(id) else {
            return Err(Error::NetDown);
        };
        if !ifx.link_up {
            return Err(Error::NetDown);
        }
        if dst.is_broadcast() {
            return Ok(Route::Broadcast(id));
        }
        if !dst.is_unicast() {
            return Err(Error::Unreachable);
        }
        let Some((a, p)) = ifx.addr else {
            return Err(Error::Unreachable);
        };
        if a.same_net(dst, p) {
            let bcast = Ipv4Addr::from_u32(a.to_u32() | !Ipv4Addr::mask(p).to_u32());
            if dst == bcast {
                return Ok(Route::Broadcast(id));
            }
            return Ok(Route::Via(id, dst));
        }
        match ifx.gateway {
            Some(g) => Ok(Route::Via(id, g)),
            None => Err(Error::Unreachable),
        }
    }

    /// Source address for packets to `dst` via `route`: the outgoing interface's address
    /// (or localhost / `dst` itself on loopback).
    fn source_for(&self, dst: Ipv4Addr, route: Route) -> Ipv4Addr {
        match route {
            Route::Loopback => {
                if dst.is_loopback() {
                    Ipv4Addr::LOCALHOST
                } else {
                    dst
                }
            }
            Route::Broadcast(id) | Route::Via(id, _) => self
                .iface(id)
                .and_then(|ifx| ifx.addr)
                .map_or(Ipv4Addr::UNSPECIFIED, |a| a.0),
        }
    }

    fn isn(&mut self, local: SocketAddr, remote: SocketAddr, now: u64) -> u32 {
        let mut k = [0u8; 12];
        k[0..4].copy_from_slice(&local.ip.v4().0);
        k[4..6].copy_from_slice(&local.port.to_be_bytes());
        k[6..10].copy_from_slice(&remote.ip.v4().0);
        k[10..12].copy_from_slice(&remote.port.to_be_bytes());
        // RFC 6528: a 4 µs clock plus a keyed hash of the connection id.
        ((now / 4000) as u32).wrapping_add(self.rng.hash(&k) as u32)
    }

    fn charge(&self, bytes: usize) -> bool {
        self.buffer_used + bytes <= self.cfg.buffer_budget
    }

    pub fn connect(&mut self, id: SocketId, remote: SocketAddr, now: u64) -> Result<(), Error> {
        self.clock = self.clock.max(now);
        let i = self.lookup(id)?;
        let dst = remote.ip.v4();
        match self.proto(i) {
            Some(Proto::Dgram(k, d)) => {
                let k = *k;
                if !dst.is_unicast() && !dst.is_broadcast() {
                    return Err(Error::Invalid);
                }
                self.route(dst)?;
                if d.local.port == 0 {
                    self.bind(id, SocketAddr::UNSPECIFIED)?;
                }
                if let Some(Proto::Dgram(_, d)) = self.proto_mut(i) {
                    d.remote = Some(remote);
                }
                let _ = k;
                Ok(())
            }
            Some(Proto::Tcp(t)) => {
                match &t.mode {
                    TcpMode::Idle => {}
                    TcpMode::Conn(tcb) if tcb.state == TcpState::SynSent => {
                        return Err(Error::WouldBlock);
                    }
                    _ => return Err(Error::BadState),
                }
                let (held, bound) = (t.port_held, t.local);
                if !dst.is_unicast() || remote.port == 0 {
                    return Err(Error::Invalid);
                }
                if !bound.ip.is_unspecified() && !self.local_ip_ok(bound.ip) {
                    return Err(Error::NetDown);
                }
                let route = self.route(dst)?;
                let p = self.cfg.tcp;
                if !self.charge(p.rx_buf + p.tx_buf) {
                    return Err(Error::NoBuffers);
                }
                let src = if bound.ip.is_unspecified() {
                    IpAddr::V4(self.source_for(dst, route))
                } else {
                    bound.ip
                };
                let port = if held {
                    bound.port
                } else {
                    let p = self.ephemeral_for(src, remote)?;
                    self.take_tcp_port(src, p);
                    p
                };
                let local = SocketAddr::new(src, port);
                // Only for a port the application chose (`ephemeral_for` avoided it).
                if self.tcp_conns.contains_key(&(local, remote)) {
                    if !held {
                        self.release_tcp_port(src, port);
                    }
                    return Err(Error::AddrInUse);
                }
                let iss = self.isn(local, remote, now);
                let mss = (self.mtu_for_route(route) - 40) as u32;
                let mut tcb = Tcb::connect(local, remote, iss, p, mss);
                let tcb = match tcb.alloc_buffers().then(|| TcbBox::new(tcb)).flatten() {
                    Some(t) => t,
                    None => {
                        if !held {
                            self.release_tcp_port(src, port);
                        }
                        return Err(Error::NoMemory);
                    }
                };
                if held && bound.ip != src {
                    self.release_tcp_port(bound.ip, bound.port);
                    self.take_tcp_port(src, port);
                }
                if let Some(Proto::Tcp(t)) = self.proto_mut(i) {
                    t.local = local;
                    t.port_held = true;
                    t.error = None;
                    t.mode = TcpMode::Conn(tcb);
                }
                self.tcp_conns.insert((local, remote), i);
                self.counters.tcp_active_opens += 1;
                self.touched(i);
                Ok(())
            }
            None => Err(Error::BadSocket),
        }
    }

    /// Progress of a TCP connect: `Ok` once established, `WouldBlock` while the handshake
    /// runs, the error if it failed.
    pub fn connect_status(&self, id: SocketId) -> Result<(), Error> {
        let i = self.lookup(id)?;
        match self.proto(i) {
            Some(Proto::Tcp(t)) => match &t.mode {
                TcpMode::Conn(tcb) => match (tcb.error, tcb.state) {
                    (Some(e), _) => Err(e),
                    (None, TcpState::SynSent | TcpState::SynReceived) => Err(Error::WouldBlock),
                    (None, TcpState::Closed) => Err(Error::Reset),
                    _ => Ok(()),
                },
                _ => Err(t.error.unwrap_or(Error::NotConnected)),
            },
            Some(Proto::Dgram(_, d)) => d.remote.map(|_| ()).ok_or(Error::NotConnected),
            None => Err(Error::BadSocket),
        }
    }

    pub fn listen(&mut self, id: SocketId, backlog: usize) -> Result<(), Error> {
        let i = self.lookup(id)?;
        let backlog = backlog.clamp(1, self.cfg.max_backlog);
        let Some(Proto::Tcp(t)) = self.proto(i) else {
            return Err(Error::Invalid);
        };
        match &t.mode {
            TcpMode::Idle => {}
            TcpMode::Listen(_) => {
                if let Some(Proto::Tcp(TcpSock {
                    mode: TcpMode::Listen(l),
                    ..
                })) = self.proto_mut(i)
                {
                    l.backlog = backlog;
                }
                return Ok(());
            }
            TcpMode::Conn(_) => return Err(Error::BadState),
        }
        if !t.port_held {
            return Err(Error::BadState); // bind first (port 0 picks one)
        }
        let local = t.local;
        if Self::port_conflicts(&self.tcp_listen, local.ip, local.port) {
            return Err(Error::AddrInUse);
        }
        self.tcp_listen.insert((local.port, local.ip), i);
        if let Some(Proto::Tcp(t)) = self.proto_mut(i) {
            t.mode = TcpMode::Listen(Listener {
                backlog,
                accept_q: VecDeque::new(),
                half_open: VecDeque::new(),
            });
        }
        self.touched(i);
        Ok(())
    }

    pub fn accept(&mut self, id: SocketId) -> Result<(SocketId, SocketAddr), Error> {
        let i = self.lookup(id)?;
        let c = match self.proto_mut(i) {
            Some(Proto::Tcp(TcpSock {
                mode: TcpMode::Listen(l),
                error,
                ..
            })) => match l.accept_q.pop_front() {
                Some(c) => c,
                None => return Err(error.unwrap_or(Error::WouldBlock)),
            },
            Some(_) => return Err(Error::BadState),
            None => return Err(Error::BadSocket),
        };
        let mut remote = SocketAddr::UNSPECIFIED;
        if let Some(s) = self.sock_mut(c) {
            s.open = true;
        }
        if let Some(Proto::Tcp(t)) = self.proto_mut(c) {
            t.parent = None;
            if let TcpMode::Conn(tcb) = &t.mode {
                remote = tcb.remote;
            }
        }
        self.touched(i);
        self.touched(c);
        Ok((self.id_of(c), remote))
    }

    pub fn send(&mut self, id: SocketId, data: &[u8], now: u64) -> Result<usize, Error> {
        let i = self.lookup(id)?;
        match self.proto_mut(i) {
            Some(Proto::Tcp(t)) => {
                let r = match &mut t.mode {
                    TcpMode::Conn(tcb) => tcb.send(data),
                    _ => Err(t.error.unwrap_or(Error::NotConnected)),
                };
                self.touched(i);
                r
            }
            Some(Proto::Dgram(_, d)) => match d.remote {
                Some(r) => self.send_to(id, data, r, now),
                None => Err(Error::NotConnected),
            },
            None => Err(Error::BadSocket),
        }
    }

    pub fn recv(&mut self, id: SocketId, out: &mut [u8]) -> Result<usize, Error> {
        let i = self.lookup(id)?;
        match self.proto_mut(i) {
            Some(Proto::Tcp(t)) => {
                let r = match &mut t.mode {
                    TcpMode::Conn(tcb) => tcb.recv(out),
                    TcpMode::Listen(_) => Err(Error::NotConnected),
                    TcpMode::Idle => Err(t.error.unwrap_or(Error::NotConnected)),
                };
                self.touched(i);
                r
            }
            Some(Proto::Dgram(..)) => self.recv_from(id, out).map(|(n, _)| n),
            None => Err(Error::BadSocket),
        }
    }

    pub fn send_to(
        &mut self,
        id: SocketId,
        data: &[u8],
        to: SocketAddr,
        now: u64,
    ) -> Result<usize, Error> {
        let _ = now;
        let i = self.lookup(id)?;
        let (kind, local) = match self.proto(i) {
            Some(Proto::Dgram(k, d)) => (*k, d.local),
            Some(Proto::Tcp(_)) => return Err(Error::Invalid),
            None => return Err(Error::BadSocket),
        };
        let dst = to.ip.v4();
        if dst.is_unspecified() || (kind == Kind::Udp && to.port == 0) {
            return Err(Error::Invalid);
        }
        let route = self.route(dst)?;
        let mtu = self.mtu_for_route(route);
        if !local.ip.is_unspecified() && !self.local_ip_ok(local.ip) {
            return Err(Error::NetDown);
        }
        let local = if local.port == 0 {
            self.bind(id, SocketAddr::UNSPECIFIED)?;
            match self.proto(i) {
                Some(Proto::Dgram(_, d)) => d.local,
                _ => return Err(Error::BadSocket),
            }
        } else {
            local
        };
        let src = if local.ip.is_unspecified() {
            self.source_for(dst, route)
        } else {
            local.ip.v4()
        };
        let pkt = match kind {
            Kind::Udp => {
                if data.len() + udp::HEADER_LEN + ipv4::HEADER_LEN > mtu {
                    return Err(Error::TooBig);
                }
                let mut pkt = ctl_buf(udp::HEADER_LEN + data.len()).ok_or(Error::NoMemory)?;
                let t = &mut pkt[ipv4::HEADER_LEN..];
                t[udp::HEADER_LEN..].copy_from_slice(data);
                udp::emit(t, src, dst, local.port, to.port, data.len());
                pkt
            }
            Kind::Ping => {
                // The caller supplies the ICMP header (type 8, code 0, sequence); we set the
                // identifier and the checksum (like Linux ping sockets).
                if data.len() < icmp::HEADER_LEN || data[0] != icmp::ECHO_REQUEST || data[1] != 0 {
                    return Err(Error::Invalid);
                }
                if data.len() + ipv4::HEADER_LEN > mtu {
                    return Err(Error::TooBig);
                }
                let mut pkt = ctl_buf(data.len()).ok_or(Error::NoMemory)?;
                let t = &mut pkt[ipv4::HEADER_LEN..];
                t.copy_from_slice(data);
                t[4..6].copy_from_slice(&local.port.to_be_bytes());
                icmp::fix_checksum(t);
                pkt
            }
            Kind::Tcp => return Err(Error::Invalid),
        };
        let proto = if kind == Kind::Udp {
            ipv4::PROTO_UDP
        } else {
            ipv4::PROTO_ICMP
        };
        self.queue_ctl(src, dst, proto, pkt);
        Ok(data.len())
    }

    /// Largest datagram (payload bytes: after the UDP header, or the whole ICMP message for
    /// ping sockets) a send to `to` (`None`: the connected peer) can carry: the path's MTU,
    /// there is no fragmentation. Lets a caller refuse a datagram before buffering it.
    pub fn datagram_limit(&self, id: SocketId, to: Option<SocketAddr>) -> Result<usize, Error> {
        let i = self.lookup(id)?;
        let (kind, to) = match self.proto(i) {
            Some(Proto::Dgram(k, d)) => (*k, to.or(d.remote).ok_or(Error::NotConnected)?),
            Some(Proto::Tcp(_)) => return Err(Error::Invalid),
            None => return Err(Error::BadSocket),
        };
        let route = self.route(to.ip.v4())?;
        let mtu = self.mtu_for_route(route);
        let hdr = ipv4::HEADER_LEN
            + if kind == Kind::Udp {
                udp::HEADER_LEN
            } else {
                0
            };
        Ok(mtu.saturating_sub(hdr))
    }

    /// Takes the next datagram whole: its bytes as they were queued (no copy, no
    /// allocation) and where it came from (`truncated` is false: the caller truncates).
    pub fn recv_datagram(&mut self, id: SocketId) -> Result<(Vec<u8>, DatagramMeta), Error> {
        let i = self.lookup(id)?;
        let r = match self.proto_mut(i) {
            Some(Proto::Dgram(_, d)) => match d.rxq.pop_front() {
                Some(dg) => {
                    d.rx_bytes -= dg.data.len();
                    let meta = DatagramMeta {
                        from: dg.from,
                        ttl: dg.ttl,
                        truncated: false,
                        len: dg.data.len(),
                    };
                    Ok((dg.data, meta))
                }
                None => match d.error.take() {
                    Some(e) => Err(e),
                    None => Err(Error::WouldBlock),
                },
            },
            Some(Proto::Tcp(_)) => return Err(Error::Invalid),
            None => return Err(Error::BadSocket),
        };
        self.touched(i);
        r
    }

    pub fn recv_from(
        &mut self,
        id: SocketId,
        out: &mut [u8],
    ) -> Result<(usize, DatagramMeta), Error> {
        let i = self.lookup(id)?;
        let r = match self.proto_mut(i) {
            Some(Proto::Dgram(_, d)) => match d.rxq.pop_front() {
                Some(dg) => {
                    d.rx_bytes -= dg.data.len();
                    let n = dg.data.len().min(out.len());
                    out[..n].copy_from_slice(&dg.data[..n]);
                    Ok((
                        n,
                        DatagramMeta {
                            from: dg.from,
                            ttl: dg.ttl,
                            truncated: n < dg.data.len(),
                            len: dg.data.len(),
                        },
                    ))
                }
                None => match d.error.take() {
                    Some(e) => Err(e),
                    None => Err(Error::WouldBlock),
                },
            },
            Some(Proto::Tcp(_)) => return Err(Error::Invalid),
            None => return Err(Error::BadSocket),
        };
        self.touched(i);
        r
    }

    pub fn shutdown(&mut self, id: SocketId, how: Shutdown) -> Result<(), Error> {
        let i = self.lookup(id)?;
        match self.tcb_mut(i) {
            Some(tcb) => {
                if matches!(how, Shutdown::Read | Shutdown::Both) {
                    tcb.shutdown_read();
                }
                if matches!(how, Shutdown::Write | Shutdown::Both) {
                    tcb.shutdown_write();
                }
            }
            None => return Err(Error::NotConnected),
        }
        self.touched(i);
        Ok(())
    }

    /// The application dropped the socket. TCP connections finish in the background
    /// (FIN, TIME-WAIT) and are freed when done; everything else is freed now.
    pub fn close(&mut self, id: SocketId, now: u64) {
        let _ = now;
        let Ok(i) = self.lookup(id) else { return };
        let mut rst = None;
        let mut keep = false;
        if let Some(s) = self.sock_mut(i) {
            s.open = false;
            if let Proto::Tcp(t) = &mut s.proto
                && let TcpMode::Conn(tcb) = &mut t.mode
            {
                rst = tcb.close().map(|r| (tcb.local, tcb.remote, r));
                keep = tcb.state != TcpState::Closed;
            }
        }
        if let Some((l, r, rst)) = rst {
            self.queue_rst(l, r, rst);
        }
        if keep {
            self.touched(i);
        } else {
            self.free_socket(i);
        }
    }

    /// Every socket the stack holds, including orphans finishing their close and accepted-
    /// queue children nobody took yet (diagnostics, system monitors).
    /// (Stops short if `out` cannot grow.)
    pub fn sockets(&self, out: &mut Vec<SocketSummary>) {
        let _ = self.sockets_from(0, usize::MAX, out);
    }

    /// Like [`sockets`](Self::sockets), a batch at a time: at most `max` sockets from table
    /// position `from` on (0 to start); returns where the next batch starts, `None` after
    /// the last. `out` grows by at most `max` (fallibly: it stops short when memory runs
    /// out). Sockets made or freed between batches may be missed or seen once.
    pub fn sockets_from(
        &self,
        from: usize,
        max: usize,
        out: &mut Vec<SocketSummary>,
    ) -> Option<usize> {
        let mut taken = 0;
        for (i, slot) in self.slots.iter().enumerate().skip(from) {
            let Some(s) = &slot.sock else { continue };
            if taken == max || out.try_reserve(1).is_err() {
                return Some(i);
            }
            taken += 1;
            let mut e = SocketSummary {
                id: SocketId::new(i, slot.generation),
                kind: Kind::Tcp,
                tcp_state: None,
                local: SocketAddr::UNSPECIFIED,
                remote: None,
                open: s.open,
                unaccepted: false,
                recv_queued: 0,
                send_queued: 0,
                buffer_bytes: s.buf_bytes,
                created: s.created,
                deadline: s.timer,
            };
            match &s.proto {
                Proto::Tcp(t) => {
                    e.local = t.local;
                    e.unaccepted = t.parent.is_some();
                    match &t.mode {
                        TcpMode::Idle => e.tcp_state = Some(TcpState::Closed),
                        TcpMode::Listen(l) => {
                            e.tcp_state = Some(TcpState::Listen);
                            e.recv_queued = l.accept_q.len();
                        }
                        TcpMode::Conn(tcb) => {
                            e.tcp_state = Some(tcb.state);
                            e.local = tcb.local;
                            e.remote = Some(tcb.remote);
                            e.recv_queued = tcb.recv_queued();
                            e.send_queued = tcb.send_queued();
                        }
                    }
                }
                Proto::Dgram(k, d) => {
                    e.kind = *k;
                    e.local = d.local;
                    e.remote = d.remote;
                    e.recv_queued = d.rx_bytes;
                }
            }
            out.push(e);
        }
        None
    }

    /// Tests: each buffer of connection `id` may hold at most `pages` pages at once (taking
    /// one more fails like an allocator that has none).
    #[doc(hidden)]
    pub fn set_page_limit(&mut self, id: SocketId, pages: usize) -> Result<(), Error> {
        let i = self.lookup(id)?;
        let tcb = self.tcb_mut(i).ok_or(Error::NotConnected)?;
        tcb.set_page_limit(pages);
        Ok(())
    }

    /// Buffer memory the stack's connections hold now (pages present; [`buffer_bytes`]
    /// (Self::buffer_bytes) is what they reserved).
    pub fn resident_buffer_bytes(&self) -> usize {
        self.slots
            .iter()
            .filter_map(|s| match &s.sock.as_ref()?.proto {
                Proto::Tcp(TcpSock {
                    mode: TcpMode::Conn(t),
                    ..
                }) => Some(t.resident_bytes()),
                Proto::Dgram(_, d) => Some(d.rx_bytes),
                _ => None,
            })
            .sum()
    }

    pub fn socket_info(&self, id: SocketId) -> Result<SocketInfo, Error> {
        let i = self.lookup(id)?;
        let mut si = SocketInfo::default();
        match self.proto(i) {
            Some(Proto::Tcp(t)) => {
                si.kind = Some(Kind::Tcp);
                si.local = t.local;
                si.error = t.error;
                match &t.mode {
                    TcpMode::Idle => si.tcp_state = Some(TcpState::Closed),
                    TcpMode::Listen(l) => {
                        si.tcp_state = Some(TcpState::Listen);
                        si.recv_queued = l.accept_q.len();
                    }
                    TcpMode::Conn(tcb) => {
                        si.tcp_state = Some(tcb.state);
                        si.local = tcb.local;
                        si.remote = Some(tcb.remote);
                        si.recv_queued = tcb.recv_queued();
                        si.send_queued = tcb.send_queued();
                        si.error = tcb.error;
                        si.mss = tcb.mss();
                        si.cwnd = tcb.cwnd();
                        si.srtt_ns = tcb.srtt_ns();
                        si.rto_ns = tcb.rto_ns();
                        si.retransmits = tcb.stats.retransmits;
                    }
                }
            }
            Some(Proto::Dgram(k, d)) => {
                si.kind = Some(*k);
                si.local = d.local;
                si.remote = d.remote;
                si.recv_queued = d.rx_bytes;
                si.error = d.error;
            }
            None => return Err(Error::BadSocket),
        }
        Ok(si)
    }

    // --------------------------------------------------------------------------------------
    // Input
    // --------------------------------------------------------------------------------------

    fn count_rx_dropped(&mut self, id: Option<IfaceId>) {
        self.counters.rx_dropped += 1;
        if let Some(ifx) = id.and_then(|id| self.iface_mut(id)) {
            ifx.counters.rx_dropped += 1;
        }
    }

    fn count_rx_error(&mut self, id: Option<IfaceId>) {
        self.counters.rx_errors += 1;
        if let Some(ifx) = id.and_then(|id| self.iface_mut(id)) {
            ifx.counters.rx_errors += 1;
        }
    }

    fn count_fragment_dropped(&mut self, id: Option<IfaceId>) {
        self.counters.fragments_dropped += 1;
        if let Some(ifx) = id.and_then(|id| self.iface_mut(id)) {
            ifx.counters.fragments_dropped += 1;
        }
    }

    fn count_arp_failure(&mut self, id: IfaceId) {
        self.counters.arp_failures += 1;
        if let Some(ifx) = self.iface_mut(id) {
            ifx.counters.arp_failures += 1;
        }
    }

    /// Handles one received Ethernet frame on interface 0 (single-interface compatibility
    /// wrapper).
    pub fn ingest(&mut self, frame: &[u8], now: u64) {
        self.ingest_on(IfaceId::PRIMARY, frame, now);
    }

    /// Handles one received Ethernet frame arriving on interface `id`.
    ///
    /// L2 destination MAC filtering, ARP, and DHCP are strictly scoped to `id`. IPv4
    /// destination matching uses the weak host model (see module docs): a packet addressed to
    /// any configured interface's IP is accepted even when it arrives on a different interface.
    pub fn ingest_on(&mut self, id: IfaceId, frame: &[u8], now: u64) {
        self.clock = self.clock.max(now);
        self.counters.rx_frames += 1;
        self.counters.rx_bytes += frame.len() as u64;
        let Some(mac) = self.iface_mut(id).map(|ifx| {
            ifx.counters.rx_frames += 1;
            ifx.counters.rx_bytes += frame.len() as u64;
            ifx.mac
        }) else {
            self.counters.rx_dropped += 1;
            return;
        };
        let Some(f) = eth::parse(frame) else {
            self.count_rx_error(Some(id));
            return;
        };
        if f.dst != mac && !f.dst.is_broadcast() {
            self.count_rx_dropped(Some(id));
            return;
        }
        match f.ethertype {
            eth::TYPE_ARP => self.arp_input(id, f.payload, now),
            eth::TYPE_IPV4 => self.ip_input(Some(id), f.payload, now),
            _ => self.count_rx_dropped(Some(id)),
        }
    }

    fn arp_input(&mut self, id: IfaceId, b: &[u8], now: u64) {
        let Some(p) = wire::arp::parse(b) else {
            self.count_rx_error(Some(id));
            return;
        };
        let resolved = {
            let Some(ifx) = self.iface_mut(id) else {
                return;
            };
            let Some((me, _)) = ifx.addr else {
                return;
            };
            if p.tpa == me {
                let r = ifx.arp.insert(p.spa, p.sha, now);
                if p.op == wire::arp::OP_REQUEST
                    && p.sha.is_unicast()
                    && ifx.arp_out.len() < MAX_ARP_OUT
                {
                    ifx.arp_out.push_back(wire::arp::Packet {
                        op: wire::arp::OP_REPLY,
                        sha: ifx.mac,
                        spa: me,
                        tha: p.sha,
                        tpa: p.spa,
                    });
                }
                r
            } else {
                ifx.arp.refresh(p.spa, p.sha, now)
            }
        };
        if resolved {
            self.wake_arp_waiters(id, p.spa);
        }
    }

    fn wake_arp_waiters(&mut self, id: IfaceId, ip: Ipv4Addr) {
        let mut k = 0;
        while k < self.arp_wait.len() {
            if self.arp_wait[k].0 == id && self.arp_wait[k].1 == ip {
                let (_, _, i) = self.arp_wait.swap_remove(k);
                if let Some(s) = self.sock_mut(i)
                    && !s.in_txq
                {
                    s.in_txq = true;
                    self.txq.push_back(i);
                }
            } else {
                k += 1;
            }
        }
    }

    /// Weak host model: returns true if `dst` is limited broadcast, any configured
    /// interface's own IPv4 address, or any configured interface's directed subnet broadcast.
    fn is_local_dst(&self, dst: Ipv4Addr) -> bool {
        if dst.is_broadcast() {
            return true;
        }
        self.ifaces.iter().flatten().any(|ifx| match ifx.addr {
            Some((a, p)) => {
                dst == a || dst == Ipv4Addr::from_u32(a.to_u32() | !Ipv4Addr::mask(p).to_u32())
            }
            None => false,
        })
    }

    fn ip_input(&mut self, rx_iface: Option<IfaceId>, b: &[u8], now: u64) {
        let from_loopback = rx_iface.is_none();
        let (h, payload) = match ipv4::parse(b) {
            Ok(v) => v,
            Err(_) => {
                self.count_rx_error(rx_iface);
                return;
            }
        };
        if h.fragment {
            self.count_fragment_dropped(rx_iface);
            return;
        }
        let rx_unconfigured = rx_iface
            .and_then(|id| self.iface(id))
            .is_some_and(|ifx| ifx.addr.is_none());
        let for_us = if from_loopback {
            true
        } else {
            // Weak host model: accept packets for any of our configured addresses, plus
            // unicast/broadcast UDP DHCP replies on an interface before DHCP completes.
            self.is_local_dst(h.dst)
                || (rx_unconfigured && h.proto == ipv4::PROTO_UDP && !h.dst.is_multicast())
        };
        if !for_us || (!from_loopback && (h.src.is_loopback() || h.src.is_broadcast())) {
            self.count_rx_dropped(rx_iface);
            return;
        }
        match h.proto {
            ipv4::PROTO_ICMP => self.icmp_input(rx_iface, &h, payload, now),
            ipv4::PROTO_UDP => self.udp_input(rx_iface, &h, payload, now),
            ipv4::PROTO_TCP => self.tcp_input(rx_iface, &h, payload, now),
            _ => {
                self.count_rx_dropped(rx_iface);
                if !h.dst.is_broadcast() {
                    self.icmp_error(&h, b, icmp::CODE_PROTO_UNREACHABLE);
                }
            }
        }
    }

    /// Queues an ICMP destination-unreachable about datagram `orig` (header + payload).
    fn icmp_error(&mut self, h: &ipv4::Header, orig: &[u8], code: u8) {
        if !h.src.is_unicast() || h.dst.is_broadcast() {
            return;
        }
        let src = if h.dst.is_loopback() {
            h.dst
        } else if let Ok(r) = self.route(h.src) {
            self.source_for(h.src, r)
        } else {
            return;
        };
        let quote = orig.len().min(ipv4::HEADER_LEN + 8 + 40);
        let Some(mut pkt) = ctl_buf(icmp::HEADER_LEN + quote) else {
            return;
        };
        let t = &mut pkt[ipv4::HEADER_LEN..];
        t[icmp::HEADER_LEN..].copy_from_slice(&orig[..quote]);
        icmp::emit(t, icmp::DEST_UNREACHABLE, code, [0; 4], quote);
        self.queue_ctl(src, h.src, ipv4::PROTO_ICMP, pkt);
    }

    fn icmp_input(&mut self, rx_iface: Option<IfaceId>, h: &ipv4::Header, b: &[u8], now: u64) {
        let _ = now;
        let Some(m) = icmp::parse(b) else {
            self.count_rx_error(rx_iface);
            return;
        };
        match m.ty {
            icmp::ECHO_REQUEST if m.code == 0 => {
                if h.dst.is_broadcast() || !h.src.is_unicast() {
                    return; // no smurf amplification
                }
                let Some(mut pkt) = ctl_buf(b.len()) else {
                    return;
                };
                let t = &mut pkt[ipv4::HEADER_LEN..];
                t.copy_from_slice(b);
                t[0] = icmp::ECHO_REPLY;
                icmp::fix_checksum(t);
                self.counters.icmp_echo_replies += 1;
                self.queue_ctl(h.dst, h.src, ipv4::PROTO_ICMP, pkt);
            }
            icmp::ECHO_REPLY => {
                let id = m.echo_id();
                if let Some(&i) = self.ping_ids.get(&id) {
                    self.deliver_dgram(i, SocketAddr::v4(h.src, id), h.ttl, b);
                }
            }
            icmp::DEST_UNREACHABLE => {
                let Some((proto, qsrc, qdst, sport, dport)) = icmp::quoted(m.payload) else {
                    return;
                };
                let err = match m.code {
                    icmp::CODE_PORT_UNREACHABLE | icmp::CODE_PROTO_UNREACHABLE => Error::Refused,
                    _ => Error::Unreachable,
                };
                match proto {
                    ipv4::PROTO_TCP => {
                        let key = (SocketAddr::v4(qsrc, sport), SocketAddr::v4(qdst, dport));
                        if let Some(&i) = self.tcp_conns.get(&key)
                            && let Some(tcb) = self.tcb_mut(i)
                            && tcb.state == TcpState::SynSent
                        {
                            // Hard error while connecting (RFC 1122 4.2.3.9 allows aborting).
                            tcb.error = Some(err);
                            let _ = tcb.abort();
                            self.touched(i);
                        }
                    }
                    ipv4::PROTO_UDP => {
                        let target = self
                            .udp_ports
                            .get(&(sport, IpAddr::V4(qsrc)))
                            .or_else(|| {
                                self.udp_ports
                                    .get(&(sport, IpAddr::V4(Ipv4Addr::UNSPECIFIED)))
                            })
                            .copied();
                        if let Some(i) = target
                            && let Some(Proto::Dgram(_, d)) = self.proto_mut(i)
                            && d.remote.is_some_and(|r| r == SocketAddr::v4(qdst, dport))
                        {
                            d.error = Some(err);
                            self.touched(i);
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn deliver_dgram(&mut self, i: u16, from: SocketAddr, ttl: u8, data: &[u8]) {
        let cap = self.cfg.udp_rx_buf;
        let budget_ok = self.charge(data.len());
        let Some(Proto::Dgram(_, d)) = self.proto_mut(i) else {
            return;
        };
        if let Some(r) = d.remote
            && r != from
        {
            return; // connected sockets only hear their peer
        }
        if d.rx_bytes + data.len() > cap || d.rxq.len() >= 256 || !budget_ok {
            self.counters.rx_dropped += 1;
            return;
        }
        let mut v = Vec::new();
        if v.try_reserve_exact(data.len()).is_err() || d.rxq.try_reserve(1).is_err() {
            self.counters.rx_dropped += 1;
            return;
        }
        v.extend_from_slice(data);
        d.rx_bytes += data.len();
        d.rxq.push_back(Datagram { from, ttl, data: v });
        self.touched(i);
    }

    fn udp_input(&mut self, rx_iface: Option<IfaceId>, h: &ipv4::Header, b: &[u8], now: u64) {
        let Some(u) = udp::parse(b, h.src, h.dst) else {
            self.count_rx_error(rx_iface);
            return;
        };
        if u.dst_port == dhcp::CLIENT_PORT
            && u.src_port == dhcp::SERVER_PORT
            && let Some(id) = rx_iface
            && let Some(ifx) = self.iface_mut(id)
            && ifx.mode == AddrMode::Dhcp
        {
            let (out, ev) = ifx.dhcp.input(u.payload, now);
            self.dhcp_event(id, ev, now);
            if let Some(o) = out {
                self.queue_dhcp(id, o);
            }
            return;
        }
        if rx_iface.is_some() && (!self.has_any_addr() || !self.is_local_dst(h.dst)) {
            return;
        }
        let any = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
        if h.dst.is_broadcast() {
            let recipients: Vec<u16> = self
                .udp_ports
                .range((u.dst_port, any)..=(u.dst_port, IpAddr::V4(Ipv4Addr::BROADCAST)))
                .map(|(_, &i)| i)
                .collect();
            if recipients.is_empty() {
                self.counters.udp_no_port += 1;
            } else {
                for i in recipients {
                    self.deliver_dgram(i, SocketAddr::v4(h.src, u.src_port), h.ttl, u.payload);
                }
            }
            return;
        }
        let target = self
            .udp_ports
            .get(&(u.dst_port, IpAddr::V4(h.dst)))
            .or_else(|| self.udp_ports.get(&(u.dst_port, any)))
            .copied();
        match target {
            Some(i) => {
                self.deliver_dgram(i, SocketAddr::v4(h.src, u.src_port), h.ttl, u.payload);
            }
            None => {
                self.counters.udp_no_port += 1;
                if !h.dst.is_broadcast() {
                    // Rebuild the original datagram for the quote.
                    let mut orig = vec![0u8; ipv4::HEADER_LEN];
                    ipv4::emit(
                        &mut orig,
                        h.src,
                        h.dst,
                        ipv4::PROTO_UDP,
                        h.ttl,
                        h.id,
                        b.len(),
                    );
                    orig.extend_from_slice(&b[..b.len().min(8)]);
                    self.icmp_error(h, &orig, icmp::CODE_PORT_UNREACHABLE);
                }
            }
        }
    }

    fn tcp_input(&mut self, rx_iface: Option<IfaceId>, h: &ipv4::Header, b: &[u8], now: u64) {
        let Some(seg) = wire::tcp::parse(b, h.src, h.dst) else {
            self.count_rx_error(rx_iface);
            return;
        };
        if !h.src.is_unicast() || h.dst.is_broadcast() || seg.src_port == 0 || seg.dst_port == 0 {
            self.count_rx_dropped(rx_iface);
            return;
        }
        let local = SocketAddr::v4(h.dst, seg.dst_port);
        let remote = SocketAddr::v4(h.src, seg.src_port);
        if let Some(&i) = self.tcp_conns.get(&(local, remote)) {
            let (state, rcv_ok) = match self.tcb_mut(i) {
                Some(t) => (t.state, true),
                None => (TcpState::Closed, false),
            };
            if !rcv_ok {
                return;
            }
            let new_syn = seg.has(wire::tcp::SYN) && !seg.has(wire::tcp::ACK);
            if state == TcpState::TimeWait && new_syn {
                // A new incarnation of the connection (RFC 9293 3.10.7.4 / RFC 6191):
                // drop the old one and let a listener take the SYN.
                self.free_socket(i);
            } else {
                self.tcp_conn_input(i, &seg, now);
                return;
            }
        }
        let any = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
        let listener = self
            .tcp_listen
            .get(&(local.port, local.ip))
            .or_else(|| self.tcp_listen.get(&(local.port, any)))
            .copied();
        if let Some(l) = listener {
            self.tcp_listen_input(l, local, remote, &seg, now);
            return;
        }
        if !seg.has(wire::tcp::RST) {
            let rst = tcp::rst_for(&seg, local, remote);
            self.queue_rst(local, remote, rst);
        }
    }

    fn tcp_conn_input(&mut self, i: u16, seg: &wire::tcp::Segment, now: u64) {
        let p = self.cfg.tcp;
        let budget = self.charge(p.rx_buf + p.tx_buf);
        let parent = match self.proto(i) {
            Some(Proto::Tcp(t)) => t.parent,
            _ => None,
        };
        let (state0, needs_alloc, completes) = match self.tcb_mut(i) {
            Some(t) => (
                t.state,
                t.state == TcpState::SynReceived && !t.rx.is_allocated(),
                t.completes_handshake(seg),
            ),
            None => return,
        };
        if completes {
            // Room in the accept queue? If not, ignore the ACK (the peer retransmits; Linux
            // does the same) rather than accepting a connection nobody can take.
            if let Some(pi) = parent
                && let Some(Proto::Tcp(TcpSock {
                    mode: TcpMode::Listen(l),
                    ..
                })) = self.proto(pi)
                && l.accept_q.len() >= l.backlog
            {
                self.counters.tcp_listen_drops += 1;
                return;
            }
            // No memory for its buffers: the same. The peer already considers the connection
            // established (it may have queued data on it), so a reset would kill an open
            // connection over a shortage that is usually transient (closes not processed yet);
            // our SYN-ACK retransmissions and the peer's data retransmissions bring the ACK
            // back, and a shortage that lasts ends in the SYN-RECEIVED timeout. Linux drops
            // the ACK as well (`tcp_abort_on_overflow` off).
            if needs_alloc && !(budget && self.tcb_mut(i).is_some_and(|t| t.alloc_buffers())) {
                self.counters.tcp_listen_drops += 1;
                return;
            }
        }
        let Some(tcb) = self.tcb_mut(i) else { return };
        let rst = tcb.input(seg, now);
        let (state, l, r) = (tcb.state, tcb.local, tcb.remote);
        let stats = tcb.stats;
        let _ = stats;
        if let Some(rst) = rst {
            self.queue_rst(l, r, rst);
        }
        if state0 == TcpState::SynReceived
            && state != TcpState::SynReceived
            && let Some(pi) = parent
            && let Some(Proto::Tcp(TcpSock {
                mode: TcpMode::Listen(lst),
                ..
            })) = self.proto_mut(pi)
        {
            {
                lst.half_open.retain(|&c| c != i);
                if state != TcpState::Closed {
                    lst.accept_q.push_back(i);
                }
                self.counters.tcp_passive_opens += 1;
                self.touched(pi);
            }
        }
        self.touched(i);
    }

    fn tcp_listen_input(
        &mut self,
        l: u16,
        local: SocketAddr,
        remote: SocketAddr,
        seg: &wire::tcp::Segment,
        now: u64,
    ) {
        use wire::tcp::{ACK, RST, SYN};
        if seg.has(RST) {
            return;
        }
        if seg.has(ACK) {
            let rst = tcp::rst_for(seg, local, remote);
            self.queue_rst(local, remote, rst);
            return;
        }
        if !seg.has(SYN) {
            return;
        }
        // Bound the half-open queue: the oldest SYN-RECEIVED child makes room (a SYN flood
        // only ever costs `max_half_open` small TCBs per listener).
        let oldest = match self.proto(l) {
            Some(Proto::Tcp(TcpSock {
                mode: TcpMode::Listen(lst),
                ..
            })) => (lst.half_open.len() >= self.cfg.max_half_open).then(|| lst.half_open[0]),
            _ => return,
        };
        if let Some(o) = oldest {
            self.counters.tcp_listen_drops += 1;
            self.free_socket(o);
        }
        let iss = self.isn(local, remote, now);
        let mss = (self.mtu_to(remote.ip.v4()).saturating_sub(40)).max(64) as u32;
        let Some(tcb) = TcbBox::new(Tcb::accept_syn(local, remote, iss, self.cfg.tcp, mss, seg))
        else {
            self.counters.tcp_listen_drops += 1;
            return;
        };
        let c = match self.alloc_slot(Proto::Tcp(TcpSock {
            local,
            mode: TcpMode::Conn(tcb),
            parent: Some(l),
            port_held: false,
            error: None,
        })) {
            Ok(c) => c,
            Err(_) => {
                self.counters.tcp_listen_drops += 1;
                return;
            }
        };
        if let Some(s) = self.sock_mut(c) {
            s.open = false; // nobody holds it until accepted
        }
        self.tcp_conns.insert((local, remote), c);
        if let Some(Proto::Tcp(TcpSock {
            mode: TcpMode::Listen(lst),
            ..
        })) = self.proto_mut(l)
        {
            lst.half_open.push_back(c);
        }
        self.touched(c);
    }

    // --------------------------------------------------------------------------------------
    // Output
    // --------------------------------------------------------------------------------------

    fn queue_ctl(&mut self, src: Ipv4Addr, dst: Ipv4Addr, proto: u8, data: Vec<u8>) {
        self.queue_ctl_on(None, src, dst, proto, data);
    }

    fn queue_ctl_on(
        &mut self,
        iface: Option<IfaceId>,
        src: Ipv4Addr,
        dst: Ipv4Addr,
        proto: u8,
        data: Vec<u8>,
    ) {
        if self.ctlq.len() >= MAX_CTL || self.ctl_bytes + data.len() > MAX_CTL_BYTES {
            self.count_tx_dropped(iface);
            return;
        }
        if self.ctlq.try_reserve(1).is_err() {
            self.count_tx_dropped(iface);
            return;
        }
        self.ctl_bytes += data.len();
        self.ctlq.push_back(CtlPkt {
            iface,
            src,
            dst,
            proto,
            data,
        });
    }

    fn queue_rst(&mut self, local: SocketAddr, remote: SocketAddr, r: wire::tcp::Repr) {
        let Some(mut pkt) = ctl_buf(wire::tcp::HEADER_LEN) else {
            return;
        };
        let (src, dst) = (local.ip.v4(), remote.ip.v4());
        wire::tcp::emit(&mut pkt[ipv4::HEADER_LEN..], &r, src, dst, 0);
        self.counters.tcp_resets_sent += 1;
        self.queue_ctl(src, dst, ipv4::PROTO_TCP, pkt);
    }

    fn queue_dhcp(&mut self, id: IfaceId, o: dhcp::Outgoing) {
        let src = if o.dst.is_broadcast() {
            Ipv4Addr::UNSPECIFIED
        } else {
            self.iface_addr(id).map_or(Ipv4Addr::UNSPECIFIED, |a| a.0)
        };
        let Some(mut pkt) = ctl_buf(udp::HEADER_LEN + o.payload.len()) else {
            return;
        };
        let t = &mut pkt[ipv4::HEADER_LEN..];
        t[udp::HEADER_LEN..].copy_from_slice(&o.payload);
        udp::emit(
            t,
            src,
            o.dst,
            dhcp::CLIENT_PORT,
            dhcp::SERVER_PORT,
            o.payload.len(),
        );
        self.queue_ctl_on(Some(id), src, o.dst, ipv4::PROTO_UDP, pkt);
    }

    fn dhcp_event(&mut self, id: IfaceId, ev: dhcp::Event, now: u64) {
        let _ = now;
        match ev {
            dhcp::Event::None => {}
            dhcp::Event::Bound(l) => {
                self.set_addr_on(id, Some((l.addr, l.prefix)));
                if let Some(ifx) = self.iface_mut(id) {
                    ifx.gateway = l.router;
                    ifx.dns = l.dns;
                }
            }
            dhcp::Event::Lost => {
                self.set_addr_on(id, None);
                if let Some(ifx) = self.iface_mut(id) {
                    ifx.gateway = None;
                    ifx.dns = [None; dhcp::MAX_DNS];
                }
            }
        }
    }

    /// The IPv4 identification of an outgoing datagram: always 0. Every datagram we send is
    /// atomic (DF set, never fragmented), and RFC 6864 section 4.1 gives the field of an
    /// atomic datagram no meaning and lets the source set any value. A counter shared by all
    /// traffic (what this used to be) lets anyone who can make us send count our packets or
    /// run an idle scan through us; a constant reveals nothing.
    fn next_ip_id(&mut self) -> u16 {
        0
    }

    /// Writes Ethernet + IPv4 headers in front of a transport payload at
    /// `buf[eth::HEADER_LEN + ipv4::HEADER_LEN..][..len]`; returns the frame length.
    fn finish_frame(
        &mut self,
        id: IfaceId,
        buf: &mut [u8],
        dst_mac: MacAddr,
        addrs: (Ipv4Addr, Ipv4Addr),
        proto: u8,
        len: usize,
    ) -> usize {
        let mac = self.iface(id).map_or(MacAddr::ZERO, |ifx| ifx.mac);
        eth::emit(buf, dst_mac, mac, eth::TYPE_IPV4);
        let ip_id = self.next_ip_id();
        ipv4::emit(
            &mut buf[eth::HEADER_LEN..],
            addrs.0,
            addrs.1,
            proto,
            ipv4::DEFAULT_TTL,
            ip_id,
            len,
        );
        let mut n = eth::HEADER_LEN + ipv4::HEADER_LEN + len;
        // Minimum Ethernet payload: pad short frames (not every device does it for us).
        if n < 60 {
            buf[n..60].fill(0);
            n = 60;
        }
        n
    }

    /// Queues a looped-back packet: `p` is the transport packet behind
    /// `ipv4::HEADER_LEN` bytes of room for the IP header, written here.
    fn loop_push(&mut self, mut p: Vec<u8>, src: Ipv4Addr, dst: Ipv4Addr, proto: u8) {
        if self.loopq.len() >= MAX_LOOP || self.loopq.try_reserve(1).is_err() {
            self.counters.tx_dropped += 1;
            return;
        }
        let len = p.len() - ipv4::HEADER_LEN;
        let id = self.next_ip_id();
        ipv4::emit(&mut p, src, dst, proto, ipv4::DEFAULT_TTL, id, len);
        self.counters.loopback_packets += 1;
        self.loopq.push_back(p);
    }

    /// Next-hop MAC for `nh` on interface `id`, or queues an ARP request on `id`.
    fn neighbour(&mut self, id: IfaceId, nh: Ipv4Addr, now: u64) -> Option<MacAddr> {
        let res = self.iface_mut(id)?.arp.resolve(nh, now);
        match res {
            Resolve::Known(m) => Some(m),
            Resolve::Request => {
                self.arp_request(id, nh);
                None
            }
            Resolve::Wait | Resolve::Failed => None,
        }
    }

    fn arp_request(&mut self, id: IfaceId, ip: Ipv4Addr) {
        let Some(ifx) = self.iface_mut(id) else {
            return;
        };
        let Some((me, _)) = ifx.addr else {
            return;
        };
        if ifx.arp_out.len() < MAX_ARP_OUT {
            ifx.arp_out.push_back(wire::arp::Packet {
                op: wire::arp::OP_REQUEST,
                sha: ifx.mac,
                spa: me,
                tha: MacAddr::ZERO,
                tpa: ip,
            });
        }
    }

    fn route_ctl(&self, c: &CtlPkt) -> Result<Route, Error> {
        match c.iface {
            Some(pin) => self.route_on(pin, c.dst),
            None => self.route(c.dst),
        }
    }

    /// Sends what can be sent on interface 0 (single-interface compatibility wrapper).
    pub fn transmit(&mut self, link: &mut dyn Link, now: u64) {
        self.transmit_on(IfaceId::PRIMARY, link, now);
    }

    /// Sends what can be sent on interface `id` (plus any queued loopback packets): ARP for
    /// `id`, control packets routing via `id`, then TCP segments routing via `id`. Packets
    /// destined for other interfaces stay queued for their own `transmit_on` call. Stops when
    /// `link` is full.
    pub fn transmit_on(&mut self, id: IfaceId, link: &mut dyn Link, now: u64) {
        let has_ifx = self.iface(id).is_some();
        // ARP first: everything else on this interface may be waiting for it.
        if has_ifx && !self.flush_arp(id, link) {
            return;
        }
        // Control packets, in order, skipping those for other interfaces or awaiting ARP.
        let mut k = 0;
        while k < self.ctlq.len() {
            let (pinned, src, dst, proto) = {
                let c = &self.ctlq[k];
                (c.iface, c.src, c.dst, c.proto)
            };
            if let Some(pin) = pinned
                && pin != id
            {
                k += 1;
                continue;
            }
            let route = match self.route_ctl(&self.ctlq[k]) {
                Ok(r) => r,
                Err(_)
                    if dst.is_broadcast()
                        && pinned.unwrap_or(id) == id
                        && self.iface(id).is_some_and(|ifx| ifx.link_up) =>
                {
                    Route::Broadcast(id)
                }
                Err(_) => {
                    self.drop_ctl(k);
                    continue;
                }
            };
            let mac = match route {
                Route::Loopback => {
                    let c = self.ctlq.remove(k).expect("index valid");
                    self.ctl_bytes -= c.data.len();
                    self.loop_push(c.data, src, dst, proto);
                    continue;
                }
                Route::Broadcast(out_id) => {
                    if out_id != id {
                        k += 1;
                        continue;
                    }
                    MacAddr::BROADCAST
                }
                Route::Via(out_id, nh) => {
                    if out_id != id {
                        k += 1;
                        continue;
                    }
                    match self.neighbour(id, nh, now) {
                        Some(m) => m,
                        None => {
                            if self
                                .iface(id)
                                .is_some_and(|ifx| ifx.arp.failed(nh, now))
                            {
                                self.count_arp_failure(id);
                                self.drop_ctl(k);
                            } else {
                                k += 1;
                            }
                            continue;
                        }
                    }
                }
            };
            let Some(buf) = link.tx_buffer() else { return };
            let c = &self.ctlq[k];
            let off = eth::HEADER_LEN + ipv4::HEADER_LEN;
            let len = c.data.len() - ipv4::HEADER_LEN;
            if off + len > buf.len() {
                self.drop_ctl(k);
                continue;
            }
            buf[off..off + len].copy_from_slice(&c.data[ipv4::HEADER_LEN..]);
            let n = self.finish_frame(id, buf, mac, (src, dst), proto, len);
            link.commit(n);
            self.count_tx(id, n);
            let c = self.ctlq.remove(k).expect("index valid");
            self.ctl_bytes -= c.data.len();
        }
        // TCP: visit each queued socket at most once; requeue sockets for other interfaces.
        let mut rounds = self.txq.len();
        while rounds > 0 {
            rounds -= 1;
            let Some(i) = self.txq.pop_front() else { break };
            if let Some(s) = self.sock_mut(i) {
                s.in_txq = false;
            } else {
                continue;
            }
            match self.tcp_output(i, id, link, now) {
                TcpEmit::Done => {}
                TcpEmit::OtherIface => {
                    if let Some(s) = self.sock_mut(i)
                        && !s.in_txq
                    {
                        s.in_txq = true;
                        self.txq.push_back(i);
                    }
                    continue;
                }
                TcpEmit::LinkFull => {
                    // Link full: retry this socket first next time.
                    if let Some(s) = self.sock_mut(i)
                        && !s.in_txq
                    {
                        s.in_txq = true;
                        self.txq.push_front(i);
                    }
                    self.touched(i);
                    return;
                }
            }
            self.touched(i);
        }
        // Requests queued while routing the packets above.
        if has_ifx {
            self.flush_arp(id, link);
        }
    }

    /// Sends queued ARP packets on interface `id`; `false` if the link filled up.
    fn flush_arp(&mut self, id: IfaceId, link: &mut dyn Link) -> bool {
        loop {
            let Some(p) = self.iface(id).and_then(|ifx| ifx.arp_out.front().copied()) else {
                return true;
            };
            let Some(buf) = link.tx_buffer() else {
                return false;
            };
            let dst = if p.op == wire::arp::OP_REQUEST {
                MacAddr::BROADCAST
            } else {
                p.tha
            };
            eth::emit(buf, dst, p.sha, eth::TYPE_ARP);
            wire::arp::emit(&mut buf[eth::HEADER_LEN..], &p);
            buf[eth::HEADER_LEN + wire::arp::LEN..60].fill(0);
            link.commit(60);
            self.count_tx(id, 60);
            if let Some(ifx) = self.iface_mut(id) {
                ifx.arp_out.pop_front();
            }
        }
    }

    fn drop_ctl(&mut self, k: usize) {
        if let Some(c) = self.ctlq.remove(k) {
            self.ctl_bytes -= c.data.len();
            self.count_tx_dropped(c.iface);
        }
    }

    fn count_tx(&mut self, id: IfaceId, n: usize) {
        self.counters.tx_frames += 1;
        self.counters.tx_bytes += n as u64;
        if let Some(ifx) = self.iface_mut(id) {
            ifx.counters.tx_frames += 1;
            ifx.counters.tx_bytes += n as u64;
        }
    }

    fn count_tx_dropped(&mut self, id: Option<IfaceId>) {
        self.counters.tx_dropped += 1;
        if let Some(ifx) = id.and_then(|id| self.iface_mut(id)) {
            ifx.counters.tx_dropped += 1;
        }
    }

    /// Emits every segment socket `i` has for now on interface `id` (or loopback).
    fn tcp_output(&mut self, i: u16, id: IfaceId, link: &mut dyn Link, now: u64) -> TcpEmit {
        let before = self.tcb_mut(i).map_or(0, |t| t.stats.retransmits);
        let r = self.tcp_emit(i, id, link, now);
        if let Some(t) = self.tcb_mut(i) {
            let n = t.stats.retransmits.wrapping_sub(before);
            self.counters.tcp_retransmits += n;
        }
        r
    }

    fn tcp_emit(&mut self, i: u16, id: IfaceId, link: &mut dyn Link, now: u64) -> TcpEmit {
        let Some(tcb) = self.tcb_mut(i) else {
            return TcpEmit::Done;
        };
        if !tcb.wants_output() {
            return TcpEmit::Done;
        }
        let (local, remote) = (tcb.local, tcb.remote);
        let (src, dst) = (local.ip.v4(), remote.ip.v4());
        let route = match self.route(dst) {
            Ok(r) => r,
            Err(e) => {
                if let Some(tcb) = self.tcb_mut(i) {
                    if tcb.state == TcpState::SynSent {
                        tcb.error = Some(e);
                        let _ = tcb.abort();
                    } else {
                        tcb.ensure_timer(now);
                    }
                }
                return TcpEmit::Done;
            }
        };
        let mut sent = 0;
        loop {
            match route {
                Route::Loopback => {
                    const HDRS: usize =
                        ipv4::HEADER_LEN + wire::tcp::HEADER_LEN + wire::tcp::MAX_OPTIONS;
                    let mtu = self.cfg.loopback_mtu;
                    let Some(tcb) = self.tcb_mut(i) else {
                        return TcpEmit::Done;
                    };
                    // The packet is built in place, in one fallible allocation. When no block
                    // that large is free, segments shrink to fit a page rather than fail.
                    let mut p = Vec::new();
                    let bound = HDRS + tcb.max_payload();
                    let max_len = if p.try_reserve_exact(bound).is_ok() {
                        usize::MAX
                    } else if p.try_reserve_exact(PAGE.min(bound)).is_ok() {
                        PAGE - HDRS
                    } else {
                        // Not even a page: the retransmission timer tries again.
                        tcb.ensure_timer(now);
                        self.counters.tx_dropped += 1;
                        return TcpEmit::Done;
                    };
                    let Some(out) = tcb.next_segment(now, max_len) else {
                        return TcpEmit::Done;
                    };
                    let hl = wire::tcp::header_len(&out.repr.opts);
                    let total = ipv4::HEADER_LEN + hl + out.len;
                    debug_assert!(total <= mtu && total <= p.capacity());
                    p.resize(total, 0);
                    let n = tcb
                        .tx
                        .peek_at(out.data_off, &mut p[ipv4::HEADER_LEN + hl..]);
                    debug_assert_eq!(n, out.len);
                    wire::tcp::emit(&mut p[ipv4::HEADER_LEN..], &out.repr, src, dst, out.len);
                    self.loop_push(p, src, dst, ipv4::PROTO_TCP);
                }
                Route::Broadcast(_) => return TcpEmit::Done,
                Route::Via(out_id, nh) => {
                    if out_id != id {
                        return TcpEmit::OtherIface;
                    }
                    let Some(mac) = self.neighbour(id, nh, now) else {
                        if !self
                            .arp_wait
                            .iter()
                            .any(|&(wid, _, j)| wid == id && j == i)
                            && self.arp_wait.try_reserve(1).is_ok()
                        {
                            self.arp_wait.push((id, nh, i));
                        }
                        if let Some(tcb) = self.tcb_mut(i) {
                            tcb.ensure_timer(now);
                        }
                        return TcpEmit::Done;
                    };
                    let Some(buf) = link.tx_buffer() else {
                        return TcpEmit::LinkFull;
                    };
                    // Borrow dance: the TCB fills the payload, then we add headers.
                    let Some(s) = self.slots.get_mut(i as usize).and_then(|s| s.sock.as_mut())
                    else {
                        return TcpEmit::Done;
                    };
                    let Proto::Tcp(TcpSock {
                        mode: TcpMode::Conn(tcb),
                        ..
                    }) = &mut s.proto
                    else {
                        return TcpEmit::Done;
                    };
                    let Some(out) = tcb.next_segment(now, usize::MAX) else {
                        return TcpEmit::Done;
                    };
                    let off = eth::HEADER_LEN + ipv4::HEADER_LEN;
                    let hl = wire::tcp::header_len(&out.repr.opts);
                    let n = tcb
                        .tx
                        .peek_at(out.data_off, &mut buf[off + hl..off + hl + out.len]);
                    debug_assert_eq!(n, out.len);
                    wire::tcp::emit(&mut buf[off..], &out.repr, src, dst, out.len);
                    let len = hl + out.len;
                    let frame = self.finish_frame(id, buf, mac, (src, dst), ipv4::PROTO_TCP, len);
                    link.commit(frame);
                    self.count_tx(id, frame);
                }
            }
            sent += 1;
            if sent > 1024 {
                // Fairness between connections: let others go first.
                if let Some(s) = self.sock_mut(i)
                    && !s.in_txq
                {
                    s.in_txq = true;
                    self.txq.push_back(i);
                }
                return TcpEmit::Done;
            }
        }
    }

    // --------------------------------------------------------------------------------------
    // Time
    // --------------------------------------------------------------------------------------

    /// Delivers looped-back packets and runs expired timers across all interfaces.
    pub fn poll(&mut self, now: u64) {
        self.clock = self.clock.max(now);
        let mut n = 0;
        while n < MAX_LOOP {
            let Some(p) = self.loopq.pop_front() else {
                break;
            };
            self.ip_input(None, &p, now);
            n += 1;
        }
        while let Some(&(t, i)) = self.timers.first() {
            if t > now {
                break;
            }
            self.timers.pop_first();
            if let Some(s) = self.sock_mut(i) {
                s.timer = None;
            }
            let before = self.tcb_mut(i).map(|t| t.stats.timeouts);
            if let Some(tcb) = self.tcb_mut(i) {
                tcb.on_timer(now);
            }
            if let (Some(to0), Some(tcb)) = (before, self.tcb_mut(i)) {
                let to = tcb.stats.timeouts;
                self.counters.tcp_timeouts += to - to0;
            }
            self.touched(i);
        }
        // Per-interface ARP retries and failures.
        for slot in 0..MAX_IFACES {
            let id = IfaceId(slot as u8);
            let due_now = self
                .iface(id)
                .and_then(|ifx| ifx.arp.next_deadline())
                .is_some_and(|d| d <= now);
            if !due_now {
                continue;
            }
            // Next hops something is waiting for on this interface.
            // (If this list cannot be had, the due entries are forgotten: a later send asks
            // again.)
            let mut hops: Vec<Ipv4Addr> = Vec::new();
            if hops
                .try_reserve_exact(self.arp_wait.len() + self.ctlq.len())
                .is_ok()
            {
                hops.extend(
                    self.arp_wait
                        .iter()
                        .filter(|w| w.0 == id)
                        .map(|w| w.1),
                );
                for c in &self.ctlq {
                    if let Ok(Route::Via(out_id, nh)) = self.route_ctl(c)
                        && out_id == id
                    {
                        hops.push(nh);
                    }
                }
            }
            hops.sort_unstable();
            hops.dedup();
            let mut due = Vec::new();
            if let Some(ifx) = self.iface(id) {
                ifx.arp.due(now, &mut due);
            }
            for nh in due {
                if hops.binary_search(&nh).is_ok() {
                    let req = self
                        .iface_mut(id)
                        .is_some_and(|ifx| ifx.arp.resolve(nh, now) == Resolve::Request);
                    if req {
                        self.arp_request(id, nh);
                    }
                } else if let Some(ifx) = self.iface_mut(id) {
                    ifx.arp.forget(nh); // nobody waits for it any more
                }
            }
            let mut failed = core::mem::take(&mut self.scratch);
            if let Some(ifx) = self.iface_mut(id) {
                ifx.arp.take_failures(now, &mut failed);
            }
            for &ip in &failed {
                self.count_arp_failure(id);
                self.arp_failed(id, ip, now);
            }
            failed.clear();
            self.scratch = failed;
        }
        // Per-interface DHCP.
        for slot in 0..MAX_IFACES {
            let id = IfaceId(slot as u8);
            let run = self.iface(id).is_some_and(|ifx| {
                ifx.mode == AddrMode::Dhcp
                    && ifx.link_up
                    && ifx.dhcp.next_deadline().is_some_and(|t| t <= now)
            });
            if !run {
                continue;
            }
            let (out, ev) = {
                let ifx = self.ifaces[slot].as_mut().expect("checked above");
                ifx.dhcp.poll(now, &mut self.rng)
            };
            self.dhcp_event(id, ev, now);
            if let Some(o) = out {
                self.queue_dhcp(id, o);
            }
        }
    }

    fn arp_failed(&mut self, id: IfaceId, ip: Ipv4Addr, now: u64) {
        // Queued datagrams for `(id, ip)` are dropped.
        let mut k = 0;
        while k < self.ctlq.len() {
            let via = matches!(
                self.route_ctl(&self.ctlq[k]),
                Ok(Route::Via(out_id, nh)) if out_id == id && nh == ip
            );
            if via {
                self.drop_ctl(k);
            } else {
                k += 1;
            }
        }
        // Connections waiting for `(id, ip)`: a connect fails, others keep their timers.
        let waiting: Vec<u16> = self
            .arp_wait
            .iter()
            .filter(|w| w.0 == id && w.1 == ip)
            .map(|w| w.2)
            .collect();
        self.arp_wait.retain(|w| !(w.0 == id && w.1 == ip));
        for i in waiting {
            if let Some(tcb) = self.tcb_mut(i) {
                if tcb.state == TcpState::SynSent {
                    tcb.error = Some(Error::Unreachable);
                    let _ = tcb.abort();
                } else {
                    // Let the retransmission timer drive the next attempt.
                    tcb.ensure_timer(now);
                }
            }
            self.touched(i);
        }
    }

    /// Earliest time `poll` must run next across all sockets and all interfaces
    /// (`None`: only on input or API calls).
    pub fn next_deadline(&self) -> Option<u64> {
        let mut d = self.timers.first().map(|&(t, _)| t);
        let mut take = |x: Option<u64>| {
            if let Some(x) = x {
                d = Some(d.map_or(x, |y: u64| y.min(x)));
            }
        };
        for ifx in self.ifaces.iter().flatten() {
            take(ifx.arp.next_deadline());
            if ifx.mode == AddrMode::Dhcp && ifx.link_up {
                take(ifx.dhcp.next_deadline());
            }
        }
        if !self.loopq.is_empty() {
            take(Some(0));
        }
        d
    }

    /// True if output is queued on any interface (or loopback) that a `transmit` could send.
    pub fn has_output(&self) -> bool {
        self.ifaces
            .iter()
            .flatten()
            .any(|ifx| !ifx.arp_out.is_empty())
            || !self.ctlq.is_empty()
            || !self.txq.is_empty()
    }

    /// True if output is queued for interface `id` (or loopback).
    pub fn has_output_on(&self, id: IfaceId) -> bool {
        if self.iface(id).is_some_and(|ifx| !ifx.arp_out.is_empty()) {
            return true;
        }
        if self.ctlq.iter().any(|c| match self.route_ctl(c) {
            Ok(Route::Loopback) => true,
            Ok(Route::Broadcast(o) | Route::Via(o, _)) => o == id,
            Err(_) => c.iface.is_none_or(|p| p == id),
        }) {
            return true;
        }
        self.txq.iter().any(|&i| {
            let Some(Proto::Tcp(TcpSock {
                mode: TcpMode::Conn(tcb),
                ..
            })) = self.proto(i)
            else {
                return false;
            };
            match self.route(tcb.remote.ip.v4()) {
                Ok(Route::Loopback) => true,
                Ok(Route::Via(o, _)) => o == id,
                _ => false,
            }
        })
    }

    /// Runs timers, loopback and transmission on interface 0 (single-interface compatibility
    /// wrapper).
    pub fn process(&mut self, link: &mut dyn Link, now: u64) {
        self.process_on(IfaceId::PRIMARY, link, now);
    }

    /// Runs timers, loopback and transmission for interface `id` until nothing more can be
    /// done on `id` or loopback now.
    pub fn process_on(&mut self, id: IfaceId, link: &mut dyn Link, now: u64) {
        for _ in 0..64 {
            self.poll(now);
            self.transmit_on(id, link, now);
            if self.loopq.is_empty() {
                break;
            }
        }
    }

    /// Runs timers, loopback and transmission across all supplied `(IfaceId, Link)` pairs
    /// until loopback drains. Works with an empty `links` slice (loopback-only mode).
    pub fn process_all(&mut self, links: &mut [(IfaceId, &mut dyn Link)], now: u64) {
        struct NullLink;
        impl Link for NullLink {
            fn tx_buffer(&mut self) -> Option<&mut [u8]> {
                None
            }
            fn commit(&mut self, _: usize) {}
        }
        for _ in 0..64 {
            self.poll(now);
            if links.is_empty() {
                let mut null = NullLink;
                self.transmit_on(IfaceId::PRIMARY, &mut null, now);
            } else {
                for (id, link) in links.iter_mut() {
                    self.transmit_on(*id, *link, now);
                }
            }
            if self.loopq.is_empty() {
                break;
            }
        }
    }
}

enum TcpEmit {
    Done,
    OtherIface,
    LinkFull,
}
