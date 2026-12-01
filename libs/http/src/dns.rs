//! DNS messages (RFC 1035): A-record queries, response parsing with name compression and
//! CNAME chains, and a small server-side encoder (tests, the xtask test responder).
//!
//! Parsing is defensive: every length and pointer is checked, compression pointers may only
//! go backwards and are followed at most [`MAX_JUMPS`] times, record counts are capped.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

pub const TYPE_A: u16 = 1;
pub const TYPE_CNAME: u16 = 5;
pub const TYPE_AAAA: u16 = 28;
pub const CLASS_IN: u16 = 1;
pub const PORT: u16 = 53;
/// Largest message over UDP without EDNS.
pub const MAX_UDP: usize = 512;
const MAX_JUMPS: usize = 16;
const MAX_RECORDS: usize = 64;
/// CNAME hops followed (within one answer and across queries).
pub const MAX_CNAME_HOPS: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DnsError {
    /// Not a valid host name for a query.
    BadName,
    /// Malformed or truncated message.
    Malformed,
    /// Not the answer to our query (id / question mismatch): ignore it.
    Mismatch,
    /// The name does not exist (NXDOMAIN).
    NoSuchName,
    /// The server failed (SERVFAIL, REFUSED, ...): try another one.
    Server(u8),
    /// The answer was truncated (TC): would need TCP.
    Truncated,
    /// Too many CNAME hops, or a CNAME loop.
    CnameLoop,
    /// The name exists but has no address.
    NoAddress,
}

impl fmt::Display for DnsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DnsError::BadName => f.write_str("invalid host name"),
            DnsError::Malformed => f.write_str("malformed DNS answer"),
            DnsError::Mismatch => f.write_str("unrelated DNS answer"),
            DnsError::NoSuchName => f.write_str("no such host"),
            DnsError::Server(c) => write!(f, "DNS server failure (rcode {c})"),
            DnsError::Truncated => f.write_str("DNS answer truncated"),
            DnsError::CnameLoop => f.write_str("CNAME loop"),
            DnsError::NoAddress => f.write_str("host has no IPv4 address"),
        }
    }
}

fn be16(b: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*b.get(i)?, *b.get(i + 1)?]))
}

fn be32(b: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_be_bytes([
        *b.get(i)?,
        *b.get(i + 1)?,
        *b.get(i + 2)?,
        *b.get(i + 3)?,
    ]))
}

/// Checks a host name and appends its wire encoding (labels + root).
fn encode_name(out: &mut Vec<u8>, name: &str) -> Result<(), DnsError> {
    let name = name.strip_suffix('.').unwrap_or(name);
    if name.is_empty() || name.len() > 253 {
        return Err(DnsError::BadName);
    }
    for label in name.split('.') {
        if label.is_empty()
            || label.len() > 63
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(DnsError::BadName);
        }
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
    Ok(())
}

/// A standard recursive query for `name` (`qtype` usually [`TYPE_A`]).
pub fn build_query(id: u16, name: &str, qtype: u16) -> Result<Vec<u8>, DnsError> {
    let mut m = Vec::with_capacity(12 + name.len() + 6);
    m.extend_from_slice(&id.to_be_bytes());
    m.extend_from_slice(&0x0100u16.to_be_bytes()); // RD
    m.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]);
    encode_name(&mut m, name)?;
    m.extend_from_slice(&qtype.to_be_bytes());
    m.extend_from_slice(&CLASS_IN.to_be_bytes());
    Ok(m)
}

/// Reads a (possibly compressed) name at `off`; returns it and the offset after it in the
/// original position.
fn read_name(m: &[u8], mut off: usize) -> Option<(String, usize)> {
    let mut name = String::new();
    let mut end = None;
    let mut jumps = 0;
    loop {
        let len = *m.get(off)? as usize;
        match len & 0xc0 {
            0x00 => {
                if len == 0 {
                    return Some((name, end.unwrap_or(off + 1)));
                }
                let label = m.get(off + 1..off + 1 + len)?;
                if !name.is_empty() {
                    name.push('.');
                }
                for &c in label {
                    name.push(c.to_ascii_lowercase() as char);
                }
                if name.len() > 255 {
                    return None;
                }
                off += 1 + len;
            }
            0xc0 => {
                let ptr = (be16(m, off)? & 0x3fff) as usize;
                // Only backwards: no loops, bounded.
                if ptr >= off || jumps >= MAX_JUMPS {
                    return None;
                }
                jumps += 1;
                end.get_or_insert(off + 2);
                off = ptr;
            }
            _ => return None,
        }
    }
}

