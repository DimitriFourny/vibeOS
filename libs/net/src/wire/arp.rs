//! ARP for IPv4 over Ethernet (RFC 826).

use super::{be16, put16};
use crate::addr::{Ipv4Addr, MacAddr};

pub const LEN: usize = 28;
pub const OP_REQUEST: u16 = 1;
pub const OP_REPLY: u16 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Packet {
    pub op: u16,
    pub sha: MacAddr,
    pub spa: Ipv4Addr,
    pub tha: MacAddr,
    pub tpa: Ipv4Addr,
}

pub fn parse(b: &[u8]) -> Option<Packet> {
    // htype 1 (Ethernet), ptype IPv4, hlen 6, plen 4.
    if b.len() < LEN || be16(b, 0) != 1 || be16(b, 2) != 0x0800 || b[4] != 6 || b[5] != 4 {
        return None;
    }
    let mac = |i: usize| {
        let mut m = [0; 6];
        m.copy_from_slice(&b[i..i + 6]);
        MacAddr(m)
    };
    let ip = |i: usize| Ipv4Addr([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    Some(Packet {
        op: be16(b, 6),
        sha: mac(8),
        spa: ip(14),
        tha: mac(18),
        tpa: ip(24),
    })
}

pub fn emit(b: &mut [u8], p: &Packet) {
    put16(b, 0, 1);
    put16(b, 2, 0x0800);
    b[4] = 6;
    b[5] = 4;
    put16(b, 6, p.op);
    b[8..14].copy_from_slice(&p.sha.0);
    b[14..18].copy_from_slice(&p.spa.0);
    b[18..24].copy_from_slice(&p.tha.0);
    b[24..28].copy_from_slice(&p.tpa.0);
}
