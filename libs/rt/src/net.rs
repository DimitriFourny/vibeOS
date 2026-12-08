//! Networking, std-like: addresses, [`TcpStream`], [`TcpListener`], [`UdpSocket`],
//! [`PingSocket`] (ICMP echo), name resolution ([`resolve`], [`ToSocketAddrs`]), the
//! interface state ([`interface`]), following its changes without polling ([`Watch`]) and
//! the saved configuration ([`conf`], [`load_conf`], [`save_conf`], [`apply_conf`]).
//!
//! Sockets are handles: they close on drop (a TCP connection then finishes in the
//! background) and can be waited on with [`crate::handle::wait_many`] together with anything
//! else (`READABLE`, `WRITABLE`, `PEER_CLOSED`). Blocking calls honour the timeouts set on
//! the socket and an optional overall deadline ([`TcpStream::set_deadline`]).
//!
//! Names: dotted IPv4 addresses are used as is; then `/etc/hosts`; then DNS (UDP, the
//! servers DHCP or `ip=` configured, A records, CNAME chains, retries with timeouts) through
//! the wire code in `vibe_http::dns`. The kernel never parses DNS.
//!
//! ```ignore
//! use vibe_rt::io::{Read, Write};
//! use vibe_rt::net::TcpStream;
//! let mut s = TcpStream::connect("10.0.2.2:8080")?;
//! s.write_all(b"GET / HTTP/1.0\r\n\r\n")?;
//! let mut page = alloc::vec::Vec::new();
//! s.read_to_end(&mut page)?;
//! ```

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;
use core::sync::atomic::{AtomicU32, Ordering};

use vibe_abi::{
    DEADLINE_INFINITE, DatagramInfo, NetConfig, NetIfaceInfo, NetInfo, SockAddr, SocketInfo,
    net as nabi, sys as abi_sys,
};
use vibe_http::dns;

use crate::error::{Error, Result};
use crate::handle::{AsHandle, Handle};
use crate::io::{Read, Write};
use crate::sys;
use crate::time::{Duration, Instant};

// ---- addresses ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Ipv4Addr(pub [u8; 4]);

impl Ipv4Addr {
    pub const UNSPECIFIED: Ipv4Addr = Ipv4Addr([0; 4]);
    pub const LOCALHOST: Ipv4Addr = Ipv4Addr([127, 0, 0, 1]);
    pub const BROADCAST: Ipv4Addr = Ipv4Addr([255; 4]);

    pub const fn new(a: u8, b: u8, c: u8, d: u8) -> Self {
        Self([a, b, c, d])
    }

    pub fn octets(&self) -> [u8; 4] {
        self.0
    }

    pub fn is_loopback(&self) -> bool {
        self.0[0] == 127
    }

    pub fn is_unspecified(&self) -> bool {
        self.0 == [0; 4]
    }

    /// Dotted-quad notation.
    pub fn parse(s: &str) -> Option<Ipv4Addr> {
        dns::parse_ipv4(s).map(Ipv4Addr)
    }
}

impl fmt::Display for Ipv4Addr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let o = self.0;
        write!(f, "{}.{}.{}.{}", o[0], o[1], o[2], o[3])
    }
}

impl fmt::Debug for Ipv4Addr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// An IP address. IPv4 only today; an enum so IPv6 can be added without API changes.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum IpAddr {
    V4(Ipv4Addr),
}

impl IpAddr {
    pub fn parse(s: &str) -> Option<IpAddr> {
        Ipv4Addr::parse(s).map(IpAddr::V4)
    }
}

impl From<Ipv4Addr> for IpAddr {
    fn from(a: Ipv4Addr) -> Self {
        IpAddr::V4(a)
    }
}

impl fmt::Display for IpAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IpAddr::V4(a) => fmt::Display::fmt(a, f),
        }
    }
}

impl fmt::Debug for IpAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SocketAddr {
    pub ip: IpAddr,
    pub port: u16,
}

impl SocketAddr {
    pub const fn new(ip: IpAddr, port: u16) -> Self {
        Self { ip, port }
    }

    pub const fn v4(ip: Ipv4Addr, port: u16) -> Self {
        Self {
            ip: IpAddr::V4(ip),
            port,
        }
    }

    /// `a.b.c.d:port`.
    pub fn parse(s: &str) -> Option<SocketAddr> {
        let (h, p) = s.rsplit_once(':')?;
        Some(SocketAddr::new(IpAddr::parse(h)?, p.parse().ok()?))
    }

    pub fn to_abi(&self) -> SockAddr {
        match self.ip {
            IpAddr::V4(a) => SockAddr::v4(a.0, self.port),
        }
    }

    pub fn from_abi(s: &SockAddr) -> Option<SocketAddr> {
        s.ipv4().map(|a| SocketAddr::v4(Ipv4Addr(a), s.port))
    }
}

impl fmt::Display for SocketAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.ip, self.port)
    }
}

impl fmt::Debug for SocketAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Anything that names one or more socket addresses (resolving host names as needed).
pub trait ToSocketAddrs {
    fn to_socket_addrs(&self) -> Result<Vec<SocketAddr>>;
}

impl ToSocketAddrs for SocketAddr {
    fn to_socket_addrs(&self) -> Result<Vec<SocketAddr>> {
        Ok(vec![*self])
    }
}

