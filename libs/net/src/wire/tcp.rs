//! TCP segments (RFC 9293) with the MSS (RFC 9293 3.7.1) and window scale (RFC 7323)
//! options. Other options (SACK-permitted, timestamps, ...) are parsed over and ignored.

use super::{be16, be32, fold, pseudo_sum, put16, put32, sum};
use crate::addr::Ipv4Addr;
use crate::wire::ipv4::PROTO_TCP;

pub const HEADER_LEN: usize = 20;
/// Room for the options we send (MSS 4 + NOP + window scale 3).
pub const MAX_OPTIONS: usize = 8;

pub const FIN: u8 = 0x01;
pub const SYN: u8 = 0x02;
pub const RST: u8 = 0x04;
pub const PSH: u8 = 0x08;
pub const ACK: u8 = 0x10;
pub const URG: u8 = 0x20;

/// Largest window scale shift (RFC 7323 2.3).
pub const MAX_WSCALE: u8 = 14;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub mss: Option<u16>,
    pub wscale: Option<u8>,
}

#[derive(Clone, Copy, Debug)]
pub struct Segment<'a> {
    pub src_port: u16,
    pub dst_port: u16,
    pub seq: u32,
    pub ack: u32,
    pub flags: u8,
    pub window: u16,
    pub opts: Options,
    pub payload: &'a [u8],
}

impl Segment<'_> {
    pub fn has(&self, f: u8) -> bool {
        self.flags & f != 0
    }

    /// Sequence space the segment occupies (SYN and FIN count one each).
    pub fn seq_len(&self) -> u32 {
        self.payload.len() as u32 + self.has(SYN) as u32 + self.has(FIN) as u32
    }
}

fn parse_options(mut o: &[u8]) -> Options {
    let mut r = Options::default();
    while let Some(&kind) = o.first() {
        match kind {
            0 => break,
            1 => o = &o[1..],
            _ => {
                let Some(&len) = o.get(1) else { break };
                let len = len as usize;
                if len < 2 || len > o.len() {
                    break; // malformed: ignore the rest
                }
                match (kind, len) {
                    (2, 4) => r.mss = Some(be16(o, 2)),
                    (3, 3) => r.wscale = Some(o[2].min(MAX_WSCALE)),
                    _ => {}
                }
                o = &o[len..];
            }
        }
    }
    r
}

/// Parses a segment from `src` to `dst`, verifying the checksum.
pub fn parse(b: &[u8], src: Ipv4Addr, dst: Ipv4Addr) -> Option<Segment<'_>> {
    if b.len() < HEADER_LEN {
        return None;
    }
    let off = (b[12] >> 4) as usize * 4;
    if off < HEADER_LEN || off > b.len() {
        return None;
    }
    if fold(sum(pseudo_sum(src, dst, PROTO_TCP, b.len()), b)) != 0 {
        return None;
    }
    Some(Segment {
        src_port: be16(b, 0),
        dst_port: be16(b, 2),
        seq: be32(b, 4),
        ack: be32(b, 8),
        flags: b[13] & 0x3f,
        window: be16(b, 14),
        opts: parse_options(&b[HEADER_LEN..off]),
        payload: &b[off..],
    })
}

/// Header length for a segment carrying `opts`.
pub fn header_len(opts: &Options) -> usize {
    HEADER_LEN + if opts.mss.is_some() { 4 } else { 0 } + if opts.wscale.is_some() { 4 } else { 0 }
}

/// Fields of a segment to emit.
#[derive(Clone, Copy, Debug)]
pub struct Repr {
    pub src_port: u16,
    pub dst_port: u16,
    pub seq: u32,
    pub ack: u32,
    pub flags: u8,
    pub window: u16,
    pub opts: Options,
}

/// Writes header and options at `b[..header_len]` for the `payload_len` bytes that follow,
/// with checksum. Returns the header length.
pub fn emit(b: &mut [u8], r: &Repr, src: Ipv4Addr, dst: Ipv4Addr, payload_len: usize) -> usize {
    let hl = header_len(&r.opts);
    put16(b, 0, r.src_port);
    put16(b, 2, r.dst_port);
    put32(b, 4, r.seq);
    put32(b, 8, r.ack);
    b[12] = ((hl / 4) as u8) << 4;
    b[13] = r.flags;
    put16(b, 14, r.window);
    put16(b, 16, 0);
    put16(b, 18, 0);
    let mut i = HEADER_LEN;
    if let Some(m) = r.opts.mss {
        b[i] = 2;
        b[i + 1] = 4;
        put16(b, i + 2, m);
        i += 4;
    }
    if let Some(s) = r.opts.wscale {
        b[i] = 1;
        b[i + 1] = 3;
        b[i + 2] = 3;
        b[i + 3] = s;
        i += 4;
    }
    debug_assert_eq!(i, hl);
    let len = hl + payload_len;
    let c = fold(sum(pseudo_sum(src, dst, PROTO_TCP, len), &b[..len]));
    put16(b, 16, c);
    hl
}

/// Sequence number comparisons (modulo 2^32).
#[inline]
pub fn seq_lt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}
#[inline]
pub fn seq_le(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) <= 0
}
#[inline]
pub fn seq_gt(a: u32, b: u32) -> bool {
    seq_lt(b, a)
}
#[inline]
pub fn seq_ge(a: u32, b: u32) -> bool {
    seq_le(b, a)
}
