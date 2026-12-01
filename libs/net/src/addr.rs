//! Address types. IPv4 only today; [`IpAddr`] is an enum so IPv6 can be added as a variant
//! without changing the socket layer's signatures.

use core::fmt;

/// An Ethernet MAC address.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct MacAddr(pub [u8; 6]);

impl MacAddr {
    pub const BROADCAST: MacAddr = MacAddr([0xff; 6]);
    pub const ZERO: MacAddr = MacAddr([0; 6]);

    pub fn is_broadcast(&self) -> bool {
        *self == Self::BROADCAST
    }

    pub fn is_multicast(&self) -> bool {
        self.0[0] & 1 != 0
    }

    /// A unicast address a host may use (not zero, not group).
    pub fn is_unicast(&self) -> bool {
        !self.is_multicast() && *self != Self::ZERO
    }
}

impl fmt::Display for MacAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let m = self.0;
        write!(
            f,
            "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            m[0], m[1], m[2], m[3], m[4], m[5]
        )
    }
}

impl fmt::Debug for MacAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// An IPv4 address (network byte order bytes).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Ipv4Addr(pub [u8; 4]);

impl Ipv4Addr {
    pub const UNSPECIFIED: Ipv4Addr = Ipv4Addr([0; 4]);
    pub const BROADCAST: Ipv4Addr = Ipv4Addr([255; 4]);
    pub const LOCALHOST: Ipv4Addr = Ipv4Addr([127, 0, 0, 1]);

    pub const fn new(a: u8, b: u8, c: u8, d: u8) -> Self {
        Self([a, b, c, d])
    }

    pub const fn from_u32(v: u32) -> Self {
        Self(v.to_be_bytes())
    }

    pub const fn to_u32(self) -> u32 {
        u32::from_be_bytes(self.0)
    }

    pub fn octets(self) -> [u8; 4] {
        self.0
    }

    pub fn is_unspecified(self) -> bool {
        self.to_u32() == 0
    }

    pub fn is_broadcast(self) -> bool {
        self == Self::BROADCAST
    }

    pub fn is_loopback(self) -> bool {
        self.0[0] == 127
    }

    /// Class D (224/4).
    pub fn is_multicast(self) -> bool {
        self.0[0] & 0xf0 == 0xe0
    }

    /// Usable as a unicast destination or source.
    pub fn is_unicast(self) -> bool {
        !self.is_unspecified() && !self.is_broadcast() && !self.is_multicast() && self.0[0] < 240
    }

    /// Network mask of `prefix` bits.
    pub fn mask(prefix: u8) -> Ipv4Addr {
        match prefix {
            0 => Ipv4Addr::UNSPECIFIED,
            p => Ipv4Addr::from_u32(u32::MAX << (32 - p.min(32) as u32)),
        }
    }

    /// Prefix length of a contiguous mask (`None` if not contiguous).
    pub fn mask_prefix(self) -> Option<u8> {
        let v = self.to_u32();
        let p = v.leading_ones();
        (v.checked_shl(p).unwrap_or(0) == 0).then_some(p as u8)
    }

    /// True if `self` and `other` are in the same `prefix`-bit network.
    pub fn same_net(self, other: Ipv4Addr, prefix: u8) -> bool {
        let m = Self::mask(prefix).to_u32();
        self.to_u32() & m == other.to_u32() & m
    }

    /// Parses dotted-quad notation (`a.b.c.d`, each 0..=255, no leading `+`, no spaces).
    pub fn parse(s: &str) -> Option<Ipv4Addr> {
        let mut out = [0u8; 4];
        let mut parts = s.split('.');
        for o in out.iter_mut() {
            let p = parts.next()?;
            if p.is_empty() || p.len() > 3 || !p.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let v: u32 = p.bytes().fold(0, |a, b| a * 10 + (b - b'0') as u32);
            *o = u8::try_from(v).ok()?;
        }
        parts.next().is_none().then_some(Ipv4Addr(out))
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

/// An IP address of any supported family.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum IpAddr {
    V4(Ipv4Addr),
}

impl IpAddr {
    pub fn v4(self) -> Ipv4Addr {
        match self {
            IpAddr::V4(a) => a,
        }
    }

    pub fn is_unspecified(self) -> bool {
        match self {
            IpAddr::V4(a) => a.is_unspecified(),
        }
    }

    pub fn is_loopback(self) -> bool {
        match self {
            IpAddr::V4(a) => a.is_loopback(),
        }
    }
}

impl Default for IpAddr {
    fn default() -> Self {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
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

/// An IP address and a port (for ping sockets the "port" is the ICMP echo identifier).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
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

    pub const UNSPECIFIED: SocketAddr = SocketAddr::v4(Ipv4Addr::UNSPECIFIED, 0);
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
