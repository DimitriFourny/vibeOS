//! IPv4 headers (RFC 791). Options are accepted and skipped; we never send any.

use super::{be16, checksum, put16};
use crate::addr::Ipv4Addr;

pub const HEADER_LEN: usize = 20;
pub const PROTO_ICMP: u8 = 1;
pub const PROTO_TCP: u8 = 6;
pub const PROTO_UDP: u8 = 17;
pub const DEFAULT_TTL: u8 = 64;
const FLAG_DF: u16 = 0x4000;
const FLAG_MF: u16 = 0x2000;

#[derive(Clone, Copy, Debug)]
pub struct Header {
    pub src: Ipv4Addr,
    pub dst: Ipv4Addr,
    pub proto: u8,
    pub ttl: u8,
    pub id: u16,
    /// More-fragments flag set or a non-zero fragment offset: part of a fragmented datagram.
    pub fragment: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Truncated,
    BadVersion,
    BadChecksum,
}

/// Parses and validates a header; returns it with the payload (trimmed to the total length,
/// so Ethernet padding is dropped).
pub fn parse(b: &[u8]) -> Result<(Header, &[u8]), Error> {
    if b.len() < HEADER_LEN {
        return Err(Error::Truncated);
    }
    if b[0] >> 4 != 4 {
        return Err(Error::BadVersion);
    }
    let ihl = (b[0] & 0xf) as usize * 4;
    let total = be16(b, 2) as usize;
    if ihl < HEADER_LEN || total < ihl || total > b.len() {
        return Err(Error::Truncated);
    }
    if checksum(&b[..ihl]) != 0 {
        return Err(Error::BadChecksum);
    }
    let frag = be16(b, 6);
    let h = Header {
        src: Ipv4Addr([b[12], b[13], b[14], b[15]]),
        dst: Ipv4Addr([b[16], b[17], b[18], b[19]]),
        proto: b[9],
        ttl: b[8],
        id: be16(b, 4),
        fragment: frag & FLAG_MF != 0 || frag & 0x1fff != 0,
    };
    Ok((h, &b[ihl..total]))
}

/// Writes a 20-byte header (DF set: we never fragment) for `payload_len` bytes of payload.
pub fn emit(
    b: &mut [u8],
    src: Ipv4Addr,
    dst: Ipv4Addr,
    proto: u8,
    ttl: u8,
    id: u16,
    payload_len: usize,
) {
    b[0] = 0x45;
    b[1] = 0;
    put16(b, 2, (HEADER_LEN + payload_len) as u16);
    put16(b, 4, id);
    put16(b, 6, FLAG_DF);
    b[8] = ttl;
    b[9] = proto;
    put16(b, 10, 0);
    b[12..16].copy_from_slice(&src.0);
    b[16..20].copy_from_slice(&dst.0);
    let c = checksum(&b[..HEADER_LEN]);
    put16(b, 10, c);
}
