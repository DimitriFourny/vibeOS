//! DHCP client against a scripted server.

mod common;

use common::*;
use vibe_net::dhcp::{self, kind};
use vibe_net::wire::{eth, ipv4, udp};
use vibe_net::*;

const SERVER: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
const OFFERED: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
const DNS: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 3);

fn dhcp_net(seed: u64) -> Net {
    let mut n = Net::new(1, seed);
    let now = n.now;
    n.s(0).configure_static(None, None, &[]).unwrap();
    n.s(0).start_dhcp(now);
    n.stop_on_foreign = true;
    n
}

/// Client messages on the wire since the last call: (message type, frame).
fn client_msgs(n: &mut Net) -> Vec<(u8, Vec<u8>)> {
    let mut out = Vec::new();
    for f in n.foreign.drain(..) {
        let Some(e) = eth::parse(&f) else { continue };
        let Ok((h, p)) = ipv4::parse(e.payload) else {
            continue;
        };
        let Some(u) = udp::parse(p, h.src, h.dst) else {
            continue;
        };
        if u.dst_port == 67
            && let Some(k) = dhcp::message_type(u.payload)
        {
            out.push((k, u.payload.to_vec()));
        }
    }
    out
}

fn reply(n: &mut Net, req: &[u8], k: u8, lease: u32) {
    let msg = dhcp::server_reply(
        req,
        k,
        OFFERED,
        SERVER,
        Ipv4Addr::new(255, 255, 255, 0),
        SERVER,
        DNS,
        lease,
    )
    .unwrap();
    let mut f = vec![0u8; eth::HEADER_LEN + ipv4::HEADER_LEN + udp::HEADER_LEN];
    f.extend_from_slice(&msg);
    let o = eth::HEADER_LEN + ipv4::HEADER_LEN;
    udp::emit(&mut f[o..], SERVER, Ipv4Addr::BROADCAST, 67, 68, msg.len());
    ipv4::emit(
        &mut f[eth::HEADER_LEN..],
        SERVER,
        Ipv4Addr::BROADCAST,
        ipv4::PROTO_UDP,
        64,
        1,
        udp::HEADER_LEN + msg.len(),
    );
    eth::emit(
        &mut f,
        MacAddr::BROADCAST,
        MacAddr([0x52, 0x55, 10, 0, 2, 2]),
        eth::TYPE_IPV4,
    );
    n.inject(0, f);
}

/// Answers DISCOVER with OFFER and REQUEST with ACK (or `on_request`).
fn serve(n: &mut Net, lease: u32, max: u64) -> bool {
    n.run_until(max, |n| {
        for (k, m) in client_msgs(n) {
            match k {
                kind::DISCOVER => reply(n, &m, kind::OFFER, lease),
                kind::REQUEST => reply(n, &m, kind::ACK, lease),
                _ => {}
            }
        }
        n.s(0).addr().is_some()
    })
}

#[test]
fn discover_offer_request_ack() {
    let mut n = dhcp_net(1);
    let t0 = n.now;
    assert!(serve(&mut n, 3600, 10 * S));
    assert!(n.now - t0 < 10 * MS, "bound in {} ms", (n.now - t0) / MS);
    let i = n.s(0).info();
    assert_eq!(i.addr, Some((OFFERED, 24)));
    assert_eq!(i.gateway, Some(SERVER));
    assert_eq!(i.dns[0], Some(DNS));
    assert_eq!(i.dhcp, Some(dhcp::State::Bound));
    // Idle afterwards: the next deadline is T1 (half the lease).
    let d = n.s(0).next_deadline().unwrap();
    assert!(
        d >= n.now + 1799 * S && d <= n.now + 1801 * S,
        "next deadline in {} s",
        (d - n.now) / S
    );
}

