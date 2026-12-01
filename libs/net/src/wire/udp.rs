//! UDP (RFC 768).

use super::{be16, fold, pseudo_sum, put16, sum};
use crate::addr::Ipv4Addr;
use crate::wire::ipv4::PROTO_UDP;

pub const HEADER_LEN: usize = 8;

pub struct Datagram<'a> {
    pub src_port: u16,
    pub dst_port: u16,
    pub payload: &'a [u8],
}

/// Parses a datagram carried from `src` to `dst`; checks the length and (if present) the
/// checksum.
pub fn parse(b: &[u8], src: Ipv4Addr, dst: Ipv4Addr) -> Option<Datagram<'_>> {
    if b.len() < HEADER_LEN {
        return None;
    }
    let len = be16(b, 4) as usize;
    if len < HEADER_LEN || len > b.len() {
        return None;
    }
    let b = &b[..len];
    if be16(b, 6) != 0 && fold(sum(pseudo_sum(src, dst, PROTO_UDP, len), b)) != 0 {
        return None;
    }
    Some(Datagram {
        src_port: be16(b, 0),
        dst_port: be16(b, 2),
        payload: &b[HEADER_LEN..],
    })
}

/// Writes the header for the `payload_len` bytes already at `b[8..]`, with checksum.
pub fn emit(
    b: &mut [u8],
    src: Ipv4Addr,
    dst: Ipv4Addr,
    src_port: u16,
    dst_port: u16,
    payload_len: usize,
) {
    let len = HEADER_LEN + payload_len;
    put16(b, 0, src_port);
    put16(b, 2, dst_port);
    put16(b, 4, len as u16);
    put16(b, 6, 0);
    let c = fold(sum(pseudo_sum(src, dst, PROTO_UDP, len), &b[..len]));
    // 0 means "no checksum": a computed 0 is sent as all ones.
    put16(b, 6, if c == 0 { 0xffff } else { c });
}
