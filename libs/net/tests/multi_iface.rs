//! Multi-interface host tests for `vibe-net` (W-04):
//! - Two interfaces on different subnets (isolated ARP, isolated DHCP, ping each, TCP over each).
//! - Default route preference by metric (lower wins, tie -> lowest IfaceId) and failover on link down.
//! - Interface add/remove at runtime (`MAX_IFACES` cap, open sockets bound to removed IP get
//!   `NetDown` + `hangup`, routes removed, other interfaces and loopback keep working).
//! - Weak host model: packets for interface A's IP arriving on interface B are accepted.
//! - Per-interface `IfaceInfo`, counters, `routes()`, source address selection, and earliest
//!   unified `next_deadline()`.

mod common;

use common::*;
use vibe_net::dhcp::{self, kind};
use vibe_net::wire::{arp, eth, icmp, ipv4, udp};
use vibe_net::*;

fn make_stack(seed_n: u64) -> Stack {
    Stack::new(Config::default(), &seed(seed_n), 0)
}

fn ip_a(host: u8) -> Ipv4Addr {
    Ipv4Addr::new(10, 1, 0, host)
}

fn ip_b(host: u8) -> Ipv4Addr {
    Ipv4Addr::new(10, 2, 0, host)
}

fn mac_tag(tag: u8, n: u8) -> MacAddr {
    MacAddr([0x02, tag, 0, 0, 0, n])
}

/// Pumps one multi-homed stack (`dut`) connected on segment A (`id_a`) to `peer_a` and on
/// segment B (`id_b`) to `peer_b`, exchanging frames between each segment in isolation.
struct DualNet {
    now: u64,
    dut: Stack,
    id_a: IfaceId,
    id_b: IfaceId,
    link_a: VLink,
    link_b: VLink,
    peer_a: Stack,
    peer_a_link: VLink,
    peer_b: Stack,
    peer_b_link: VLink,
    /// Frames sent by `dut` on each segment (for wire assertions).
    wire_a: Vec<Vec<u8>>,
    wire_b: Vec<Vec<u8>>,
}

impl DualNet {
    fn new(seed_base: u64) -> Self {
        let mut dut = make_stack(seed_base);
        let id_a = dut.add_iface(mac_tag(0x0a, 1), 1500).unwrap();
        let id_b = dut.add_iface(mac_tag(0x0b, 1), 1500).unwrap();
        dut.configure_static_on(id_a, Some((ip_a(10), 24)), Some(ip_a(1)), &[ip_a(53)])
            .unwrap();
        dut.configure_static_on(id_b, Some((ip_b(10), 24)), Some(ip_b(1)), &[ip_b(53)])
            .unwrap();

        let mut peer_a = Stack::new(
            Config {
                mac: Some(mac_tag(0x0a, 2)),
                ..Config::default()
            },
            &seed(seed_base + 1),
            0,
        );
        peer_a
            .configure_static(Some((ip_a(20), 24)), Some(ip_a(1)), &[])
            .unwrap();

        let mut peer_b = Stack::new(
            Config {
                mac: Some(mac_tag(0x0b, 2)),
                ..Config::default()
            },
            &seed(seed_base + 2),
            0,
        );
        peer_b
            .configure_static(Some((ip_b(20), 24)), Some(ip_b(1)), &[])
            .unwrap();

        Self {
            now: 100 * S,
            dut,
            id_a,
            id_b,
            link_a: VLink::new(),
            link_b: VLink::new(),
            peer_a,
            peer_a_link: VLink::new(),
            peer_b,
            peer_b_link: VLink::new(),
            wire_a: Vec::new(),
            wire_b: Vec::new(),
        }
    }

    fn pump(&mut self) -> bool {
        let now = self.now;
        self.dut.process_all(
            &mut [
                (self.id_a, &mut self.link_a as &mut dyn Link),
                (self.id_b, &mut self.link_b as &mut dyn Link),
            ],
            now,
        );
        self.peer_a.process(&mut self.peer_a_link, now);
        self.peer_b.process(&mut self.peer_b_link, now);

        let mut delivered = false;
        for f in self.link_a.out.drain(..) {
            self.wire_a.push(f.clone());
            self.peer_a.ingest(&f, now);
            delivered = true;
        }
        for f in self.link_b.out.drain(..) {
            self.wire_b.push(f.clone());
            self.peer_b.ingest(&f, now);
            delivered = true;
        }
        for f in self.peer_a_link.out.drain(..) {
            self.dut.ingest_on(self.id_a, &f, now);
            delivered = true;
        }
        for f in self.peer_b_link.out.drain(..) {
            self.dut.ingest_on(self.id_b, &f, now);
            delivered = true;
        }
        delivered
    }