#[test]
fn lost_packets_are_retried_with_backoff() {
    let mut n = dhcp_net(2);
    let t0 = n.now;
    // Ignore the first three DISCOVERs.
    let mut ignored = Vec::new();
    n.run_until(20 * S, |n| {
        for (k, _) in client_msgs(n) {
            if k == kind::DISCOVER {
                ignored.push(n.now - t0);
            }
        }
        ignored.len() == 3
    });
    assert_eq!(ignored.len(), 3);
    // Backoff 1 s, 2 s (+ < 250 ms jitter).
    let gaps: Vec<u64> = ignored.windows(2).map(|w| (w[1] - w[0]) / MS).collect();
    assert!(
        gaps[0] >= 1000 && gaps[0] < 1300 && gaps[1] >= 2000 && gaps[1] < 2300,
        "{gaps:?}"
    );
    // Ignore the first REQUEST too.
    let mut skipped = false;
    let ok = n.run_until(60 * S, |n| {
        for (k, m) in client_msgs(n) {
            match k {
                kind::DISCOVER => reply(n, &m, kind::OFFER, 600),
                kind::REQUEST if !skipped => skipped = true,
                kind::REQUEST => reply(n, &m, kind::ACK, 600),
                _ => {}
            }
        }
        n.s(0).addr().is_some()
    });
    assert!(ok);
}

#[test]
fn renewal_rebinding_and_nak() {
    let mut n = dhcp_net(3);
    assert!(serve(&mut n, 100, S));
    let t_bound = n.now;
    // T1 = 50 s: a unicast REQUEST to the server (ARP for it first).
    let mut renew = None;
    n.run_until(100 * S, |n| {
        if !n.foreign.is_empty() {
            for (k, m) in client_msgs(n) {
                if k == kind::REQUEST {
                    renew = Some((n.now, m));
                }
            }
        }
        renew.is_some()
    });
    // The renewal goes unicast to the server: the frame is ARP'd first; our fake server does
    // not answer ARP, so the REQUEST appears only once rebinding (broadcast) starts at T2.
    let (t, m) = renew.expect("no renewal REQUEST");
    assert!(t - t_bound >= 50 * S, "renewal at {} s", (t - t_bound) / S);
    reply(&mut n, &m, kind::ACK, 100);
    assert_eq!(n.s(0).info().dhcp, Some(dhcp::State::Bound));
    assert_eq!(n.s(0).addr(), Some((OFFERED, 24)));
    // Next renewal: answer with NAK: the address is dropped and discovery restarts.
    let mut nak = false;
    n.run_until(200 * S, |n| {
        for (k, m) in client_msgs(n) {
            if k == kind::REQUEST && !nak {
                reply(n, &m, kind::NAK, 100);
                nak = true;
            }
        }
        nak
    });
    assert!(nak);
    assert_eq!(n.s(0).addr(), None);
    assert!(serve(&mut n, 100, 30 * S));
}

#[test]
fn lease_expiry_unconfigures() {
    let mut n = dhcp_net(4);
    assert!(serve(&mut n, 20, S));
    // The server disappears.
    let t0 = n.now;
    n.run_until(60 * S, |n| {
        n.foreign.clear();
        n.s(0).addr().is_none()
    });
    assert!(n.s(0).addr().is_none());
    assert!(n.now - t0 >= 20 * S && n.now - t0 < 22 * S);
}

#[test]
fn garbage_replies_are_ignored() {
    let mut n = dhcp_net(5);
    let mut r = Rng(9);
    for _ in 0..2000 {
        let len = r.below(600) as usize;
        let mut msg: Vec<u8> = (0..len).map(|_| r.next() as u8).collect();
        if msg.len() > 240 && r.chance(500) {
            msg[0] = 2;
            msg[1] = 1;
            msg[2] = 6;
            msg[236..240].copy_from_slice(&[0x63, 0x82, 0x53, 0x63]);
        }
        let mut f = vec![0u8; eth::HEADER_LEN + ipv4::HEADER_LEN + udp::HEADER_LEN];
        f.extend_from_slice(&msg);
        let o = eth::HEADER_LEN + ipv4::HEADER_LEN;
        udp::emit(&mut f[o..], SERVER, Ipv4Addr::BROADCAST, 67, 68, msg.len());
        ipv4::emit(
            &mut f[eth::HEADER_LEN..],
            SERVER,
            Ipv4Addr::BROADCAST,
            ipv4::PROTO_UDP,
            64,
            1,
            udp::HEADER_LEN + msg.len(),
        );
        eth::emit(&mut f, MacAddr::BROADCAST, mac(9), eth::TYPE_IPV4);
        n.inject(0, f);
    }
    assert!(n.s(0).addr().is_none());
    assert!(serve(&mut n, 3600, 10 * S));
}