/// One resource record of interest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Record {
    A {
        name: String,
        addr: [u8; 4],
        ttl: u32,
    },
    Cname {
        name: String,
        target: String,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Response {
    pub records: Vec<Record>,
}

/// Parses the answer to query `id` for `qname`/`qtype`.
pub fn parse_response(m: &[u8], id: u16, qname: &str, qtype: u16) -> Result<Response, DnsError> {
    if m.len() < 12 {
        return Err(DnsError::Malformed);
    }
    if be16(m, 0) != Some(id) {
        return Err(DnsError::Mismatch);
    }
    let flags = be16(m, 2).ok_or(DnsError::Malformed)?;
    if flags & 0x8000 == 0 || (flags >> 11) & 0xf != 0 {
        return Err(DnsError::Mismatch); // not a standard response
    }
    if flags & 0x0200 != 0 {
        return Err(DnsError::Truncated);
    }
    let qd = be16(m, 4).ok_or(DnsError::Malformed)? as usize;
    let an = be16(m, 6).ok_or(DnsError::Malformed)? as usize;
    let mut off = 12;
    if qd != 1 {
        return Err(DnsError::Mismatch);
    }
    let (qn, next) = read_name(m, off).ok_or(DnsError::Malformed)?;
    if !qn.eq_ignore_ascii_case(qname.trim_end_matches('.'))
        || be16(m, next) != Some(qtype)
        || be16(m, next + 2) != Some(CLASS_IN)
    {
        return Err(DnsError::Mismatch);
    }
    off = next + 4;
    match flags & 0xf {
        0 => {}
        3 => return Err(DnsError::NoSuchName),
        c => return Err(DnsError::Server(c as u8)),
    }
    let mut r = Response::default();
    for _ in 0..an.min(MAX_RECORDS) {
        let (name, next) = read_name(m, off).ok_or(DnsError::Malformed)?;
        let ty = be16(m, next).ok_or(DnsError::Malformed)?;
        let class = be16(m, next + 2).ok_or(DnsError::Malformed)?;
        let ttl = be32(m, next + 4).ok_or(DnsError::Malformed)?;
        let rdlen = be16(m, next + 8).ok_or(DnsError::Malformed)? as usize;
        let rd = next + 10;
        if rd + rdlen > m.len() {
            return Err(DnsError::Malformed);
        }
        if class == CLASS_IN {
            match (ty, rdlen) {
                (TYPE_A, 4) => r.records.push(Record::A {
                    name,
                    addr: [m[rd], m[rd + 1], m[rd + 2], m[rd + 3]],
                    ttl,
                }),
                (TYPE_CNAME, _) => {
                    let (target, after) = read_name(m, rd).ok_or(DnsError::Malformed)?;
                    if after > rd + rdlen {
                        return Err(DnsError::Malformed);
                    }
                    r.records.push(Record::Cname { name, target });
                }
                _ => {}
            }
        }
        off = rd + rdlen;
    }
    Ok(r)
}

/// What an answer says about `qname`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resolution {
    /// Addresses of the name (after following CNAMEs inside the answer).
    Addrs(Vec<[u8; 4]>),
    /// The chain ends in a CNAME whose target the answer does not resolve: query it.
    QueryAgain(String),
}

impl Response {
    /// The CNAME targets followed from `qname` within this answer, in order.
    pub fn aliases(&self, qname: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut name = String::from(qname.trim_end_matches('.'));
        name.make_ascii_lowercase();
        while out.len() < MAX_CNAME_HOPS {
            let next = self.records.iter().find_map(|r| match r {
                Record::Cname { name: n, target } if *n == name => Some(target.clone()),
                _ => None,
            });
            match next {
                Some(t) if !out.contains(&t) => {
                    out.push(t.clone());
                    name = t;
                }
                _ => break,
            }
        }
        out
    }