impl ToSocketAddrs for (IpAddr, u16) {
    fn to_socket_addrs(&self) -> Result<Vec<SocketAddr>> {
        Ok(vec![SocketAddr::new(self.0, self.1)])
    }
}

impl ToSocketAddrs for (Ipv4Addr, u16) {
    fn to_socket_addrs(&self) -> Result<Vec<SocketAddr>> {
        Ok(vec![SocketAddr::v4(self.0, self.1)])
    }
}

impl ToSocketAddrs for (&str, u16) {
    fn to_socket_addrs(&self) -> Result<Vec<SocketAddr>> {
        Ok(resolve(self.0)?
            .into_iter()
            .map(|a| SocketAddr::v4(a, self.1))
            .collect())
    }
}

impl ToSocketAddrs for &str {
    /// `host:port`.
    fn to_socket_addrs(&self) -> Result<Vec<SocketAddr>> {
        let (h, p) = self.rsplit_once(':').ok_or(Error::INVALID)?;
        let port: u16 = p.parse().map_err(|_| Error::INVALID)?;
        (h, port).to_socket_addrs()
    }
}

impl ToSocketAddrs for String {
    fn to_socket_addrs(&self) -> Result<Vec<SocketAddr>> {
        self.as_str().to_socket_addrs()
    }
}

fn deadline_ns(timeout: Option<Duration>, overall: Option<Instant>) -> u64 {
    let t = timeout.map(Instant::after);
    match (t, overall) {
        (Some(a), Some(b)) => a.min(b).as_nanos(),
        (a, b) => a.or(b).map_or(DEADLINE_INFINITE, |d| d.as_nanos().max(1)),
    }
}

fn info_of(h: &Handle) -> Result<SocketInfo> {
    let mut i = SocketInfo::default();
    sys::socket_info(h.raw(), &mut i)?;
    Ok(i)
}

fn new_socket(kind: u32) -> Result<Handle> {
    let h = sys::socket_create(nabi::FAMILY_IPV4, kind)?;
    // SAFETY: a fresh handle we own.
    Ok(unsafe { Handle::from_raw(h) })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shutdown {
    Read,
    Write,
    Both,
}

// ---- TCP --------------------------------------------------------------------------------

/// A TCP connection.
#[derive(Debug)]
pub struct TcpStream {
    h: Handle,
    read_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
    deadline: Option<Instant>,
}

impl TcpStream {
    /// Connects to the first address of `addr` that accepts.
    pub fn connect(addr: impl ToSocketAddrs) -> Result<TcpStream> {
        Self::connect_deadline(addr, None)
    }

    /// Like [`connect`](Self::connect), giving up at `deadline` (`TIMED_OUT`).
    pub fn connect_deadline(
        addr: impl ToSocketAddrs,
        deadline: Option<Instant>,
    ) -> Result<TcpStream> {
        let mut last = Error::INVALID;
        for a in addr.to_socket_addrs()? {
            let h = new_socket(nabi::KIND_STREAM)?;
            let d = deadline.map_or(DEADLINE_INFINITE, |d| d.as_nanos().max(1));
            match sys::socket_connect(h.raw(), &a.to_abi(), d) {
                Ok(_) => {
                    return Ok(TcpStream {
                        h,
                        read_timeout: None,
                        write_timeout: None,
                        deadline: None,
                    });
                }
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    pub fn connect_timeout(addr: &SocketAddr, timeout: Duration) -> Result<TcpStream> {
        Self::connect_deadline(*addr, Some(Instant::after(timeout)))
    }

    pub fn from_handle(h: Handle) -> TcpStream {
        TcpStream {
            h,
            read_timeout: None,
            write_timeout: None,
            deadline: None,
        }
    }

    /// Each read waits at most this long (`TIMED_OUT`); `None` = forever.
    pub fn set_read_timeout(&mut self, t: Option<Duration>) {
        self.read_timeout = t;
    }

    pub fn set_write_timeout(&mut self, t: Option<Duration>) {
        self.write_timeout = t;
    }

    /// No read or write blocks past `deadline` (an overall limit, e.g. `curl --max-time`).
    pub fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
    }

    /// Reads at least one byte (blocking); `Ok(0)` = the peer finished sending.
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        sys::socket_recv(
            self.h.raw(),
            buf,
            deadline_ns(self.read_timeout, self.deadline),
        )
    }

    /// Non-blocking read: `SHOULD_WAIT` if nothing is there.
    pub fn try_read(&mut self, buf: &mut [u8]) -> Result<usize> {
        sys::socket_recv(self.h.raw(), buf, 0)
    }

    /// Queues some of `buf` (blocking until at least one byte fits).
    pub fn write(&mut self, buf: &[u8]) -> Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        sys::socket_send(
            self.h.raw(),
            buf,
            deadline_ns(self.write_timeout, self.deadline),
        )
    }

    pub fn write_all(&mut self, mut buf: &[u8]) -> Result<()> {
        while !buf.is_empty() {
            let n = self.write(buf)?;
            buf = &buf[n..];
        }
        Ok(())
    }

    pub fn shutdown(&self, how: Shutdown) -> Result<()> {
        let h = match how {
            Shutdown::Read => nabi::SHUT_READ,
            Shutdown::Write => nabi::SHUT_WRITE,
            Shutdown::Both => nabi::SHUT_BOTH,
        };
        sys::socket_shutdown(self.h.raw(), h).map(|_| ())
    }

    pub fn info(&self) -> Result<SocketInfo> {
        info_of(&self.h)
    }

    pub fn peer_addr(&self) -> Result<SocketAddr> {
        SocketAddr::from_abi(&self.info()?.peer).ok_or(Error::NOT_CONNECTED)
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        SocketAddr::from_abi(&self.info()?.local).ok_or(Error::INVALID)
    }
}

impl Read for TcpStream {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        TcpStream::read(self, buf)
    }
}