    fn run_until(&mut self, max_ns: u64, mut cond: impl FnMut(&mut Self) -> bool) -> bool {
        let limit = self.now + max_ns;
        for _ in 0..10_000 {
            let delivered = self.pump();
            if cond(self) {
                return true;
            }
            if delivered {
                self.now = (self.now + MS).min(limit);
                continue;
            }
            let next = [
                self.dut.next_deadline(),
                self.peer_a.next_deadline(),
                self.peer_b.next_deadline(),
            ]
            .into_iter()
            .flatten()
            .min();
            match next {
                Some(t) if t <= limit => {
                    self.now = self.now.max(t);
                }
                _ => {
                    if self.now >= limit {
                        return false;
                    }
                    self.now = limit;
                }
            }
        }
        false
    }
}

fn ping_req(seq: u16, payload: &[u8]) -> Vec<u8> {
    let mut pkt = vec![8u8, 0, 0, 0, 0, 0, (seq >> 8) as u8, (seq & 0xff) as u8];
    pkt.extend_from_slice(payload);
    pkt
}

#[test]
fn two_subnets_arp_isolated_ping_and_tcp_each() {
    let mut dn = DualNet::new(100);

    // Ping peer A (10.1.0.20) and peer B (10.2.0.20) simultaneously from one stack.
    let pa = dn.dut.socket(Kind::Ping).unwrap();
    let pb = dn.dut.socket(Kind::Ping).unwrap();
    let now = dn.now;
    dn.dut
        .send_to(pa, &ping_req(1, b"netA"), SocketAddr::v4(ip_a(20), 0), now)
        .unwrap();
    dn.dut
        .send_to(pb, &ping_req(2, b"netB"), SocketAddr::v4(ip_b(20), 0), now)
        .unwrap();

    let mut got_a = None;
    let mut got_b = None;
    let mut buf = [0u8; 64];
    assert!(dn.run_until(5 * S, |dn| {
        if got_a.is_none()
            && let Ok((n, m)) = dn.dut.recv_from(pa, &mut buf)
        {
            got_a = Some((buf[..n].to_vec(), m.from.ip));
        }
        if got_b.is_none()
            && let Ok((n, m)) = dn.dut.recv_from(pb, &mut buf)
        {
            got_b = Some((buf[..n].to_vec(), m.from.ip));
        }
        got_a.is_some() && got_b.is_some()
    }));
    assert_eq!(got_a.as_ref().unwrap().1, IpAddr::V4(ip_a(20)));
    assert_eq!(&got_a.as_ref().unwrap().0[8..], b"netA");
    assert_eq!(got_b.as_ref().unwrap().1, IpAddr::V4(ip_b(20)));
    assert_eq!(&got_b.as_ref().unwrap().0[8..], b"netB");

    // Verify ARP isolation: segment A only saw ARP for 10.1.0.20 with iface A's MAC/IP;
    // segment B only saw ARP for 10.2.0.20 with iface B's MAC/IP.
    let arp_targets = |wire: &[Vec<u8>]| -> Vec<(MacAddr, Ipv4Addr, Ipv4Addr)> {
        wire.iter()
            .filter_map(|f| {
                let e = eth::parse(f)?;
                if e.ethertype != eth::TYPE_ARP {
                    return None;
                }
                let p = arp::parse(e.payload)?;
                (p.op == arp::OP_REQUEST).then_some((p.sha, p.spa, p.tpa))
            })
            .collect()
    };
    let reqs_a = arp_targets(&dn.wire_a);
    let reqs_b = arp_targets(&dn.wire_b);
    assert_eq!(reqs_a, vec![(mac_tag(0x0a, 1), ip_a(10), ip_a(20))]);
    assert_eq!(reqs_b, vec![(mac_tag(0x0b, 1), ip_b(10), ip_b(20))]);

    // Establish simultaneous TCP connections over both interfaces and verify source IP selection.
    let la = dn.peer_a.socket(Kind::Tcp).unwrap();
    dn.peer_a
        .bind(la, SocketAddr::v4(Ipv4Addr::UNSPECIFIED, 8001))
        .unwrap();
    dn.peer_a.listen(la, 4).unwrap();

    let lb = dn.peer_b.socket(Kind::Tcp).unwrap();
    dn.peer_b
        .bind(lb, SocketAddr::v4(Ipv4Addr::UNSPECIFIED, 8002))
        .unwrap();
    dn.peer_b.listen(lb, 4).unwrap();

    let ca = dn.dut.socket(Kind::Tcp).unwrap();
    let cb = dn.dut.socket(Kind::Tcp).unwrap();
    let now = dn.now;
    dn.dut
        .connect(ca, SocketAddr::v4(ip_a(20), 8001), now)
        .unwrap();
    dn.dut
        .connect(cb, SocketAddr::v4(ip_b(20), 8002), now)
        .unwrap();

    let mut sa_peer = None;
    let mut sb_peer = None;
    assert!(dn.run_until(5 * S, |dn| {
        if sa_peer.is_none()
            && let Ok((s, peer)) = dn.peer_a.accept(la)
        {
            assert_eq!(peer.ip, IpAddr::V4(ip_a(10)), "src IP from iface A");
            sa_peer = Some(s);
        }
        if sb_peer.is_none()
            && let Ok((s, peer)) = dn.peer_b.accept(lb)
        {
            assert_eq!(peer.ip, IpAddr::V4(ip_b(10)), "src IP from iface B");
            sb_peer = Some(s);
        }
        sa_peer.is_some()
            && sb_peer.is_some()
            && dn.dut.connect_status(ca).is_ok()
            && dn.dut.connect_status(cb).is_ok()
    }));

    // Exchange bidirectional TCP data on both interfaces concurrently.
    let now = dn.now;
    dn.dut.send(ca, b"hello-over-A", now).unwrap();
    dn.dut.send(cb, b"hello-over-B", now).unwrap();
    let mut rx_a = Vec::new();
    let mut rx_b = Vec::new();
    let mut tmp = [0u8; 64];
    assert!(dn.run_until(5 * S, |dn| {
        if let Ok(n) = dn.peer_a.recv(sa_peer.unwrap(), &mut tmp) {
            rx_a.extend_from_slice(&tmp[..n]);
        }
        if let Ok(n) = dn.peer_b.recv(sb_peer.unwrap(), &mut tmp) {
            rx_b.extend_from_slice(&tmp[..n]);
        }
        rx_a == b"hello-over-A" && rx_b == b"hello-over-B"
    }));

    // Check per-interface info & counters.
    let mut infos = Vec::new();
    dn.dut.ifaces(&mut infos);
    assert_eq!(infos.len(), 2);
    assert_eq!(infos[0].id, dn.id_a);
    assert_eq!(infos[0].mac, mac_tag(0x0a, 1));
    assert_eq!(infos[0].addr, Some((ip_a(10), 24)));
    assert_eq!(infos[0].gateway, Some(ip_a(1)));
    assert_eq!(infos[0].dns[0], Some(ip_a(53)));
    assert!(infos[0].counters.tx_frames > 0 && infos[0].counters.rx_frames > 0);
    assert_eq!(infos[1].id, dn.id_b);
    assert_eq!(infos[1].mac, mac_tag(0x0b, 1));
    assert_eq!(infos[1].addr, Some((ip_b(10), 24)));
    assert!(infos[1].counters.tx_frames > 0 && infos[1].counters.rx_frames > 0);
    assert_eq!(dn.dut.check_consistency(), Ok(()));
}

