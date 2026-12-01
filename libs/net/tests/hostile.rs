//! Hostile input: malformed and mutated packets of every layer never panic and never make
//! memory grow without bound.

mod common;

use common::*;
use vibe_net::wire::{eth, icmp, ipv4, tcp as wtcp, udp};
use vibe_net::*;

/// A small zoo of valid frames to mutate.
fn seeds() -> Vec<Vec<u8>> {
    let mut v = vec![
        tcp_frame(
            mac(2),
            mac(1),
            sa(2, 1234),
            sa(1, 80),
            1000,
            0,
            wtcp::SYN,
            &[],
        ),
        tcp_frame(
            mac(2),
            mac(1),
            sa(2, 1234),
            sa(1, 80),
            1001,
            5,
            wtcp::ACK,
            b"GET / HTTP/1.1\r\n\r\n",
        ),
        tcp_frame(
            mac(2),
            mac(1),
            sa(2, 1234),
            sa(1, 80),
            1001,
            5,
            wtcp::FIN | wtcp::ACK,
            &[],
        ),
        tcp_frame(
            mac(2),
            mac(1),
            sa(2, 1234),
            sa(1, 80),
            1001,
            5,
            wtcp::RST,
            &[],
        ),
    ];
    // UDP to a bound port and an unbound one.
    for port in [7u16, 9] {
        let payload = b"datagram";
        let mut f = vec![0u8; eth::HEADER_LEN + ipv4::HEADER_LEN + udp::HEADER_LEN];
        f.extend_from_slice(payload);
        let o = eth::HEADER_LEN + ipv4::HEADER_LEN;
        udp::emit(&mut f[o..], ip(2), ip(1), 5555, port, payload.len());
        ipv4::emit(
            &mut f[eth::HEADER_LEN..],
            ip(2),
            ip(1),
            ipv4::PROTO_UDP,
            64,
            1,
            udp::HEADER_LEN + payload.len(),
        );
        eth::emit(&mut f, mac(1), mac(2), eth::TYPE_IPV4);
        v.push(f);
    }
    // ICMP echo request and a destination unreachable.
    let mut f = vec![0u8; eth::HEADER_LEN + ipv4::HEADER_LEN + icmp::HEADER_LEN + 16];
    let o = eth::HEADER_LEN + ipv4::HEADER_LEN;
    icmp::emit(&mut f[o..], icmp::ECHO_REQUEST, 0, [0, 1, 0, 1], 16);
    ipv4::emit(
        &mut f[eth::HEADER_LEN..],
        ip(2),
        ip(1),
        ipv4::PROTO_ICMP,
        64,
        1,
        icmp::HEADER_LEN + 16,
    );
    eth::emit(&mut f, mac(1), mac(2), eth::TYPE_IPV4);
    v.push(f.clone());
    let mut g = vec![0u8; eth::HEADER_LEN + ipv4::HEADER_LEN + icmp::HEADER_LEN + 28];
    g[o + 8] = 0x45;
    g[o + 8 + 9] = ipv4::PROTO_TCP;
    icmp::emit(&mut g[o..], icmp::DEST_UNREACHABLE, 3, [0; 4], 28);
    ipv4::emit(
        &mut g[eth::HEADER_LEN..],
        ip(2),
        ip(1),
        ipv4::PROTO_ICMP,
        64,
        1,
        icmp::HEADER_LEN + 28,
    );
    eth::emit(&mut g, mac(1), mac(2), eth::TYPE_IPV4);
    v.push(g);
    // ARP request for us.
    let mut a = vec![0u8; 60];
    eth::emit(&mut a, MacAddr::BROADCAST, mac(2), eth::TYPE_ARP);
    vibe_net::wire::arp::emit(
        &mut a[14..],
        &vibe_net::wire::arp::Packet {
            op: 1,
            sha: mac(2),
            spa: ip(2),
            tha: MacAddr::ZERO,
            tpa: ip(1),
        },
    );
    v.push(a);
    v
}

fn victim(seed: u64) -> (Net, Vec<SocketId>) {
    let mut n = Net::new(2, seed);
    let (c, s, l) = n.connect_pair(0, 1, 80);
    let u = n.s(0).socket(Kind::Udp).unwrap();
    n.s(0).bind(u, sa(1, 7)).unwrap();
    let p = n.s(0).socket(Kind::Ping).unwrap();
    // Host 0 also listens on 80.
    let l0 = n.s(0).socket(Kind::Tcp).unwrap();
    n.s(0).bind(l0, sa(1, 80)).unwrap();
    n.s(0).listen(l0, 8).unwrap();
    (n, vec![c, s, l, u, p, l0])
}