impl Write for TcpStream {
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        TcpStream::write(self, buf)
    }
}

impl AsHandle for TcpStream {
    fn as_handle(&self) -> &Handle {
        &self.h
    }
}

/// A listening TCP socket.
#[derive(Debug)]
pub struct TcpListener {
    h: Handle,
}

impl TcpListener {
    /// Binds (port 0 picks a free one) and listens with the maximum backlog.
    pub fn bind(addr: impl ToSocketAddrs) -> Result<TcpListener> {
        let a = *addr.to_socket_addrs()?.first().ok_or(Error::INVALID)?;
        let h = new_socket(nabi::KIND_STREAM)?;
        sys::socket_bind(h.raw(), &a.to_abi())?;
        sys::socket_listen(h.raw(), nabi::BACKLOG_MAX)?;
        Ok(TcpListener { h })
    }

    pub fn accept(&self) -> Result<(TcpStream, SocketAddr)> {
        self.accept_deadline(None)
    }

    /// `deadline` `Some(Instant::from_nanos(0))` never blocks (`SHOULD_WAIT`).
    pub fn accept_deadline(&self, deadline: Option<Instant>) -> Result<(TcpStream, SocketAddr)> {
        let mut peer = SockAddr::default();
        let d = deadline.map_or(DEADLINE_INFINITE, |d| d.as_nanos());
        let h = sys::socket_accept(self.h.raw(), &mut peer, d)?;
        // SAFETY: a fresh handle we own.
        let h = unsafe { Handle::from_raw(h) };
        Ok((
            TcpStream::from_handle(h),
            SocketAddr::from_abi(&peer).unwrap_or(SocketAddr::v4(Ipv4Addr::UNSPECIFIED, 0)),
        ))
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        SocketAddr::from_abi(&info_of(&self.h)?.local).ok_or(Error::INVALID)
    }
}

impl AsHandle for TcpListener {
    fn as_handle(&self) -> &Handle {
        &self.h
    }
}

// ---- UDP --------------------------------------------------------------------------------

#[derive(Debug)]
pub struct UdpSocket {
    h: Handle,
    read_timeout: Option<Duration>,
}

impl UdpSocket {
    /// A socket bound to `addr` (port 0: any free port).
    pub fn bind(addr: impl ToSocketAddrs) -> Result<UdpSocket> {
        let a = *addr.to_socket_addrs()?.first().ok_or(Error::INVALID)?;
        let h = new_socket(nabi::KIND_DGRAM)?;
        sys::socket_bind(h.raw(), &a.to_abi())?;
        Ok(UdpSocket {
            h,
            read_timeout: None,
        })
    }

    /// Sets the default peer: `send`/`recv` talk to it only.
    pub fn connect(&self, addr: impl ToSocketAddrs) -> Result<()> {
        let a = *addr.to_socket_addrs()?.first().ok_or(Error::INVALID)?;
        sys::socket_connect(self.h.raw(), &a.to_abi(), 0).map(|_| ())
    }

    pub fn set_read_timeout(&mut self, t: Option<Duration>) {
        self.read_timeout = t;
    }

    pub fn send(&self, buf: &[u8]) -> Result<usize> {
        sys::socket_send(self.h.raw(), buf, DEADLINE_INFINITE)
    }

    pub fn send_to(&self, buf: &[u8], to: SocketAddr) -> Result<usize> {
        sys::socket_sendto(self.h.raw(), buf, &to.to_abi(), DEADLINE_INFINITE)
    }

    pub fn recv(&self, buf: &mut [u8]) -> Result<usize> {
        self.recv_from(buf).map(|(n, _)| n)
    }

    /// One datagram (truncated to `buf`) and its source.
    pub fn recv_from(&self, buf: &mut [u8]) -> Result<(usize, SocketAddr)> {
        self.recv_deadline(buf, deadline_ns(self.read_timeout, None))
    }

    /// Like `recv_from` with an absolute deadline in ns (`0`: never block).
    pub fn recv_deadline(&self, buf: &mut [u8], deadline: u64) -> Result<(usize, SocketAddr)> {
        let mut info = DatagramInfo::default();
        let n = sys::socket_recvfrom(self.h.raw(), buf, &mut info, deadline)?;
        Ok((
            n,
            SocketAddr::from_abi(&info.from).unwrap_or(SocketAddr::v4(Ipv4Addr::UNSPECIFIED, 0)),
        ))
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        SocketAddr::from_abi(&info_of(&self.h)?.local).ok_or(Error::INVALID)
    }
}

impl AsHandle for UdpSocket {
    fn as_handle(&self) -> &Handle {
        &self.h
    }
}

// ---- ICMP echo ---------------------------------------------------------------------------

