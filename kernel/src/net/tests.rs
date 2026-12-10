//! Network self-tests: the device, socket objects and their signals, loopback TCP/UDP through
//! the kernel's stack, cleanup of dropped sockets.

use alloc::vec;
use alloc::vec::Vec;
use core::time::Duration;

use vibe_abi::signals;
use vibe_net::{Error as NErr, Ipv4Addr, Kind, SocketAddr};

use super::{Socket, get, with};
use crate::object::KernelObject;
use crate::object::signal::{self, WaitOutcome};
use crate::time::Instant;
use crate::{kprint, ktest, sched};

fn lo(port: u16) -> SocketAddr {
    SocketAddr::v4(Ipv4Addr::LOCALHOST, port)
}

fn sock(kind: Kind) -> alloc::sync::Arc<Socket> {
    with(|st, _| {
        let id = st.socket(kind).expect("socket");
        Socket::new(id, kind, st.readiness(id))
    })
    .expect("network initialised")
}

fn wait_for(s: &Socket, mask: u32, ms: u64) -> bool {
    let d = Instant::now() + Duration::from_millis(ms);
    signal::wait(&[(s.signals().unwrap(), mask)], Some(d), || false) == WaitOutcome::Satisfied
}

fn open_count() -> usize {
    with(|st, _| st.socket_count()).unwrap()
}

/// Waits for the network thread to finish closes.
fn settle(baseline: usize) -> bool {
    for _ in 0..200 {
        if open_count() <= baseline {
            return true;
        }
        sched::sleep(Duration::from_millis(5));
    }
    false
}

ktest!(
    fn net_device() {
        let n = get().expect("net initialised");
        match n.device() {
            Some(d) => {
                let m = d.mac();
                assert!(m[0] & 1 == 0 && m != [0; 6], "bad MAC");
                assert_eq!(d.mtu(), 1500);
                kprint!(
                    "  (eth0 link {})\n",
                    if d.link_up() { "up" } else { "down" }
                );
            }
            None => kprint!("  (no network device: skipped)\n"),
        }
    }
);