#[test]
fn random_frames_never_panic() {
    let (mut n, _) = victim(1);
    let mut r = Rng(12345);
    for k in 0..100_000 {
        let len = r.below(1600) as usize;
        let mut f: Vec<u8> = (0..len).map(|_| r.next() as u8).collect();
        // Make a good share of them look like ours so they get past the first checks.
        if f.len() >= 34 && r.chance(700) {
            f[0..6].copy_from_slice(&mac(1).0);
            f[12..14].copy_from_slice(&if r.chance(800) { [8, 0] } else { [8, 6] });
            if r.chance(700) {
                f[14] = 0x45;
                let tl = (len - 14) as u16;
                f[16..18].copy_from_slice(&tl.to_be_bytes());
                f[20] = 0;
                f[21] = 0;
                f[23] = [1u8, 6, 17][r.below(3) as usize];
                f[30..34].copy_from_slice(&ip(1).0);
                f[24] = 0;
                f[25] = 0;
                let c = vibe_net::wire::checksum(&f[14..34]);
                f[24..26].copy_from_slice(&c.to_be_bytes());
            }
        }
        n.inject(0, f);
        if k % 256 == 0 {
            n.pump();
            n.hosts[0].link.out.clear();
            n.hosts[1].link.out.clear();
        }
    }
    let i = n.s(0).info();
    assert!(i.sockets < 100, "sockets {}", i.sockets);
    assert!(
        i.buffer_bytes <= 3 * 128 * 1024,
        "buffers {}",
        i.buffer_bytes
    );
}

#[test]
fn mutated_frames_never_panic() {
    let (mut n, socks) = victim(2);
    let seeds = seeds();
    let mut r = Rng(777);
    for k in 0..200_000u32 {
        let mut f = seeds[r.below(seeds.len() as u64) as usize].clone();
        let flips = 1 + r.below(4);
        for _ in 0..flips {
            if f.is_empty() {
                break;
            }
            match r.below(4) {
                0 => {
                    let i = r.below(f.len() as u64) as usize;
                    f[i] ^= 1 << r.below(8);
                }
                1 => {
                    let i = r.below(f.len() as u64) as usize;
                    f[i] = r.next() as u8;
                }
                2 => f.truncate(r.below(f.len() as u64 + 1) as usize),
                _ => {
                    let extra = r.below(64) as usize;
                    f.extend((0..extra).map(|_| r.next() as u8));
                }
            }
        }
        // Fix checksums half of the time so mutations reach the deeper layers.
        if r.chance(500) && f.len() >= 34 && f[12..14] == [8, 0] {
            let ihl = ((f[14] & 0xf) as usize * 4).max(20);
            if f.len() >= 14 + ihl {
                f[24] = 0;
                f[25] = 0;
                let c = vibe_net::wire::checksum(&f[14..14 + ihl]);
                f[24..26].copy_from_slice(&c.to_be_bytes());
            }
        }
        n.inject(0, f);
        if k % 128 == 0 {
            n.now += MS;
            n.pump();
            n.hosts[0].link.out.clear();
            n.hosts[1].link.out.clear();
        }
    }
    // Still sane: info works for every socket, memory bounded.
    for s in socks {
        let _ = n.s(0).socket_info(s);
    }
    let i = n.s(0).info();
    assert!(i.sockets < 200, "sockets {}", i.sockets);
    assert!(
        i.buffer_bytes <= 8 * 128 * 1024,
        "buffers {}",
        i.buffer_bytes
    );
    // Time passes: everything half-open is reclaimed.
    n.filter = Some(Box::new(|_, _, _| true));
    n.run_for(400 * S);
    assert!(
        n.s(0).info().sockets <= 6,
        "sockets {}",
        n.s(0).info().sockets
    );
}

#[test]
fn hostile_tcp_options_and_sequence_numbers() {
    let mut n = Net::new(1, 3);
    let l = n.s(0).socket(Kind::Tcp).unwrap();
    n.s(0).bind(l, sa(1, 80)).unwrap();
    n.s(0).listen(l, 8).unwrap();
    let mut r = Rng(5);
    for k in 0..20_000u32 {
        let flags = (r.next() as u8) & 0x3f;
        let seq = r.next() as u32;
        let ack = r.next() as u32;
        let port = 1024 + (k % 50) as u16;
        let mut f = tcp_frame(
            mac(2),
            mac(1),
            sa(2, port),
            sa(1, 80),
            seq,
            ack,
            flags,
            &[0u8; 8],
        );
        // Random option bytes in place of the MSS option.
        if flags & wtcp::SYN != 0 {
            let o = eth::HEADER_LEN + ipv4::HEADER_LEN + 20;
            for b in &mut f[o..o + 4] {
                *b = r.next() as u8;
            }
            let o = eth::HEADER_LEN + ipv4::HEADER_LEN;
            f[o + 16] = 0;
            f[o + 17] = 0;
            let len = f.len() - o;
            let c = vibe_net::wire::fold(vibe_net::wire::sum(
                vibe_net::wire::pseudo_sum(ip(2), ip(1), 6, len),
                &f[o..],
            ));
            f[o + 16..o + 18].copy_from_slice(&c.to_be_bytes());
        }
        n.inject(0, f);
        if k % 64 == 0 {
            n.now += 10 * MS;
            n.pump();
            n.hosts[0].link.out.clear();
        }
    }
    assert!(n.s(0).socket_count() <= 1 + 64);
    n.run_for(300 * S);
    assert_eq!(n.s(0).socket_count(), 1);
}