/// An echo reply received by a [`PingSocket`].
#[derive(Clone, Debug)]
pub struct EchoReply {
    pub from: Ipv4Addr,
    pub seq: u16,
    pub ttl: u8,
    /// ICMP message length (header + payload).
    pub len: usize,
    pub payload: Vec<u8>,
}

/// ICMP echo ("ping socket"): sends echo requests, receives the replies addressed to it.
/// No privilege needed (the kernel fills in the identifier, so replies cannot be spoofed
/// into other sockets).
#[derive(Debug)]
pub struct PingSocket {
    h: Handle,
}

impl PingSocket {
    pub fn new() -> Result<PingSocket> {
        let h = new_socket(nabi::KIND_PING)?;
        sys::socket_bind(h.raw(), &SockAddr::v4([0; 4], 0))?;
        Ok(PingSocket { h })
    }

    /// The ICMP identifier replies carry.
    pub fn ident(&self) -> Result<u16> {
        Ok(info_of(&self.h)?.local.port)
    }

    pub fn send_echo(&self, to: Ipv4Addr, seq: u16, payload: &[u8]) -> Result<()> {
        let mut m = vec![0u8; 8 + payload.len()];
        m[0] = 8; // echo request
        m[6..8].copy_from_slice(&seq.to_be_bytes());
        m[8..].copy_from_slice(payload);
        sys::socket_sendto(self.h.raw(), &m, &SockAddr::v4(to.0, 0), DEADLINE_INFINITE).map(|_| ())
    }

    /// The next echo reply, waiting until `deadline` (`TIMED_OUT`; `None` = forever).
    pub fn recv_echo(&self, deadline: Option<Instant>) -> Result<EchoReply> {
        let mut buf = vec![0u8; 65536];
        loop {
            let mut info = DatagramInfo::default();
            let d = deadline.map_or(DEADLINE_INFINITE, |d| d.as_nanos().max(1));
            let n = sys::socket_recvfrom(self.h.raw(), &mut buf, &mut info, d)?;
            if n < 8 || buf[0] != 0 {
                continue;
            }
            return Ok(EchoReply {
                from: Ipv4Addr(info.from.ipv4().unwrap_or([0; 4])),
                seq: u16::from_be_bytes([buf[6], buf[7]]),
                ttl: info.ttl,
                len: n,
                payload: buf[8..n].to_vec(),
            });
        }
    }
}

impl AsHandle for PingSocket {
    fn as_handle(&self) -> &Handle {
        &self.h
    }
}

// ---- interface --------------------------------------------------------------------------

/// The network interface as `NET_INFO` reports it.
#[derive(Clone, Debug)]
pub struct Interface {
    pub present: bool,
    pub link_up: bool,
    /// `net=off` on the kernel command line.
    pub disabled: bool,
    pub mac: [u8; 6],
    pub mtu: u32,
    pub addr: Option<(Ipv4Addr, u8)>,
    pub gateway: Option<Ipv4Addr>,
    pub dns: Vec<Ipv4Addr>,
    /// `None` for a static (or no) configuration.
    pub dhcp: Option<&'static str>,
    pub lease_secs: u32,
    pub lease_remaining: Duration,
    /// Every field, counters included.
    pub raw: NetInfo,
}

fn ip_of(s: &SockAddr) -> Option<Ipv4Addr> {
    s.ipv4().map(Ipv4Addr)
}

/// Current interface state and counters.
pub fn interface() -> Result<Interface> {
    let mut n = NetInfo::default();
    sys::net_info(&mut n)?;
    Ok(decode(n))
}

fn decode_dhcp(flags: u32, dhcp_state: u32) -> Option<&'static str> {
    (flags & nabi::FLAG_DHCP != 0).then_some(match dhcp_state {
        nabi::DHCP_SELECTING => "selecting",
        nabi::DHCP_REQUESTING => "requesting",
        nabi::DHCP_BOUND => "bound",
        nabi::DHCP_RENEWING => "renewing",
        nabi::DHCP_REBINDING => "rebinding",
        _ => "off",
    })
}

fn decode(n: NetInfo) -> Interface {
    let mut mac = [0u8; 6];
    mac.copy_from_slice(&n.mac[..6]);
    Interface {
        present: n.flags & nabi::FLAG_PRESENT != 0,
        link_up: n.flags & nabi::FLAG_LINK_UP != 0,
        disabled: n.flags & nabi::FLAG_DISABLED != 0,
        mac,
        mtu: n.mtu,
        addr: (n.flags & nabi::FLAG_CONFIGURED != 0)
            .then(|| ip_of(&n.addr).map(|a| (a, n.prefix as u8)))
            .flatten(),
        gateway: ip_of(&n.gateway),
        dns: n.dns.iter().filter_map(ip_of).collect(),
        dhcp: decode_dhcp(n.flags, n.dhcp_state),
        lease_secs: n.lease_secs,
        lease_remaining: Duration::from_nanos(n.lease_remaining_ns),
        raw: n,
    }
}

