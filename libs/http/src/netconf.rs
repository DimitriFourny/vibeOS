//! The saved network configuration, `/data/etc/net.conf`: written by the Settings app, applied
//! at boot by init. Same conventions as the desktop preferences (`desktop.conf`): one
//! `key = value` per line, `#` comment lines, `key = value # note`, unknown keys ignored.
//!
//! | key | value |
//! |---|---|
//! | `mode` | `dhcp` or `static` (required) |
//! | `address` | `A.B.C.D/PREFIX` (required for `static`) |
//! | `gateway` | `A.B.C.D` (optional) |
//! | `dns` | up to three `A.B.C.D`, separated by commas (optional) |
//!
//! Unlike the desktop preferences, which fall back key by key, this file is all or nothing: a
//! half-understood network configuration is worse than none, so any problem (not UTF-8,
//! larger than [`MAX_FILE`], a line without `=`, a bad value, a static mode without an
//! address, an address that cannot belong to a host) rejects the whole file and the system
//! keeps DHCP. The field checks ([`parse_addr`], [`parse_prefix`], [`check_gateway`],
//! [`parse_dns`]) are the ones the Settings page shows inline, so the UI cannot save a file the
//! boot would reject.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::dns::parse_ipv4;

/// Where the configuration lives.
pub const PATH: &str = "/data/etc/net.conf";
/// Larger files are rejected (the real one is about 150 bytes).
pub const MAX_FILE: usize = 4096;
/// DNS servers kept (the kernel's `net::DNS_MAX`).
pub const DNS_MAX: usize = 3;

/// A static configuration.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Static {
    pub addr: [u8; 4],
    pub prefix: u8,
    pub gateway: Option<[u8; 4]>,
    pub dns: Vec<[u8; 4]>,
}

/// The saved configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NetConf {
    Dhcp,
    Static(Static),
}

/// Why a field is not acceptable: a short sentence for the user.
pub type FieldError = &'static str;

const NOT_IPV4: FieldError = "Not an IPv4 address: four numbers from 0 to 255 separated by dots.";
const RESERVED: FieldError =
    "Reserved: 0.x, 127.x (this computer), multicast and broadcast addresses cannot be used.";

/// ASCII blanks only (the file is ASCII; avoids Unicode tables in init).
fn trim(s: &str) -> &str {
    s.trim_matches(|c| c == ' ' || c == '\t' || c == '\r')
}

fn unicast(a: [u8; 4]) -> bool {
    a[0] != 0 && a[0] != 127 && a[0] < 224
}

/// The netmask of a prefix length (`24` → `255.255.255.0`).
pub fn netmask(prefix: u8) -> [u8; 4] {
    let m = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix.min(32) as u32)
    };
    m.to_be_bytes()
}

/// The network a host address belongs to (`10.0.2.20/24` → `10.0.2.0`).
pub fn network(addr: [u8; 4], prefix: u8) -> [u8; 4] {
    (u32::from_be_bytes(addr) & u32::from_be_bytes(netmask(prefix))).to_be_bytes()
}

/// A host address: dotted quad, not reserved.
pub fn parse_addr(s: &str) -> Result<[u8; 4], FieldError> {
    let s = trim(s);
    if s.is_empty() {
        return Err("Enter this computer's address, like 192.168.1.20.");
    }
    let a = parse_ipv4(s).ok_or(NOT_IPV4)?;
    if !unicast(a) {
        return Err(RESERVED);
    }
    Ok(a)
}

/// A prefix length, 1 to 32, digits only.
pub fn parse_prefix(s: &str) -> Result<u8, FieldError> {
    let s = trim(s);
    let bad = "Enter a prefix length from 1 to 32 (24 means 255.255.255.0).";
    if s.is_empty() || s.len() > 2 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad);
    }
    let p: u8 = s.parse().map_err(|_| bad)?;
    if !(1..=32).contains(&p) {
        return Err(bad);
    }
    Ok(p)
}

/// `addr` as a host of `addr/prefix`: not the network's own address nor its broadcast
/// address (prefixes up to 30; /31 and /32 have no such addresses).
pub fn check_host(addr: [u8; 4], prefix: u8) -> Result<(), FieldError> {
    if prefix <= 30 {
        let a = u32::from_be_bytes(addr);
        let host = a & !u32::from_be_bytes(netmask(prefix));
        if host == 0 {
            return Err("This is the network's own address: pick a host address in it.");
        }
        if host == !u32::from_be_bytes(netmask(prefix)) {
            return Err("This is the network's broadcast address: pick a host address in it.");
        }
    }
    Ok(())
}

/// The gateway field (empty: no gateway, only the local network is reachable): a host of
/// the same network, other than the computer itself.
pub fn check_gateway(s: &str, addr: [u8; 4], prefix: u8) -> Result<Option<[u8; 4]>, FieldError> {
    let s = trim(s);
    if s.is_empty() {
        return Ok(None);
    }
    let g = parse_ipv4(s).ok_or(NOT_IPV4)?;
    gateway_ok(g, addr, prefix).map(|_| Some(g))
}

fn gateway_ok(g: [u8; 4], addr: [u8; 4], prefix: u8) -> Result<(), FieldError> {
    if !unicast(g) {
        return Err(RESERVED);
    }
    if g == addr {
        return Err("The gateway is another computer: not this one's own address.");
    }
    if network(g, prefix) != network(addr, prefix) || check_host(g, prefix).is_err() {
        return Err("The gateway must be a host on the same network as the address.");
    }
    Ok(())
}