#[test]
fn dhcp_isolated_per_interface() {
    let mut st = make_stack(200);
    let id_a = st.add_iface(mac_tag(0x1a, 1), 1500).unwrap();
    let id_b = st.add_iface(mac_tag(0x1b, 1), 1500).unwrap();
    let mut link_a = VLink::new();
    let mut link_b = VLink::new();

    let mut now = 10 * S;
    st.start_dhcp_on(id_a, now).unwrap();
    // Stagger B by 1 s so next_deadline() tracks the earliest across both interfaces.
    assert_eq!(st.next_deadline(), Some(now));
    st.start_dhcp_on(id_b, now + S).unwrap();
    assert_eq!(st.next_deadline(), Some(now));

    let extract_dhcp = |frames: &mut Vec<Vec<u8>>| -> Vec<(u8, Vec<u8>)> {
        let mut out = Vec::new();
        for f in frames.drain(..) {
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
    };
    let make_reply = |req: &[u8],
                      k: u8,
                      offered: Ipv4Addr,
                      server: Ipv4Addr,
                      dns: Ipv4Addr,
                      srv_mac: MacAddr|
     -> Vec<u8> {
        let msg = dhcp::server_reply(
            req,
            k,
            offered,
            server,
            Ipv4Addr::new(255, 255, 255, 0),
            server,
            dns,
            3600,
        )
        .unwrap();
        let mut f = vec![0u8; eth::HEADER_LEN + ipv4::HEADER_LEN + udp::HEADER_LEN];
        f.extend_from_slice(&msg);
        let o = eth::HEADER_LEN + ipv4::HEADER_LEN;
        udp::emit(&mut f[o..], server, Ipv4Addr::BROADCAST, 67, 68, msg.len());
        ipv4::emit(
            &mut f[eth::HEADER_LEN..],
            server,
            Ipv4Addr::BROADCAST,
            ipv4::PROTO_UDP,
            64,
            1,
            udp::HEADER_LEN + msg.len(),
        );
        eth::emit(&mut f, MacAddr::BROADCAST, srv_mac, eth::TYPE_IPV4);
        f
    };

    for _ in 0..20 {
        st.process_all(
            &mut [
                (id_a, &mut link_a as &mut dyn Link),
                (id_b, &mut link_b as &mut dyn Link),
            ],
            now,
        );
        // Server A only answers frames that went out link_a (and injects replies on id_a).
        for (k, m) in extract_dhcp(&mut link_a.out) {
            let reply_k = match k {
                kind::DISCOVER => kind::OFFER,
                kind::REQUEST => kind::ACK,
                _ => continue,
            };
            let f = make_reply(
                &m,
                reply_k,
                Ipv4Addr::new(192, 168, 10, 42),
                Ipv4Addr::new(192, 168, 10, 1),
                Ipv4Addr::new(192, 168, 10, 53),
                mac_tag(0xaa, 1),
            );
            // Cross-inject a copy onto id_b too: id_b must ignore it (wrong xid/mac)
            // and never adopt A's address.
            st.ingest_on(id_b, &f, now);
            st.ingest_on(id_a, &f, now);
        }
        // Server B only answers frames that went out link_b (and injects replies on id_b).
        for (k, m) in extract_dhcp(&mut link_b.out) {
            let reply_k = match k {
                kind::DISCOVER => kind::OFFER,
                kind::REQUEST => kind::ACK,
                _ => continue,
            };
            let f = make_reply(
                &m,
                reply_k,
                Ipv4Addr::new(172, 16, 42, 2),
                Ipv4Addr::new(172, 16, 42, 1),
                Ipv4Addr::new(172, 16, 42, 1),
                mac_tag(0xbb, 1),
            );
            st.ingest_on(id_a, &f, now);
            st.ingest_on(id_b, &f, now);
        }
        if st.iface_addr(id_a).is_some() && st.iface_addr(id_b).is_some() {
            break;
        }
        if let Some(d) = st.next_deadline() {
            now = now.max(d);
        } else {
            now += 100 * MS;
        }
    }

    let ia = st.iface_info(id_a).unwrap();
    let ib = st.iface_info(id_b).unwrap();
    assert_eq!(ia.addr, Some((Ipv4Addr::new(192, 168, 10, 42), 24)));
    assert_eq!(ia.gateway, Some(Ipv4Addr::new(192, 168, 10, 1)));
    assert_eq!(ia.dns[0], Some(Ipv4Addr::new(192, 168, 10, 53)));
    assert_eq!(ia.dhcp, Some(dhcp::State::Bound));

    assert_eq!(ib.addr, Some((Ipv4Addr::new(172, 16, 42, 2), 24)));
    assert_eq!(ib.gateway, Some(Ipv4Addr::new(172, 16, 42, 1)));
    assert_eq!(ib.dns[0], Some(Ipv4Addr::new(172, 16, 42, 1)));
    assert_eq!(ib.dhcp, Some(dhcp::State::Bound));

    // Once both interfaces are bound, next_deadline() is the earliest T1 (half of 3600 s).
    let expected_earliest_t1 = ia
        .lease
        .unwrap()
        .t1_at
        .min(ib.lease.unwrap().t1_at);
    assert_eq!(st.next_deadline(), Some(expected_earliest_t1));
}

#[test]
fn default_route_metric_tiebreak_and_failover() {
    let mut st = make_stack(300);
    let id_a = st.add_iface(mac_tag(0x2a, 1), 1500).unwrap();
    let id_b = st.add_iface(mac_tag(0x2b, 1), 1500).unwrap();
    st.configure_static_on(id_a, Some((ip_a(10), 24)), Some(ip_a(1)), &[])
        .unwrap();
    st.configure_static_on(id_b, Some((ip_b(10), 24)), Some(ip_b(1)), &[])
        .unwrap();

    // Equal metrics: lowest IfaceId (id_a) wins.
    let mut routes = Vec::new();
    st.routes(&mut routes);
    let defaults: Vec<IfaceId> = routes
        .iter()
        .filter(|r| r.prefix == 0)
        .map(|r| r.iface)
        .collect();
    assert_eq!(defaults, vec![id_a, id_b]);

    // Give id_b a lower metric (50 < 100): id_b must now win default routing.
    st.set_metric(id_b, 50).unwrap();
    let mut link_a = VLink::new();
    let mut link_b = VLink::new();
    let u = st.socket(Kind::Udp).unwrap();
    let remote = SocketAddr::v4(Ipv4Addr::new(8, 8, 8, 8), 53);
    let mut now = 10 * S;
    st.send_to(u, b"dns1", remote, now).unwrap();
    st.process_all(
        &mut [
            (id_a, &mut link_a as &mut dyn Link),
            (id_b, &mut link_b as &mut dyn Link),
        ],
        now,
    );
    assert!(link_a.out.is_empty(), "id_a must not be used when id_b has lower metric");
    assert_eq!(link_b.out.len(), 1, "id_b must ARP for its gateway 10.2.0.1");
    let e = eth::parse(&link_b.out[0]).unwrap();
    let p = arp::parse(e.payload).unwrap();
    assert_eq!(p.spa, ip_b(10));
    assert_eq!(p.tpa, ip_b(1));
    link_b.out.clear();

    // Bring preferred link id_b down -> default route must fail over immediately to id_a.
    now += S;
    st.set_link_on(id_b, false, now).unwrap();
    st.send_to(u, b"dns2", remote, now).unwrap();
    st.process_all(
        &mut [
            (id_a, &mut link_a as &mut dyn Link),
            (id_b, &mut link_b as &mut dyn Link),
        ],
        now,
    );
    assert!(link_b.out.is_empty(), "down id_b must not transmit");
    assert_eq!(link_a.out.len(), 1, "failover must ARP on id_a for 10.1.0.1");
    let e = eth::parse(&link_a.out[0]).unwrap();
    let p = arp::parse(e.payload).unwrap();
    assert_eq!(p.spa, ip_a(10));
    assert_eq!(p.tpa, ip_a(1));

    // Answer ARP for gateway A and verify the UDP packet leaves on id_a with id_a's source IP.
    let mut arp_rep = vec![0u8; 60];
    eth::emit(&mut arp_rep, mac_tag(0x2a, 1), mac_tag(0x2a, 254), eth::TYPE_ARP);
    wire::arp::emit(
        &mut arp_rep[eth::HEADER_LEN..],
        &wire::arp::Packet {
            op: arp::OP_REPLY,
            sha: mac_tag(0x2a, 254),
            spa: ip_a(1),
            tha: mac_tag(0x2a, 1),
            tpa: ip_a(10),
        },
    );
    link_a.out.clear();
    st.ingest_on(id_a, &arp_rep, now);
    st.process_all(
        &mut [
            (id_a, &mut link_a as &mut dyn Link),
            (id_b, &mut link_b as &mut dyn Link),
        ],
        now,
    );
    let sent_udp = link_a.out.iter().find_map(|f| {
        let e = eth::parse(f)?;
        if e.ethertype != eth::TYPE_IPV4 {
            return None;
        }
        let (h, p) = ipv4::parse(e.payload).ok()?;
        let u = udp::parse(p, h.src, h.dst)?;
        (u.payload == b"dns2").then_some((h.src, h.dst))
    });
    assert_eq!(sent_udp, Some((ip_a(10), Ipv4Addr::new(8, 8, 8, 8))));
}

#[test]
fn remove_iface_fails_bound_sockets_drops_routes_keeps_other_and_loopback() {
    let mut dn = DualNet::new(400);

    // 1. Open TCP connection on iface A and another on iface B.
    let la = dn.peer_a.socket(Kind::Tcp).unwrap();
    dn.peer_a
        .bind(la, SocketAddr::v4(Ipv4Addr::UNSPECIFIED, 9001))
        .unwrap();
    dn.peer_a.listen(la, 4).unwrap();

    let lb = dn.peer_b.socket(Kind::Tcp).unwrap();
    dn.peer_b
        .bind(lb, SocketAddr::v4(Ipv4Addr::UNSPECIFIED, 9002))
        .unwrap();
    dn.peer_b.listen(lb, 4).unwrap();

    let ca = dn.dut.socket(Kind::Tcp).unwrap();
    let cb = dn.dut.socket(Kind::Tcp).unwrap();
    let now = dn.now;
    dn.dut
        .connect(ca, SocketAddr::v4(ip_a(20), 9001), now)
        .unwrap();
    dn.dut
        .connect(cb, SocketAddr::v4(ip_b(20), 9002), now)
        .unwrap();

    let mut sb_peer = None;
    assert!(dn.run_until(5 * S, |dn| {
        let _ = dn.peer_a.accept(la);
        if sb_peer.is_none()
            && let Ok((s, _)) = dn.peer_b.accept(lb)
        {
            sb_peer = Some(s);
        }
        sb_peer.is_some()
            && dn.dut.connect_status(ca).is_ok()
            && dn.dut.connect_status(cb).is_ok()
    }));

    // 2. Also bind a UDP socket and a TCP listener specifically to iface A's IP.
    let ua = dn.dut.socket(Kind::Udp).unwrap();
    dn.dut.bind(ua, SocketAddr::v4(ip_a(10), 5000)).unwrap();
    let lst_a = dn.dut.socket(Kind::Tcp).unwrap();
    dn.dut.bind(lst_a, SocketAddr::v4(ip_a(10), 5001)).unwrap();
    dn.dut.listen(lst_a, 4).unwrap();

    // 3. Remove iface A.
    dn.dut.remove_iface(dn.id_a).unwrap();
    assert!(dn.dut.iface_info(dn.id_a).is_none());
    assert_eq!(dn.dut.remove_iface(dn.id_a), Err(Error::Invalid));

    // Bound TCP connection on A gets NetDown + hangup (PEER_CLOSED-style).
    let r_ca = dn.dut.readiness(ca);
    assert!(r_ca.hangup && r_ca.readable && r_ca.writable);
    let mut buf = [0u8; 16];
    assert_eq!(dn.dut.recv(ca, &mut buf), Err(Error::NetDown));

    // Bound UDP socket on A gets NetDown + hangup, and cannot send anymore.
    let r_ua = dn.dut.readiness(ua);
    assert!(r_ua.hangup && r_ua.readable);
    assert_eq!(dn.dut.recv_from(ua, &mut buf).unwrap_err(), Error::NetDown);
    assert_eq!(
        dn.dut
            .send_to(ua, b"x", SocketAddr::v4(ip_b(20), 5000), dn.now),
        Err(Error::NetDown)
    );

    // Bound TCP listener on A's specific IP gets NetDown + hangup.
    let r_lst = dn.dut.readiness(lst_a);
    assert!(r_lst.hangup && r_lst.readable);
    assert_eq!(dn.dut.accept(lst_a), Err(Error::NetDown));

    // Routes for iface A are gone; only iface B remains.
    let mut routes = Vec::new();
    dn.dut.routes(&mut routes);
    assert!(routes.iter().all(|r| r.iface == dn.id_b));

    // Existing TCP connection on iface B continues working seamlessly.
    let now = dn.now;
    dn.dut.send(cb, b"still-alive", now).unwrap();
    let mut got_b = Vec::new();
    assert!(dn.run_until(5 * S, |dn| {
        if let Ok(n) = dn.peer_b.recv(sb_peer.unwrap(), &mut buf) {
            got_b.extend_from_slice(&buf[..n]);
        }
        got_b == b"still-alive"
    }));

    // Loopback still works after removing iface A.
    let lo_rx = dn.dut.socket(Kind::Udp).unwrap();
    let lo_tx = dn.dut.socket(Kind::Udp).unwrap();
    dn.dut
        .bind(lo_rx, SocketAddr::v4(Ipv4Addr::LOCALHOST, 6000))
        .unwrap();
    let now = dn.now;
    dn.dut
        .send_to(lo_tx, b"loopback!", SocketAddr::v4(Ipv4Addr::LOCALHOST, 6000), now)
        .unwrap();
    dn.dut.process_on(dn.id_b, &mut dn.link_b, now);
    let (n, meta) = dn.dut.recv_from(lo_rx, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"loopback!");
    assert_eq!(meta.from.ip, IpAddr::V4(Ipv4Addr::LOCALHOST));

    // Removing frees the slot so a new interface can be added, up to MAX_IFACES.
    let id_reused = dn.dut.add_iface(mac_tag(0x3c, 1), 1500).unwrap();
    assert_eq!(id_reused, dn.id_a);
    let _id2 = dn.dut.add_iface(mac_tag(0x3c, 2), 1500).unwrap();
    let _id3 = dn.dut.add_iface(mac_tag(0x3c, 3), 1500).unwrap();
    assert_eq!(
        dn.dut.add_iface(mac_tag(0x3c, 4), 1500),
        Err(Error::NoBuffers)
    );
    assert_eq!(dn.dut.add_iface(MacAddr::BROADCAST, 1500), Err(Error::Invalid));
    assert_eq!(dn.dut.add_iface(mac_tag(0x3c, 5), 1600), Err(Error::Invalid));
    assert_eq!(dn.dut.check_consistency(), Ok(()));
}

#[test]
fn weak_host_model_accepts_packet_for_iface_a_arriving_on_iface_b() {
    let mut dn = DualNet::new(500);

    // UDP socket bound to iface A's address (10.1.0.10:7777).
    let u = dn.dut.socket(Kind::Udp).unwrap();
    dn.dut.bind(u, SocketAddr::v4(ip_a(10), 7777)).unwrap();

    // Craft a UDP/IPv4 frame addressed to iface A's IP (10.1.0.10) with iface B's MAC,
    // arriving on interface B from peer B (10.2.0.20).
    let payload = b"weak-host-udp";
    let mut f = vec![0u8; eth::HEADER_LEN + ipv4::HEADER_LEN + udp::HEADER_LEN + payload.len()];
    let o = eth::HEADER_LEN + ipv4::HEADER_LEN;
    f[o + udp::HEADER_LEN..].copy_from_slice(payload);
    udp::emit(&mut f[o..], ip_b(20), ip_a(10), 4444, 7777, payload.len());
    ipv4::emit(
        &mut f[eth::HEADER_LEN..],
        ip_b(20),
        ip_a(10),
        ipv4::PROTO_UDP,
        64,
        1,
        udp::HEADER_LEN + payload.len(),
    );
    eth::emit(&mut f, mac_tag(0x0b, 1), mac_tag(0x0b, 2), eth::TYPE_IPV4);

    let now = dn.now;
    dn.dut.ingest_on(dn.id_b, &f, now);
    let mut buf = [0u8; 64];
    let (n, meta) = dn.dut.recv_from(u, &mut buf).unwrap();
    assert_eq!(&buf[..n], payload);
    assert_eq!(meta.from, SocketAddr::v4(ip_b(20), 4444));

    // Also test ICMP Echo Request to iface A's IP arriving on iface B: reply goes out iface B
    // (because peer 10.2.0.20 is on B's subnet) with src IP = 10.1.0.10.
    let mut req = ping_req(9, b"echoAB");
    icmp::fix_checksum(&mut req);
    let mut ef = vec![0u8; eth::HEADER_LEN + ipv4::HEADER_LEN + req.len()];
    ef[o..].copy_from_slice(&req);
    ipv4::emit(
        &mut ef[eth::HEADER_LEN..],
        ip_b(20),
        ip_a(10),
        ipv4::PROTO_ICMP,
        64,
        1,
        req.len(),
    );
    eth::emit(&mut ef, mac_tag(0x0b, 1), mac_tag(0x0b, 2), eth::TYPE_IPV4);

    dn.dut.ingest_on(dn.id_b, &ef, now);
    let mut got_reply = false;
    assert!(dn.run_until(2 * S, |dn| {
        if dn.wire_b.iter().any(|fr| {
            let Some(e) = eth::parse(fr) else { return false };
            if e.ethertype != eth::TYPE_IPV4 {
                return false;
            }
            let Ok((h, p)) = ipv4::parse(e.payload) else {
                return false;
            };
            h.proto == ipv4::PROTO_ICMP
                && h.src == ip_a(10)
                && h.dst == ip_b(20)
                && icmp::parse(p).is_some_and(|m| m.ty == icmp::ECHO_REPLY)
        }) {
            got_reply = true;
        }
        got_reply
    }));
    assert!(
        !dn.wire_a.iter().any(|fr| {
            eth::parse(fr)
                .filter(|e| e.ethertype == eth::TYPE_IPV4)
                .and_then(|e| ipv4::parse(e.payload).ok())
                .is_some_and(|(h, _)| h.dst == ip_b(20))
        }),
        "reply to 10.2.0.20 must leave via iface B, not iface A"
    );
}

#[test]
fn per_ip_ports_tcp_and_udp_with_wildcard_conflict() {
    let mut dn = DualNet::new(60);

    // 1. Two TCP listeners can bind the exact same port on two different interface IPs.
    let la = dn.dut.socket(Kind::Tcp).unwrap();
    let lb = dn.dut.socket(Kind::Tcp).unwrap();
    dn.dut.bind(la, SocketAddr::v4(ip_a(10), 8080)).unwrap();
    dn.dut.listen(la, 4).unwrap();
    dn.dut.bind(lb, SocketAddr::v4(ip_b(10), 8080)).unwrap();
    dn.dut.listen(lb, 4).unwrap();

    // Duplicate on the same IP fails; wildcard 0.0.0.0:8080 conflicts with any specific bind.
    let dup = dn.dut.socket(Kind::Tcp).unwrap();
    assert_eq!(
        dn.dut.bind(dup, SocketAddr::v4(ip_a(10), 8080)),
        Err(Error::AddrInUse)
    );
    assert_eq!(
        dn.dut.bind(dup, SocketAddr::v4(Ipv4Addr::UNSPECIFIED, 8080)),
        Err(Error::AddrInUse)
    );

    // Wildcard first, then specific on either IP fails.
    let wild = dn.dut.socket(Kind::Tcp).unwrap();
    dn.dut
        .bind(wild, SocketAddr::v4(Ipv4Addr::UNSPECIFIED, 8081))
        .unwrap();
    dn.dut.listen(wild, 4).unwrap();
    assert_eq!(
        dn.dut.bind(dup, SocketAddr::v4(ip_a(10), 8081)),
        Err(Error::AddrInUse)
    );
    assert_eq!(
        dn.dut.bind(dup, SocketAddr::v4(ip_b(10), 8081)),
        Err(Error::AddrInUse)
    );

    // Peer A connects to 10.1.0.10:8080 -> lands on `la`; Peer B connects to 10.2.0.10:8080 -> `lb`.
    let ca = dn.peer_a.socket(Kind::Tcp).unwrap();
    let cb = dn.peer_b.socket(Kind::Tcp).unwrap();
    let now = dn.now;
    dn.peer_a
        .connect(ca, SocketAddr::v4(ip_a(10), 8080), now)
        .unwrap();
    dn.peer_b
        .connect(cb, SocketAddr::v4(ip_b(10), 8080), now)
        .unwrap();
    assert!(dn.run_until(3 * S, |dn| {
        dn.dut.readiness(la).readable && dn.dut.readiness(lb).readable
    }));
    let (sa, peer_from_a) = dn.dut.accept(la).unwrap();
    let (sb, peer_from_b) = dn.dut.accept(lb).unwrap();
    assert_eq!(peer_from_a.ip, vibe_net::IpAddr::V4(ip_a(20)));
    assert_eq!(peer_from_b.ip, vibe_net::IpAddr::V4(ip_b(20)));

    // 2. Two UDP sockets can bind the exact same port on two interface IPs; wildcard conflicts.
    let ua = dn.dut.socket(Kind::Udp).unwrap();
    let ub = dn.dut.socket(Kind::Udp).unwrap();
    let uc = dn.dut.socket(Kind::Udp).unwrap();
    dn.dut.bind(ua, SocketAddr::v4(ip_a(10), 5353)).unwrap();
    dn.dut.bind(ub, SocketAddr::v4(ip_b(10), 5353)).unwrap();
    assert_eq!(
        dn.dut.bind(uc, SocketAddr::v4(Ipv4Addr::UNSPECIFIED, 5353)),
        Err(Error::AddrInUse)
    );
    assert_eq!(
        dn.dut.bind(uc, SocketAddr::v4(ip_a(10), 5353)),
        Err(Error::AddrInUse)
    );

    // Wildcard UDP first, then specific fails.
    dn.dut
        .bind(uc, SocketAddr::v4(Ipv4Addr::UNSPECIFIED, 5354))
        .unwrap();
    let ud = dn.dut.socket(Kind::Udp).unwrap();
    assert_eq!(
        dn.dut.bind(ud, SocketAddr::v4(ip_b(10), 5354)),
        Err(Error::AddrInUse)
    );

    // Deliver datagrams independently to each bound IP on port 5353.
    let pa = dn.peer_a.socket(Kind::Udp).unwrap();
    let pb = dn.peer_b.socket(Kind::Udp).unwrap();
    let now = dn.now;
    dn.peer_a
        .send_to(pa, b"to-iface-a", SocketAddr::v4(ip_a(10), 5353), now)
        .unwrap();
    dn.peer_b
        .send_to(pb, b"to-iface-b", SocketAddr::v4(ip_b(10), 5353), now)
        .unwrap();
    assert!(dn.run_until(2 * S, |dn| {
        dn.dut.readiness(ua).readable && dn.dut.readiness(ub).readable
    }));
    let mut buf = [0u8; 32];
    let (na, ma) = dn.dut.recv_from(ua, &mut buf).unwrap();
    assert_eq!(&buf[..na], b"to-iface-a");
    assert_eq!(ma.from.ip, vibe_net::IpAddr::V4(ip_a(20)));
    let (nb, mb) = dn.dut.recv_from(ub, &mut buf).unwrap();
    assert_eq!(&buf[..nb], b"to-iface-b");
    assert_eq!(mb.from.ip, vibe_net::IpAddr::V4(ip_b(20)));

    // 3. Binding 0.0.0.0:port then connecting migrates tcp_ports cleanly (check_consistency).
    let cli = dn.dut.socket(Kind::Tcp).unwrap();
    dn.dut
        .bind(cli, SocketAddr::v4(Ipv4Addr::UNSPECIFIED, 44444))
        .unwrap();
    let srv_a = dn.peer_a.socket(Kind::Tcp).unwrap();
    dn.peer_a
        .bind(srv_a, SocketAddr::v4(ip_a(20), 9999))
        .unwrap();
    dn.peer_a.listen(srv_a, 2).unwrap();
    let now = dn.now;
    dn.dut
        .connect(cli, SocketAddr::v4(ip_a(20), 9999), now)
        .unwrap();
    assert!(dn.run_until(3 * S, |dn| {
        dn.dut.connect_status(cli).is_ok()
    }));
    dn.dut.check_consistency().unwrap();

    for s in [la, lb, sa, sb, dup, wild, ua, ub, uc, ud, cli] {
        dn.dut.close(s, dn.now);
    }
    dn.dut.check_consistency().unwrap();
}