/// One network interface as `NET_IFACES` reports it.
#[derive(Clone, Debug)]
pub struct Iface {
    pub id: u32,
    pub name: String,
    pub present: bool,
    pub link_up: bool,
    pub mac: [u8; 6],
    pub mtu: u32,
    pub metric: u32,
    pub addr: Option<(Ipv4Addr, u8)>,
    pub gateway: Option<Ipv4Addr>,
    pub dns: Vec<Ipv4Addr>,
    /// `None` for a static (or no) configuration.
    pub dhcp: Option<&'static str>,
    pub lease_secs: u32,
    pub lease_remaining: Duration,
    /// Raw ABI record, counters included.
    pub raw: NetIfaceInfo,
}

fn decode_iface(n: NetIfaceInfo) -> Iface {
    let mut mac = [0u8; 6];
    mac.copy_from_slice(&n.mac[..6]);
    Iface {
        id: n.id,
        name: String::from(n.name()),
        present: n.flags & nabi::FLAG_PRESENT != 0,
        link_up: n.flags & nabi::FLAG_LINK_UP != 0,
        mac,
        mtu: n.mtu,
        metric: n.metric,
        addr: (n.flags & nabi::FLAG_CONFIGURED != 0)
            .then(|| ip_of(&n.addr).map(|a| (a, n.prefix as u8)))
            .flatten(),
        gateway: ip_of(&n.gateway),
        dns: n.dns.iter().filter_map(ip_of).collect(),
        dhcp: decode_dhcp(n.flags, n.dhcp_state),
        lease_secs: n.lease_secs,
        lease_remaining: Duration::from_nanos(n.lease_remaining_ns),
        raw: n,
    }
}

fn raw_ret(r: i64) -> Result<u64> {
    if r < 0 { Err(Error(-r)) } else { Ok(r as u64) }
}

fn net_ifaces_raw(out: &mut [NetIfaceInfo], watch: u32) -> Result<usize> {
    raw_ret(sys::syscall(
        abi_sys::NET_IFACES,
        [
            out.as_mut_ptr() as u64,
            out.len() as u64,
            watch as u64,
            0,
            0,
            0,
        ],
    ))
    .map(|v| v as usize)
}

fn net_configure_iface_raw(resource: u32, iface_id: u32, cfg: &NetConfig) -> Result<()> {
    raw_ret(sys::syscall(
        abi_sys::NET_CONFIGURE_IFACE,
        [
            resource as u64,
            iface_id as u64,
            cfg as *const _ as u64,
            core::mem::size_of::<NetConfig>() as u64,
            0,
            0,
        ],
    ))
    .map(|_| ())
}

/// Lists every present network interface (`NET_IFACES`), sorted by `id`.
pub fn interfaces() -> Result<Vec<Iface>> {
    interfaces_watched(0)
}

fn interfaces_watched(watch: u32) -> Result<Vec<Iface>> {
    let mut buf = [NetIfaceInfo::default(); nabi::IFACES_MAX];
    let total = net_ifaces_raw(&mut buf, watch)?;
    let n = total.min(buf.len());
    Ok(buf[..n].iter().copied().map(decode_iface).collect())
}

/// Every socket the network stack holds (all processes, plus connections closing in the
/// background and ones waiting to be accepted).
pub fn sockets() -> Result<Vec<vibe_abi::NetSocket>> {
    let mut cap = 64;
    loop {
        let mut v = vec![vibe_abi::NetSocket::default(); cap];
        let total = sys::net_sockets(&mut v)?;
        if total <= cap {
            v.truncate(total);
            return Ok(v);
        }
        cap = total + 16;
    }
}

/// TCP state name (`vibe_abi::net::TCP_*`).
pub fn tcp_state_name(s: u32) -> &'static str {
    match s {
        nabi::TCP_CLOSED => "CLOSED",
        nabi::TCP_LISTEN => "LISTEN",
        nabi::TCP_SYN_SENT => "SYN-SENT",
        nabi::TCP_SYN_RECEIVED => "SYN-RECEIVED",
        nabi::TCP_ESTABLISHED => "ESTABLISHED",
        nabi::TCP_FIN_WAIT1 => "FIN-WAIT-1",
        nabi::TCP_FIN_WAIT2 => "FIN-WAIT-2",
        nabi::TCP_CLOSE_WAIT => "CLOSE-WAIT",
        nabi::TCP_CLOSING => "CLOSING",
        nabi::TCP_LAST_ACK => "LAST-ACK",
        nabi::TCP_TIME_WAIT => "TIME-WAIT",
        _ => "?",
    }
}

/// Follows the interface: its handle asserts [`Watch::SIGNAL`] when the link or the
/// configuration changes (DHCP got an address, link down/up, [`configure`] by anyone), and
/// [`Watch::interface`] reads the state and re-arms it. Nothing fires for traffic, so waiting
/// on it costs nothing while the network is quiet. Wait on it with
/// [`crate::handle::wait_many`] or an app's `Context::watch`.
#[derive(Debug)]
pub struct Watch {
    h: Handle,
}

impl Watch {
    /// The signal (`signals::SIGNALED`) a change asserts.
    pub const SIGNAL: u32 = vibe_abi::signals::SIGNALED;

    pub fn new() -> Result<Watch> {
        let h = sys::net_watch()?;
        // SAFETY: a fresh handle we own.
        Ok(Watch {
            h: unsafe { Handle::from_raw(h) },
        })
    }

    /// The current state of interface 0; clears the signal first, so a change after this read
    /// fires again.
    pub fn interface(&self) -> Result<Interface> {
        let mut n = NetInfo::default();
        sys::net_info_watched(&mut n, self.h.raw())?;
        Ok(decode(n))
    }

