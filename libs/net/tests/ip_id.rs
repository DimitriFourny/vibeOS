//! IPv4 identification: every datagram the stack sends is atomic (DF set, never fragmented),
//! so its ID is 0 (RFC 6864 section 4.1) instead of a global counter that would let an observer
//! count the host's traffic or use it for an idle scan.

mod common;

use common::*;
use vibe_net::wire::{eth, ipv4};
use vibe_net::*;

/// The raw IPv4 headers of the frames a host sends while two hosts talk TCP and UDP.
#[test]
fn every_datagram_is_atomic_with_id_zero() {
    let mut n = Net::new(2, 6864);
    n.keep_log = true;
    let srv = n.s(1).socket(Kind::Tcp).unwrap();
    n.s(1).bind(srv, sa(2, 80)).unwrap();
    n.s(1).listen(srv, 4).unwrap();
    let c = n.s(0).socket(Kind::Tcp).unwrap();
    let now = n.now;
    n.s(0).connect(c, sa(2, 80), now).unwrap();
    n.run_for(S);
    let u = n.s(0).socket(Kind::Udp).unwrap();
    for _ in 0..5 {
        n.s(0).send_to(u, b"datagram", sa(2, 7), 0).unwrap();
    }
    n.run_for(S);
    let mut seen = 0;
    for (_, _, f) in &n.log {
        let Some(e) = eth::parse(f) else { continue };
        if e.ethertype != eth::TYPE_IPV4 {
            continue;
        }
        let h = &e.payload[..ipv4::HEADER_LEN];
        let id = u16::from_be_bytes([h[4], h[5]]);
        let flags = u16::from_be_bytes([h[6], h[7]]);
        assert_eq!(flags, 0x4000, "DF set, MF clear, offset 0");
        assert_eq!(id, 0, "IPv4 identification");
        seen += 1;
    }
    assert!(seen >= 8, "only {seen} IPv4 frames");
}
