//! Ethernet II frames.

use super::{be16, put16};
use crate::addr::MacAddr;

pub const HEADER_LEN: usize = 14;
pub const TYPE_IPV4: u16 = 0x0800;
pub const TYPE_ARP: u16 = 0x0806;
/// Largest frame we send or accept (no VLAN tags, no jumbo frames).
pub const MAX_FRAME: usize = HEADER_LEN + 1500;

pub struct Frame<'a> {
    pub dst: MacAddr,
    pub src: MacAddr,
    pub ethertype: u16,
    pub payload: &'a [u8],
}

pub fn parse(f: &[u8]) -> Option<Frame<'_>> {
    if f.len() < HEADER_LEN {
        return None;
    }
    let mut dst = [0; 6];
    let mut src = [0; 6];
    dst.copy_from_slice(&f[0..6]);
    src.copy_from_slice(&f[6..12]);
    Some(Frame {
        dst: MacAddr(dst),
        src: MacAddr(src),
        ethertype: be16(f, 12),
        payload: &f[HEADER_LEN..],
    })
}

pub fn emit(b: &mut [u8], dst: MacAddr, src: MacAddr, ethertype: u16) {
    b[0..6].copy_from_slice(&dst.0);
    b[6..12].copy_from_slice(&src.0);
    put16(b, 12, ethertype);
}