    /// All present interfaces; clears the signal first, so a change on any interface after
    /// this read fires again.
    pub fn interfaces(&self) -> Result<Vec<Iface>> {
        interfaces_watched(self.h.raw())
    }
}

impl AsHandle for Watch {
    fn as_handle(&self) -> &Handle {
        &self.h
    }
}

/// Reconfigures the interface (needs a resource handle with `MANAGE` — the root resource
/// init holds — or `NET_ADMIN`, which the launcher gives apps flagged `network`). `addr:
/// None` with `dhcp` false removes the address.
pub fn configure(
    resource: &Handle,
    dhcp: bool,
    addr: Option<(Ipv4Addr, u8)>,
    gateway: Option<Ipv4Addr>,
    dns: &[Ipv4Addr],
) -> Result<()> {
    let mut c = NetConfig {
        op: if dhcp {
            nabi::CONFIG_DHCP
        } else {
            nabi::CONFIG_STATIC
        },
        ..Default::default()
    };
    if let Some((a, p)) = addr {
        c.addr = SockAddr::v4(a.0, 0);
        c.prefix = p as u32;
    }
    if let Some(g) = gateway {
        c.gateway = SockAddr::v4(g.0, 0);
    }
    for (s, d) in c.dns.iter_mut().zip(dns) {
        *s = SockAddr::v4(d.0, 53);
    }
    sys::net_configure(resource.raw(), &c).map(|_| ())
}

/// Administratively takes interface 0's link down or up (root resource).
pub fn set_link(resource: &Handle, up: bool) -> Result<()> {
    let c = NetConfig {
        op: if up {
            nabi::CONFIG_LINK_UP
        } else {
            nabi::CONFIG_LINK_DOWN
        },
        ..Default::default()
    };
    sys::net_configure(resource.raw(), &c).map(|_| ())
}

/// Reconfigures a specific interface (`iface_id` from [`interfaces`]). Same authority as
/// [`configure`].
pub fn configure_iface(
    resource: &Handle,
    iface_id: u32,
    dhcp: bool,
    addr: Option<(Ipv4Addr, u8)>,
    gateway: Option<Ipv4Addr>,
    dns: &[Ipv4Addr],
) -> Result<()> {
    let mut c = NetConfig {
        op: if dhcp {
            nabi::CONFIG_DHCP
        } else {
            nabi::CONFIG_STATIC
        },
        ..Default::default()
    };
    if let Some((a, p)) = addr {
        c.addr = SockAddr::v4(a.0, 0);
        c.prefix = p as u32;
    }
    if let Some(g) = gateway {
        c.gateway = SockAddr::v4(g.0, 0);
    }
    for (s, d) in c.dns.iter_mut().zip(dns) {
        *s = SockAddr::v4(d.0, 53);
    }
    net_configure_iface_raw(resource.raw(), iface_id, &c)
}

/// Administratively takes a specific interface's link down or up.
pub fn set_link_iface(resource: &Handle, iface_id: u32, up: bool) -> Result<()> {
    let c = NetConfig {
        op: if up {
            nabi::CONFIG_LINK_UP
        } else {
            nabi::CONFIG_LINK_DOWN
        },
        ..Default::default()
    };
    net_configure_iface_raw(resource.raw(), iface_id, &c)
}

/// Sets the routing metric of a specific interface (lower wins for default routes).
pub fn set_metric_iface(resource: &Handle, iface_id: u32, metric: u32) -> Result<()> {
    let c = NetConfig {
        op: nabi::CONFIG_METRIC,
        prefix: metric,
        ..Default::default()
    };
    net_configure_iface_raw(resource.raw(), iface_id, &c)
}

// ---- saved configuration ------------------------------------------------------------------

/// The `/data/etc/net.conf` format and its field checks (pure: `vibe_http::netconf`).
pub use vibe_http::netconf as conf;

/// Why [`load_conf`] found no usable configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfError {
    Read(Error),
    Invalid(conf::ParseError),
}

impl fmt::Display for ConfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfError::Read(e) => write!(f, "cannot read it ({})", e.name()),
            ConfError::Invalid(e) => fmt::Display::fmt(e, f),
        }
    }
}

/// The saved configuration: `Ok(None)` if there is none, `Err` if it is unreadable or
/// invalid (the caller keeps DHCP).
pub fn load_conf() -> core::result::Result<Option<conf::NetConf>, ConfError> {
    match crate::fs::read(conf::PATH) {
        Ok(b) => conf::parse(&b).map(Some).map_err(ConfError::Invalid),
        Err(Error::NOT_FOUND) => Ok(None),
        Err(e) => Err(ConfError::Read(e)),
    }
}

/// Saves `c` (atomically and durably). `NOT_FOUND`: no `/data` volume.
pub fn save_conf(c: &conf::NetConf) -> Result<()> {
    if !crate::fs::exists("/data") {
        return Err(Error::NOT_FOUND);
    }
    crate::fs::write_atomic(conf::PATH, conf::to_text(c))
}