ktest!(
    fn net_udp_signals_and_loopback() {
        let base = open_count();
        let a = sock(Kind::Udp);
        let b = sock(Kind::Udp);
        // Datagram sockets are always writable, not readable while empty.
        let sb = b.signals().unwrap().get();
        assert!(sb & signals::WRITABLE != 0 && sb & signals::READABLE == 0);
        with(|st, _| st.bind(b.id(), lo(4242))).unwrap().unwrap();
        with(|st, now| st.send_to(a.id(), b"hello", lo(4242), now))
            .unwrap()
            .unwrap();
        assert!(
            wait_for(&b, signals::READABLE, 1000),
            "READABLE not asserted"
        );
        let mut buf = [0u8; 16];
        let (n, m) = with(|st, _| st.recv_from(b.id(), &mut buf))
            .unwrap()
            .unwrap();
        assert_eq!(&buf[..n], b"hello");
        assert_eq!(m.from.ip, vibe_net::IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(b.signals().unwrap().get() & signals::READABLE, 0);
        drop(a);
        drop(b);
        assert!(settle(base), "dropped sockets not closed");
    }
);

ktest!(
    fn net_loopback_tcp() {
        let base = open_count();
        let l = sock(Kind::Tcp);
        with(|st, _| {
            st.bind(l.id(), lo(4243))?;
            st.listen(l.id(), 4)
        })
        .unwrap()
        .unwrap();
        let c = sock(Kind::Tcp);
        with(|st, now| st.connect(c.id(), lo(4243), now))
            .unwrap()
            .unwrap();
        assert!(wait_for(&l, signals::READABLE, 1000), "nothing to accept");
        assert!(
            wait_for(&c, signals::WRITABLE, 1000),
            "connect did not complete"
        );
        let s = with(|st, _| {
            let (id, peer) = st.accept(l.id()).unwrap();
            assert_eq!(peer.ip, vibe_net::IpAddr::V4(Ipv4Addr::LOCALHOST));
            Socket::new(id, Kind::Tcp, st.readiness(id))
        })
        .unwrap();
        // 1 MiB through the stack, both ways interleaved with the reader's progress.
        let data: Vec<u8> = (0..1u32 << 20).map(|i| (i * 7 + (i >> 9)) as u8).collect();
        let mut sent = 0;
        let mut got = Vec::new();
        let mut buf = vec![0u8; 32 * 1024];
        let t0 = Instant::now();
        while got.len() < data.len() {
            with(|st, now| {
                while sent < data.len() {
                    match st.send(c.id(), &data[sent..], now) {
                        Ok(n) => sent += n,
                        Err(NErr::WouldBlock) => break,
                        Err(e) => panic!("send {:?}", e),
                    }
                }
            });
            if !wait_for(&s, signals::READABLE, 1000) {
                panic!("stalled at {} bytes", got.len());
            }
            loop {
                match with(|st, _| st.recv(s.id(), &mut buf)).unwrap() {
                    Ok(0) => panic!("early EOF"),
                    Ok(n) => got.extend_from_slice(&buf[..n]),
                    Err(NErr::WouldBlock) => break,
                    Err(e) => panic!("recv {:?}", e),
                }
            }
        }
        assert!(got == data, "corrupted loopback stream");
        let us = t0.elapsed().as_micros().max(1);
        kprint!("  (1 MiB over loopback TCP in {} us)\n", us);
        // Close: FIN reaches the other side as end of stream.
        drop(c);
        assert!(
            wait_for(&s, signals::PEER_CLOSED, 2000),
            "no FIN after close"
        );
        assert_eq!(with(|st, _| st.recv(s.id(), &mut buf)).unwrap(), Ok(0));
        drop(s);
        drop(l);
        // Only the active closer's TIME-WAIT remains (no buffers: it holds no data); it
        // expires on its own (covered by the host tests and the userspace leak checks).
        assert!(settle(base + 1), "sockets leaked");
        assert_eq!(with(|st, _| st.buffer_bytes()).unwrap(), 0);
    }
);

ktest!(
    fn net_close_does_not_wait_for_the_network_thread() {
        // Holding the stack lock keeps the network thread from doing anything, as a busy or
        // descheduled CPU would: the next step must apply closes queued meanwhile, or a
        // connect/close loop over loopback (which never needs that thread) piles them up
        // until the buffer budget runs out.
        let net = get().expect("net initialised");
        let mut g = net.inner.lock();
        let base = net.step(&mut g, |st, _| (st.socket_count(), st.buffer_bytes()));
        let objs = net.step(&mut g, |st, now| {
            let mk = |st: &mut vibe_net::Stack| {
                let id = st.socket(Kind::Tcp).expect("socket");
                Socket::new(id, Kind::Tcp, st.readiness(id))
            };
            let l = mk(st);
            st.bind(l.id(), lo(4244)).unwrap();
            st.listen(l.id(), 4).unwrap();
            let c = mk(st);
            st.connect(c.id(), lo(4244), now).unwrap();
            (l, c)
        });
        // The handshake ran in that step (loopback); take the accepted end.
        let s = net.step(&mut g, |st, _| {
            let (id, _) = st.accept(objs.0.id()).expect("accept");
            Socket::new(id, Kind::Tcp, st.readiness(id))
        });
        let held = net.step(&mut g, |st, _| st.buffer_bytes());
        assert!(
            held >= base.1 + 4 * 64 * 1024,
            "buffers {} -> {}",
            base.1,
            held
        );
        drop(objs);
        drop(s);
        // One step (any caller's) later: closed at both ends at once, so a simultaneous
        // close, both in TIME-WAIT without buffers.
        net.step(&mut g, |_, _| ());
        let (count, bytes) = net.step(&mut g, |st, _| (st.socket_count(), st.buffer_bytes()));
        drop(g);
        assert_eq!(bytes, base.1, "closed connections still hold buffers");
        assert_eq!(count, base.0 + 2, "listener freed, two TIME-WAITs left");
    }
);

/// Sends `total` bytes from `tx` to `rx` through the stack, checking every byte (made on the
/// fly: no large buffer).
fn pump(tx: &Socket, rx: &Socket, total: usize, salt: u8) {
    let byte = |i: usize| ((i * 7 + (i >> 9)) as u8) ^ salt;
    let (mut sent, mut got) = (0, 0);
    let mut buf = [0u8; 1024];
    while got < total {
        with(|st, now| {
            while sent < total {
                let k = (total - sent).min(buf.len());
                for (j, b) in buf[..k].iter_mut().enumerate() {
                    *b = byte(sent + j);
                }
                match st.send(tx.id(), &buf[..k], now) {
                    Ok(n) => sent += n,
                    Err(NErr::WouldBlock) => break,
                    Err(e) => panic!("send at {}: {:?}", sent, e),
                }
            }
        })
        .unwrap();
        assert!(
            wait_for(rx, signals::READABLE, 2000),
            "stalled at {} of {} bytes",
            got,
            total
        );
        loop {
            match with(|st, _| st.recv(rx.id(), &mut buf)).unwrap() {
                Ok(0) => panic!("early end of stream"),
                Ok(n) => {
                    for (j, &b) in buf[..n].iter().enumerate() {
                        assert_eq!(b, byte(got + j), "byte {} corrupted", got + j);
                    }
                    got += n;
                }
                Err(NErr::WouldBlock) => break,
                Err(e) => panic!("recv at {}: {:?}", got, e),
            }
        }
    }
}

ktest!(
    fn net_works_without_large_free_blocks() {
        use crate::mm::frame;
        let base = open_count();
        let free0 = crate::test::settled_free_bytes();
        // Datagram contents first: they need blocks larger than a page.
        let big = vec![0xa5u8; 16384 - 28];
        let huge = vec![0u8; 60 << 10];
        // Every other free page held: no free block of two pages anywhere.
        let held = frame::fragment(1);
        assert!(
            frame::fragmentation().1 < Some(1),
            "a block of two pages is still free"
        );
        // A loopback TCP connection is set up and carries data both ways.
        let l = sock(Kind::Tcp);
        with(|st, _| {
            st.bind(l.id(), lo(4245))?;
            st.listen(l.id(), 4)
        })
        .unwrap()
        .unwrap();
        let c = sock(Kind::Tcp);
        with(|st, now| st.connect(c.id(), lo(4245), now))
            .unwrap()
            .unwrap();
        assert!(wait_for(&l, signals::READABLE, 2000), "nothing to accept");
        assert!(
            wait_for(&c, signals::WRITABLE, 2000),
            "connect did not complete"
        );
        let s = with(|st, _| {
            let (id, _) = st.accept(l.id()).expect("accept");
            Socket::new(id, Kind::Tcp, st.readiness(id))
        })
        .unwrap();
        pump(&c, &s, 300 << 10, 0);
        pump(&s, &c, 300 << 10, 0x3c);
        // Datagrams: one within a page goes through; the largest loopback carries needs a
        // block of four pages: sent, or refused with NoMemory; over the MTU: TooBig.
        let u = sock(Kind::Udp);
        let v = sock(Kind::Udp);
        with(|st, _| st.bind(v.id(), lo(4246))).unwrap().unwrap();
        let small = [0x5au8; 4000];
        with(|st, now| st.send_to(u.id(), &small, lo(4246), now))
            .unwrap()
            .unwrap();
        assert!(wait_for(&v, signals::READABLE, 1000), "datagram lost");
        let (d, _) = with(|st, _| st.recv_datagram(v.id())).unwrap().unwrap();
        assert!(d[..] == small[..], "datagram corrupted");
        drop(d);
        match with(|st, now| st.send_to(u.id(), &big, lo(4246), now)).unwrap() {
            Ok(_) => {
                // Delivery needs another such block: it arrives or is dropped (counted).
                if wait_for(&v, signals::READABLE, 200) {
                    let (d, _) = with(|st, _| st.recv_datagram(v.id())).unwrap().unwrap();
                    assert!(d == big, "large datagram corrupted");
                }
                kprint!("  (16 KiB datagram sent while fragmented)\n");
            }
            Err(NErr::NoMemory) => kprint!("  (16 KiB datagram: no memory, refused)\n"),
            Err(e) => panic!("16 KiB datagram: {:?}", e),
        }
        assert_eq!(
            with(|st, now| st.send_to(u.id(), &huge, lo(4246), now)).unwrap(),
            Err(NErr::TooBig)
        );
        drop(held);
        drop((u, v, l, big, huge));
        drop(c);
        assert!(
            wait_for(&s, signals::PEER_CLOSED, 2000),
            "no FIN after close"
        );
        drop(s);
        // The active closer's TIME-WAIT remains (no buffers).
        assert!(settle(base + 1), "sockets leaked");
        assert_eq!(with(|st, _| st.buffer_bytes()).unwrap(), 0);
        crate::test::expect_free_back(free0, 64 << 10, "network under fragmentation");
    }
);

ktest!(
    fn net_socket_object_type() {
        let s = sock(Kind::Ping);
        assert_eq!(s.obj_type(), vibe_abi::obj::SOCKET);
        let info = with(|st, _| st.socket_info(s.id())).unwrap().unwrap();
        assert_eq!(info.kind, Some(Kind::Ping));
    }
);

ktest!(
    fn net_hotplug_register_unregister() {
        use crate::drivers::net::{self as drv_net, NetDevice};
        struct FakeNic;
        impl NetDevice for FakeNic {
            fn name(&self) -> &str {
                "fake0"
            }
            fn mac(&self) -> [u8; 6] {
                [0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0xee]
            }
            fn link_up(&self) -> bool {
                true
            }
            fn mtu(&self) -> usize {
                1500
            }
            fn receive(&self, _budget: usize, _f: &mut dyn FnMut(&[u8])) -> usize {
                0
            }
            fn tx_slot(&self) -> Option<(*mut u8, usize)> {
                None
            }
            fn tx_commit(&self, _len: usize) {}
            fn tx_flush(&self) {}
            fn rx_dropped(&self) -> u64 {
                0
            }
        }
        static FAKE: FakeNic = FakeNic;

        let n = get().expect("net initialised");
        if n.disabled() {
            kprint!("  (net=off: skipped)\n");
            return;
        }
        let before = n.iface_snapshots().len();
        if before >= vibe_net::MAX_IFACES {
            kprint!("  (interface table full: skipped)\n");
            return;
        }
        let gen0 = n.generation();
        drv_net::register(&FAKE);
        let mut attached = false;
        for _ in 0..200 {
            let snaps = n.iface_snapshots();
            if snaps.iter().any(|s| s.name() == "fake0") {
                attached = true;
                break;
            }
            sched::sleep(Duration::from_millis(5));
        }
        assert!(attached, "hot-plugged fake0 did not appear in iface_snapshots");
        assert!(
            n.generation() != gen0,
            "hot-plug did not bump net watch generation"
        );

        let gen1 = n.generation();
        drv_net::unregister(&FAKE);
        let mut removed = false;
        for _ in 0..200 {
            let snaps = n.iface_snapshots();
            if !snaps.iter().any(|s| s.name() == "fake0") && snaps.len() == before {
                removed = true;
                break;
            }
            sched::sleep(Duration::from_millis(5));
        }
        assert!(removed, "unregistered fake0 was not removed from stack");
        assert!(
            n.generation() != gen1,
            "unregister did not bump net watch generation"
        );
    }
);