    /// Follows the CNAME chain starting at `qname` within this answer.
    pub fn resolve(&self, qname: &str) -> Result<Resolution, DnsError> {
        let mut name = String::from(qname.trim_end_matches('.'));
        name.make_ascii_lowercase();
        for _ in 0..=MAX_CNAME_HOPS {
            let addrs: Vec<[u8; 4]> = self
                .records
                .iter()
                .filter_map(|r| match r {
                    Record::A { name: n, addr, .. } if *n == name => Some(*addr),
                    _ => None,
                })
                .collect();
            if !addrs.is_empty() {
                return Ok(Resolution::Addrs(addrs));
            }
            let next = self.records.iter().find_map(|r| match r {
                Record::Cname { name: n, target } if *n == name => Some(target.clone()),
                _ => None,
            });
            match next {
                Some(t) => name = t,
                None if name.eq_ignore_ascii_case(qname.trim_end_matches('.')) => {
                    return Err(DnsError::NoAddress);
                }
                None => return Ok(Resolution::QueryAgain(name)),
            }
        }
        Err(DnsError::CnameLoop)
    }
}

// ---- server side (tests, xtask) ---------------------------------------------------------

/// Parses a query: (id, name, qtype).
pub fn parse_query(m: &[u8]) -> Option<(u16, String, u16)> {
    if m.len() < 12 || be16(m, 2)? & 0x8000 != 0 || be16(m, 4)? != 1 {
        return None;
    }
    let (name, next) = read_name(m, 12)?;
    Some((be16(m, 0)?, name, be16(m, next)?))
}

/// An answer to a query (`records` empty + `nxdomain` = NXDOMAIN). Names are compressed
/// against the question when equal to it.
pub fn build_response(query: &[u8], records: &[Record], nxdomain: bool) -> Option<Vec<u8>> {
    let (id, qname, qtype) = parse_query(query)?;
    let mut m = Vec::new();
    m.extend_from_slice(&id.to_be_bytes());
    let flags: u16 = 0x8180 | if nxdomain { 3 } else { 0 };
    m.extend_from_slice(&flags.to_be_bytes());
    m.extend_from_slice(&1u16.to_be_bytes());
    m.extend_from_slice(&(records.len() as u16).to_be_bytes());
    m.extend_from_slice(&[0, 0, 0, 0]);
    encode_name(&mut m, &qname).ok()?;
    m.extend_from_slice(&qtype.to_be_bytes());
    m.extend_from_slice(&CLASS_IN.to_be_bytes());
    let put_name = |m: &mut Vec<u8>, n: &str| -> Option<()> {
        if n.eq_ignore_ascii_case(&qname) {
            m.extend_from_slice(&[0xc0, 12]);
            Some(())
        } else {
            encode_name(m, n).ok()
        }
    };
    for r in records {
        match r {
            Record::A { name, addr, ttl } => {
                put_name(&mut m, name)?;
                m.extend_from_slice(&TYPE_A.to_be_bytes());
                m.extend_from_slice(&CLASS_IN.to_be_bytes());
                m.extend_from_slice(&ttl.to_be_bytes());
                m.extend_from_slice(&4u16.to_be_bytes());
                m.extend_from_slice(addr);
            }
            Record::Cname { name, target } => {
                put_name(&mut m, name)?;
                m.extend_from_slice(&TYPE_CNAME.to_be_bytes());
                m.extend_from_slice(&CLASS_IN.to_be_bytes());
                m.extend_from_slice(&60u32.to_be_bytes());
                let mut t = Vec::new();
                encode_name(&mut t, target).ok()?;
                m.extend_from_slice(&(t.len() as u16).to_be_bytes());
                m.extend_from_slice(&t);
            }
        }
    }
    Some(m)
}

/// `/etc/hosts` lookup: `ADDR NAME [ALIAS...]` lines, `#` comments.
pub fn hosts_lookup(hosts: &str, name: &str) -> Option<[u8; 4]> {
    for line in hosts.lines() {
        let line = line.split('#').next().unwrap_or("");
        let mut it = line.split_whitespace();
        let Some(addr) = it.next() else { continue };
        if it.any(|n| n.eq_ignore_ascii_case(name.trim_end_matches('.')))
            && let Some(a) = parse_ipv4(addr)
        {
            return Some(a);
        }
    }
    None
}

/// Dotted-quad IPv4 (strict: four decimal parts 0..=255).
pub fn parse_ipv4(s: &str) -> Option<[u8; 4]> {
    let mut out = [0u8; 4];
    let mut parts = s.split('.');
    for o in out.iter_mut() {
        let p = parts.next()?;
        if p.is_empty() || p.len() > 3 || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        *o = p.parse::<u16>().ok().filter(|v| *v <= 255)? as u8;
    }
    parts.next().is_none().then_some(out)
}