/// Applies `c` to the interface (`resource`: see [`configure`]).
pub fn apply_conf(resource: &Handle, c: &conf::NetConf) -> Result<()> {
    match c {
        conf::NetConf::Dhcp => configure(resource, true, None, None, &[]),
        conf::NetConf::Static(s) => {
            let dns: Vec<Ipv4Addr> = s.dns.iter().map(|d| Ipv4Addr(*d)).collect();
            configure(
                resource,
                false,
                Some((Ipv4Addr(s.addr), s.prefix)),
                s.gateway.map(Ipv4Addr),
                &dns,
            )
        }
    }
}

// ---- name resolution --------------------------------------------------------------------

/// How names are looked up: DNS servers, timeouts.
#[derive(Clone, Debug)]
pub struct Resolver {
    pub servers: Vec<SocketAddr>,
    /// Per-query wait (doubles on each retry round).
    pub timeout: Duration,
    /// Rounds over all servers.
    pub attempts: u32,
    pub use_hosts: bool,
}

/// The result of [`Resolver::lookup`].
#[derive(Clone, Debug, Default)]
pub struct Lookup {
    pub addrs: Vec<Ipv4Addr>,
    /// Canonical names followed, in order (the last one owns the addresses).
    pub aliases: Vec<String>,
}

static QUERY_ID: AtomicU32 = AtomicU32::new(0);

impl Resolver {
    /// The system configuration: DNS servers across configured interfaces (lowest metric
    /// first), `/etc/hosts`.
    pub fn system() -> Resolver {
        let mut servers: Vec<SocketAddr> = Vec::new();
        if let Ok(mut list) = interfaces() {
            list.sort_by_key(|i| (i.metric, i.id));
            for i in list {
                if !i.link_up {
                    continue;
                }
                for d in i.dns {
                    let sa = SocketAddr::v4(d, dns::PORT);
                    if !servers.contains(&sa) {
                        servers.push(sa);
                    }
                }
            }
        }
        if servers.is_empty()
            && let Ok(i) = interface()
        {
            servers.extend(i.dns.iter().map(|d| SocketAddr::v4(*d, dns::PORT)));
        }
        Resolver {
            servers,
            timeout: Duration::from_millis(1000),
            attempts: 3,
            use_hosts: true,
        }
    }

    pub fn with_servers(servers: Vec<SocketAddr>) -> Resolver {
        Resolver {
            servers,
            timeout: Duration::from_millis(1000),
            attempts: 3,
            use_hosts: false,
        }
    }

    /// IPv4 addresses of `host` (`NOT_FOUND`: no such name / no address; `TIMED_OUT`: no
    /// server answered; `UNREACHABLE`: no DNS server configured).
    pub fn resolve(&self, host: &str) -> Result<Vec<Ipv4Addr>> {
        self.lookup(host).map(|l| l.addrs)
    }

    /// Like [`resolve`](Self::resolve), also reporting the aliases (CNAMEs) followed.
    pub fn lookup(&self, host: &str) -> Result<Lookup> {
        let host = host.trim_end_matches('.');
        if let Some(a) = Ipv4Addr::parse(host) {
            return Ok(Lookup {
                addrs: vec![a],
                aliases: Vec::new(),
            });
        }
        if self.use_hosts
            && let Ok(h) = crate::fs::read_to_string("/etc/hosts")
            && let Some(a) = dns::hosts_lookup(&h, host)
        {
            return Ok(Lookup {
                addrs: vec![Ipv4Addr(a)],
                aliases: Vec::new(),
            });
        }
        if self.servers.is_empty() {
            return Err(Error::UNREACHABLE);
        }
        let mut name = String::from(host);
        let mut aliases = Vec::new();
        for _ in 0..=dns::MAX_CNAME_HOPS {
            let r = self.query(&name)?;
            aliases.extend(r.aliases(&name));
            match r.resolve(&name) {
                Ok(dns::Resolution::Addrs(a)) => {
                    return Ok(Lookup {
                        addrs: a.into_iter().map(Ipv4Addr).collect(),
                        aliases,
                    });
                }
                Ok(dns::Resolution::QueryAgain(next)) => name = next,
                Err(_) => return Err(Error::NOT_FOUND),
            }
        }
        Err(Error::NOT_FOUND)
    }

    /// One A query, retried over the servers with growing timeouts.
    fn query(&self, name: &str) -> Result<dns::Response> {
        let sock = UdpSocket::bind(SocketAddr::v4(Ipv4Addr::UNSPECIFIED, 0))?;
        let mut buf = vec![0u8; dns::MAX_UDP];
        let mut wait = self.timeout;
        let mut last = Error::TIMED_OUT;
        for _ in 0..self.attempts.max(1) {
            for &server in &self.servers {
                // Unpredictable ids (with the kernel-chosen random source port) are what keeps an
                // off-path attacker from spoofing answers; the clock is only the fallback of a
                // machine without an entropy source.
                let id = match crate::random::u64() {
                    Ok(r) => r as u16,
                    Err(_) => (crate::sys::clock_get() as u32)
                        .wrapping_mul(2654435761)
                        .wrapping_add(QUERY_ID.fetch_add(1, Ordering::Relaxed))
                        as u16,
                };
                let q = dns::build_query(id, name, dns::TYPE_A).map_err(|_| Error::INVALID)?;
                if let Err(e) = sock.send_to(&q, server) {
                    last = e;
                    continue;
                }
                let deadline = Instant::after(wait);
                loop {
                    let (n, from) = match sock.recv_deadline(&mut buf, deadline.as_nanos()) {
                        Ok(v) => v,
                        Err(Error::TIMED_OUT) => break,
                        Err(e) => {
                            last = e;
                            break;
                        }
                    };
                    if from != server {
                        continue; // not our server: ignore (spoofing)
                    }
                    match dns::parse_response(&buf[..n], id, name, dns::TYPE_A) {
                        Ok(r) => return Ok(r),
                        Err(dns::DnsError::Mismatch) | Err(dns::DnsError::Malformed) => continue,
                        Err(dns::DnsError::NoSuchName) => return Err(Error::NOT_FOUND),
                        Err(_) => {
                            last = Error::IO;
                            break; // server failure: next server
                        }
                    }
                }
            }
            wait *= 2;
        }
        Err(last)
    }
}

