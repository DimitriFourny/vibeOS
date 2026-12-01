//! ICMPv4 (RFC 792): echo and destination unreachable.

use super::{be16, checksum, put16};

pub const HEADER_LEN: usize = 8;
pub const ECHO_REPLY: u8 = 0;
pub const DEST_UNREACHABLE: u8 = 3;
pub const ECHO_REQUEST: u8 = 8;
pub const TIME_EXCEEDED: u8 = 11;
/// `DEST_UNREACHABLE` codes.
pub const CODE_NET_UNREACHABLE: u8 = 0;
pub const CODE_HOST_UNREACHABLE: u8 = 1;
pub const CODE_PROTO_UNREACHABLE: u8 = 2;
pub const CODE_PORT_UNREACHABLE: u8 = 3;

pub struct Message<'a> {
    pub ty: u8,
    pub code: u8,
    /// Bytes 4..8 (echo: identifier and sequence number).
    pub rest: [u8; 4],
    pub payload: &'a [u8],
}

impl Message<'_> {
    pub fn echo_id(&self) -> u16 {
        u16::from_be_bytes([self.rest[0], self.rest[1]])
    }
    pub fn echo_seq(&self) -> u16 {
        u16::from_be_bytes([self.rest[2], self.rest[3]])
    }
}

/// Parses a message whose checksum is valid.
pub fn parse(b: &[u8]) -> Option<Message<'_>> {
    if b.len() < HEADER_LEN || checksum(b) != 0 {
        return None;
    }
    Some(Message {
        ty: b[0],
        code: b[1],
        rest: [b[4], b[5], b[6], b[7]],
        payload: &b[HEADER_LEN..],
    })
}

/// Writes the header in front of the `payload_len` bytes already at `b[8..]` and checksums.
pub fn emit(b: &mut [u8], ty: u8, code: u8, rest: [u8; 4], payload_len: usize) {
    b[0] = ty;
    b[1] = code;
    put16(b, 2, 0);
    b[4..8].copy_from_slice(&rest);
    let c = checksum(&b[..HEADER_LEN + payload_len]);
    put16(b, 2, c);
}

/// Finalises a complete message at `b` (type/code/rest already there): fixes the checksum.
pub fn fix_checksum(b: &mut [u8]) {
    put16(b, 2, 0);
    let c = checksum(b);
    put16(b, 2, c);
}

/// The quoted datagram of an error message: (protocol, source port, destination port,
/// destination address) of the packet that triggered it, if it carries enough of it.
pub fn quoted(
    payload: &[u8],
) -> Option<(u8, crate::addr::Ipv4Addr, crate::addr::Ipv4Addr, u16, u16)> {
    if payload.len() < 20 || payload[0] >> 4 != 4 {
        return None;
    }
    let ihl = (payload[0] & 0xf) as usize * 4;
    if ihl < 20 || payload.len() < ihl + 4 {
        return None;
    }
    let ip = |i: usize| {
        crate::addr::Ipv4Addr([payload[i], payload[i + 1], payload[i + 2], payload[i + 3]])
    };
    Some((
        payload[9],
        ip(12),
        ip(16),
        be16(payload, ihl),
        be16(payload, ihl + 2),
    ))
}