/// The DNS server field (empty: none).
pub fn parse_dns(s: &str) -> Result<Option<[u8; 4]>, FieldError> {
    let s = trim(s);
    if s.is_empty() {
        return Ok(None);
    }
    let d = parse_ipv4(s).ok_or(NOT_IPV4)?;
    if !unicast(d) {
        return Err(RESERVED);
    }
    Ok(Some(d))
}

impl Static {
    /// The checks the fields get, on the whole configuration.
    pub fn validate(&self) -> Result<(), FieldError> {
        if !unicast(self.addr) {
            return Err(RESERVED);
        }
        if !(1..=32).contains(&self.prefix) {
            return Err("bad prefix length");
        }
        check_host(self.addr, self.prefix)?;
        if let Some(g) = self.gateway {
            gateway_ok(g, self.addr, self.prefix)?;
        }
        if self.dns.len() > DNS_MAX || self.dns.iter().any(|d| !unicast(*d)) {
            return Err("bad DNS server");
        }
        Ok(())
    }
}

/// `a.b.c.d`.
pub fn fmt_ip(a: [u8; 4]) -> String {
    format!("{}.{}.{}.{}", a[0], a[1], a[2], a[3])
}

/// The first problem of a rejected file (`line` 0: the file as a whole). Displays as
/// `line 3: bad address`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParseError {
    pub line: usize,
    pub why: &'static str,
}

impl core::fmt::Display for ParseError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if self.line > 0 {
            write!(f, "line {}: ", self.line)?;
        }
        f.write_str(self.why)
    }
}

fn whole(why: &'static str) -> ParseError {
    ParseError { line: 0, why }
}

/// Parses the file. `Err` describes the first problem: the caller keeps DHCP and logs it.
/// (No allocation or formatting on the error path: init links this.)
pub fn parse(bytes: &[u8]) -> Result<NetConf, ParseError> {
    if bytes.len() > MAX_FILE {
        return Err(whole("larger than 4 KiB"));
    }
    let text = core::str::from_utf8(bytes).map_err(|_| whole("not UTF-8"))?;
    let (mut mode, mut addr, mut gateway, mut dns) = (None, None, None, None);
    for (n, line) in text.lines().enumerate() {
        let bad = |why: &'static str| ParseError { line: n + 1, why };
        // Bytes, not chars: no Unicode tables in init for a file that is ASCII.
        if line
            .bytes()
            .any(|b| (b < 0x20 && b != b'\t' && b != b'\r') || b == 0x7f)
        {
            return Err(bad("control characters"));
        }
        let t = trim(line);
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let (k, v) = t
            .split_once('=')
            .ok_or_else(|| bad("expected 'key = value'"))?;
        let v = trim(v);
        // "key = value # note": an inline comment needs a blank before '#'.
        let end = v
            .as_bytes()
            .iter()
            .enumerate()
            .position(|(i, &b)| b == b'#' && (i == 0 || v.as_bytes()[i - 1] == b' '))
            .unwrap_or(v.len());
        let v = trim(v.get(..end).unwrap_or(v));
        match trim(k) {
            "mode" => {
                mode = Some(match v {
                    "dhcp" => false,
                    "static" => true,
                    _ => return Err(bad("mode is 'dhcp' or 'static'")),
                })
            }
            "address" => {
                let (a, p) = v
                    .split_once('/')
                    .ok_or_else(|| bad("address is A.B.C.D/PREFIX"))?;
                let a = parse_addr(a).map_err(|_| bad("bad address"))?;
                let p = parse_prefix(p).map_err(|_| bad("bad prefix length"))?;
                addr = Some((a, p));
            }
            "gateway" => gateway = Some((n, v)),
            "dns" => {
                let mut list = Vec::new();
                for d in v.split(',').map(trim).filter(|d| !d.is_empty()) {
                    match parse_dns(d) {
                        Ok(Some(d)) if list.len() < DNS_MAX => list.push(d),
                        Ok(_) => return Err(bad("more than three DNS servers")),
                        Err(_) => return Err(bad("bad DNS server")),
                    }
                }
                dns = Some(list);
            }
            _ => {}
        }
    }
    match mode {
        None => Err(whole("no 'mode'")),
        Some(false) => Ok(NetConf::Dhcp),
        Some(true) => {
            let (a, p) = addr.ok_or(whole("static mode without 'address'"))?;
            check_host(a, p).map_err(|_| whole("the address is not a host address"))?;
            let gateway = match gateway {
                None => None,
                Some((n, g)) => check_gateway(g, a, p).map_err(|_| ParseError {
                    line: n + 1,
                    why: "gateway not a host of the address's network",
                })?,
            };
            Ok(NetConf::Static(Static {
                addr: a,
                prefix: p,
                gateway,
                dns: dns.unwrap_or_default(),
            }))
        }
    }
}

/// The file contents for `c`.
pub fn to_text(c: &NetConf) -> String {
    let mut s = String::from(
        "# vibeOS network configuration (written by Settings, applied at boot).\n\
         # The kernel command line (ip=..., net=off) takes precedence.\n",
    );
    match c {
        NetConf::Dhcp => s.push_str("mode = dhcp\n"),
        NetConf::Static(st) => {
            s.push_str("mode = static\n");
            s.push_str(&format!("address = {}/{}\n", fmt_ip(st.addr), st.prefix));
            if let Some(g) = st.gateway {
                s.push_str(&format!("gateway = {}\n", fmt_ip(g)));
            }
            if !st.dns.is_empty() {
                let list: Vec<String> = st.dns.iter().map(|d| fmt_ip(*d)).collect();
                s.push_str(&format!("dns = {}\n", list.join(", ")));
            }
        }
    }
    s
}