/// IPv4 addresses of `host` with the system resolver.
pub fn resolve(host: &str) -> Result<Vec<Ipv4Addr>> {
    Resolver::system().resolve(host)
}

/// A short human-readable reason for a network error (for tools).
pub fn error_text(e: Error) -> &'static str {
    match e {
        Error::CONN_REFUSED => "connection refused",
        Error::CONN_RESET => "connection reset by peer",
        Error::UNREACHABLE => "no route to host",
        Error::NET_DOWN => "network is down",
        Error::TIMED_OUT => "timed out",
        Error::NOT_FOUND => "host not found",
        Error::ADDR_IN_USE => "address in use",
        Error::NOT_CONNECTED => "not connected",
        Error::PEER_CLOSED => "connection closed",
        Error::TOO_BIG => "message too long",
        Error::LIMIT => "too many sockets",
        Error::CANCELED => "interrupted",
        _ => e.name(),
    }
}

// ---- HTTP glue (`vibe_http` over TCP) -----------------------------------------------------

/// Where an HTTP transfer failed (tools map these to exit codes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpNetError {
    /// The host name did not resolve.
    Resolve(Error),
    /// No connection could be made.
    Connect(Error),
    /// Reading or writing the connection failed.
    Io(Error),
    /// `https://` through a connector without TLS ([`HttpConnector`]; use
    /// `vibe_rt::tls::HttpsConnector`).
    TlsUnsupported,
    /// The TLS handshake or connection failed (certificate, protocol, truncation).
    Tls(vibe_tls::Error),
    /// HTTPS without an entropy source (fails closed, nothing sent).
    NoEntropy,
    /// HTTPS without a wall clock (fails closed, nothing sent).
    NoTime,
}

/// A TCP connection as a `vibe_http::http::Conn`.
pub struct HttpConn(pub TcpStream);

impl vibe_http::http::Conn for HttpConn {
    type Error = HttpNetError;
    fn read(&mut self, buf: &mut [u8]) -> core::result::Result<usize, HttpNetError> {
        match self.0.read(buf) {
            // A reset after the last byte is an end of stream for "until close" bodies; a
            // truncated body is still detected by the framing layer.
            Err(Error::CONN_RESET) => Err(HttpNetError::Io(Error::CONN_RESET)),
            r => r.map_err(HttpNetError::Io),
        }
    }
    fn write_all(&mut self, data: &[u8]) -> core::result::Result<(), HttpNetError> {
        self.0.write_all(data).map_err(HttpNetError::Io)
    }
}

/// Opens plain HTTP connections: resolves, connects (within `connect_timeout` and `deadline`)
/// and applies `deadline` to every read and write. `https://` URLs are refused
/// ([`HttpNetError::TlsUnsupported`]): `vibe_rt::tls::HttpsConnector` handles both (and links
/// the TLS code, which programs that only speak plain HTTP do not pay for).
pub struct HttpConnector {
    pub deadline: Option<Instant>,
    pub connect_timeout: Duration,
    pub resolver: Resolver,
    /// The address of the last connection (for `curl -v`).
    pub last_peer: Option<SocketAddr>,
}

impl HttpConnector {
    pub fn new(deadline: Option<Instant>) -> HttpConnector {
        HttpConnector {
            deadline,
            connect_timeout: Duration::from_secs(60),
            resolver: Resolver::system(),
            last_peer: None,
        }
    }
}

impl vibe_http::http::Connector for HttpConnector {
    type Error = HttpNetError;
    type Conn = HttpConn;
    fn connect(
        &mut self,
        url: &vibe_http::url::Url,
    ) -> core::result::Result<HttpConn, HttpNetError> {
        if url.scheme == vibe_http::url::Scheme::Https {
            return Err(HttpNetError::TlsUnsupported);
        }
        let addrs = self
            .resolver
            .resolve(&url.host)
            .map_err(HttpNetError::Resolve)?;
        let limit = Instant::after(self.connect_timeout);
        let d = self.deadline.map_or(limit, |d| d.min(limit));
        let mut last = Error::UNREACHABLE;
        for a in addrs {
            let sa = SocketAddr::v4(a, url.port);
            match TcpStream::connect_deadline(sa, Some(d)) {
                Ok(mut s) => {
                    s.set_deadline(self.deadline);
                    self.last_peer = Some(sa);
                    return Ok(HttpConn(s));
                }
                Err(e) => last = e,
            }
        }
        Err(HttpNetError::Connect(last))
    }
}
