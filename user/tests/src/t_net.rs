//! Network: sockets over loopback (threads, processes), datagrams, waiting together with
//! other handles, cleanup (connection churn, killed processes), hostile syscall arguments;
//! then, when `cargo xtask test` started its host servers (`nettest=` on the command line),
//! the real path through virtio-net and QEMU user networking: DHCP result, ping, TCP/UDP
//! echo, HTTP (small, 8 MiB, chunked, redirects, timeout, reset), DNS. Without a NIC or
//! without the servers those tests print `skipped` and pass.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use vibe_http::http::{self, Error as HErr, Options, Request};
use vibe_http::url::Url;
use vibe_rt::abi::{SockAddr, err, net as nabi, signals, sys as nr};
use vibe_rt::channel::Channel;
use vibe_rt::handle::{wait_item, wait_many};
use vibe_rt::net::{
    self, HttpConnector, HttpNetError, Ipv4Addr, PingSocket, Resolver, Shutdown, SocketAddr,
    TcpListener, TcpStream, UdpSocket,
};
use vibe_rt::sysinfo::{self, Timer};
use vibe_rt::time::{Duration, Instant};
use vibe_rt::{AsHandle, Error, println, process, sys, thread};

use crate::{Test, check, check_eq, raw};

pub static TESTS: &[Test] = &[
    Test {
        name: "net::loopback_tcp_threads",
        f: loopback_tcp_threads,
    },
    Test {
        name: "net::loopback_tcp_processes",
        f: loopback_tcp_processes,
    },
    Test {
        name: "net::loopback_udp",
        f: loopback_udp,
    },
    Test {
        name: "net::wait_many_with_other_handles",
        f: wait_many_mixed,
    },
    Test {
        name: "net::connection_churn_no_leak",
        f: churn_no_leak,
    },
    Test {
        name: "net::connection_churn_on_busy_cpus",
        f: churn_busy_cpus,
    },
    Test {
        name: "net::killed_process_frees_sockets",
        f: killed_process,
    },
    Test {
        name: "net::hostile_arguments",
        f: hostile,
    },
    Test {
        name: "net::interface_dhcp",
        f: interface_dhcp,
    },
    Test {
        name: "net::ping_gateway",
        f: ping_gateway,
    },
    Test {
        name: "net::host_tcp_udp_echo",
        f: host_echo,
    },
    Test {
        name: "net::http_small_chunked_redirects",
        f: http_basic,
    },
    Test {
        name: "net::http_large_download",
        f: http_large,
    },
    Test {
        name: "net::http_timeout_and_reset",
        f: http_errors,
    },
    Test {
        name: "net::dns",
        f: dns_lookups,
    },
    Test {
        name: "net::fetch_churn_and_idle",
        f: fetch_churn,
    },
    Test {
        name: "soak::net",
        f: soak,
    },
    Test {
        name: "net::config_capability",
        f: config_capability,
    },
    Test {
        name: "net::watch_and_configure",
        f: watch_and_configure,
    },
    Test {
        name: "net::conf_file",
        f: conf_file,
    },
    Test {
        name: "net::multi_iface",
        f: multi_iface,
    },
];

const LO: Ipv4Addr = Ipv4Addr::LOCALHOST;
const HOST: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);

/// Ports of the xtask servers: (http, tcp echo, udp echo, dns).
fn servers() -> Option<(u16, u16, u16, u16)> {
    let c = sysinfo::cmdline().ok()?;
    let v = c
        .split_whitespace()
        .find_map(|t| t.strip_prefix("nettest="))?;
    let p: Vec<u16> = v.split(',').filter_map(|x| x.parse().ok()).collect();
    (p.len() == 4).then(|| (p[0], p[1], p[2], p[3]))
}

/// The xtask servers, if this run has them and a NIC; prints why not otherwise.
fn external() -> Option<(u16, u16, u16, u16)> {
    let i = net::interface().ok()?;
    if !i.present || i.addr.is_none() {
        println!("  skipped: no configured network interface");
        return None;
    }
    let s = servers();
    if s.is_none() {
        println!("  skipped: no test servers (nettest= not on the command line)");
    }
    s
}

fn pattern(n: usize, seed: u32) -> Vec<u8> {
    let mut x = seed | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect()
}

/// Ids of the sockets the stack holds now (every process, orphans included).
fn socket_ids() -> Vec<u32> {
    net::sockets().unwrap().iter().map(|s| s.id).collect()
}

/// Prints every socket the stack holds (the evidence when a check fails).
fn dump_sockets(why: &str) {
    let all = net::sockets().unwrap_or_default();
    println!("  {}: {} sockets in the stack", why, all.len());
    for s in &all {
        let kind = match s.kind {
            nabi::KIND_STREAM => net::tcp_state_name(s.state),
            nabi::KIND_DGRAM => "UDP",
            _ => "PING",
        };
        let addr = |a: &SockAddr| {
            SocketAddr::from_abi(a).map_or(String::from("-"), |x| alloc::format!("{x}"))
        };
        println!(
            "    #{:08x} {} {} -> {} pid {}{}{} bufs {} rx {} tx {} age {} ms timer {} ms",
            s.id,
            kind,
            addr(&s.local),
            addr(&s.peer),
            s.pid,
            if s.flags & nabi::SOCK_ORPHAN != 0 {
                " orphan"
            } else {
                ""
            },
            if s.flags & nabi::SOCK_UNACCEPTED != 0 {
                " unaccepted"
            } else {
                ""
            },
            s.buffer_bytes,
            s.recv_queued,
            s.send_queued,
            s.age_ns / 1_000_000,
            s.timer_ns / 1_000_000,
        );
    }
}

/// No socket holds buffers once nothing transfers data (every connection has finished or
/// is in a state that needs none). Dumps every socket otherwise.
fn check_buffers_free(what: &str) {
    let b = net::interface().unwrap().raw.buffer_bytes;
    if b != 0 {
        dump_sockets(what);
        crate::fail(
            file!(),
            line!(),
            format_args!("{what}: {b} bytes of socket buffers still allocated"),
        );
    }
}

/// Waits (up to `ms`) until every socket created since `before` was taken is gone — or,
/// with `time_wait_ok`, at least in TIME-WAIT without buffers (it expires on its own timer).
/// On timeout dumps every socket and fails: whatever is left, with its state, owner, buffers
/// and age, is the evidence.
fn settle_new(before: &[u32], ms: u64, time_wait_ok: bool, what: &str) {
    let t0 = Instant::now();
    loop {
        let all = net::sockets().unwrap();
        let left: Vec<&vibe_rt::abi::NetSocket> = all
            .iter()
            .filter(|s| !before.contains(&s.id))
            .filter(|s| !(time_wait_ok && s.state == nabi::TCP_TIME_WAIT && s.buffer_bytes == 0))
            .collect();
        if left.is_empty() {
            return;
        }
        if t0.elapsed() > Duration::from_millis(ms) {
            dump_sockets(what);
            crate::fail(
                file!(),
                line!(),
                format_args!(
                    "{}: {} sockets created during the test still there after {} ms (first #{:08x})",
                    what,
                    left.len(),
                    ms,
                    left[0].id
                ),
            );
        }
        vibe_rt::time::sleep(Duration::from_millis(20));
    }
}

fn loopback_tcp_threads() {
    let l = TcpListener::bind(SocketAddr::v4(LO, 0)).unwrap();
    let addr = l.local_addr().unwrap();
    check!(addr.port >= 49152, "ephemeral port {}", addr.port);
    let server = thread::spawn(move || {
        let (mut s, peer) = l.accept().unwrap();
        check_eq!(peer.ip, net::IpAddr::V4(LO));
        let mut buf = vec![0u8; 8192];
        let mut total = 0;
        loop {
            let n = s.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            s.write_all(&buf[..n]).unwrap();
            total += n;
        }
        total
    });
    let mut c = TcpStream::connect(addr).unwrap();
    check_eq!(c.peer_addr().unwrap(), addr);
    let data = pattern(256 * 1024, 7);
    // Write and read concurrently (the echo would deadlock on full buffers otherwise).
    let mut w =
        TcpStream::from_handle(c.as_handle().duplicate(vibe_rt::abi::rights::SAME).unwrap());
    let d2 = data.clone();
    let writer = thread::spawn(move || {
        w.write_all(&d2).unwrap();
        w.shutdown(Shutdown::Write).unwrap();
    });
    let mut got = Vec::new();
    let mut buf = vec![0u8; 16384];
    loop {
        let n = c.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        got.extend_from_slice(&buf[..n]);
    }
    writer.unwrap().join().unwrap();
    check!(got == data, "echoed stream differs ({} bytes)", got.len());
    check_eq!(server.unwrap().join().unwrap(), data.len());
    let i = c.info().unwrap();
    check_eq!(i.kind, nabi::KIND_STREAM);
}

/// `child:netecho PORT`: connects to 127.0.0.1:PORT and echoes until EOF.
pub fn echo_child(args: &[&str]) -> i32 {
    let Some(port) = args.first().and_then(|p| p.parse().ok()) else {
        return 2;
    };
    let mut s = match TcpStream::connect(SocketAddr::v4(LO, port)) {
        Ok(s) => s,
        Err(_) => return 3,
    };
    let mut buf = vec![0u8; 4096];
    loop {
        match s.read(&mut buf) {
            Ok(0) => return 0,
            Ok(n) => {
                if s.write_all(&buf[..n]).is_err() {
                    return 4;
                }
            }
            Err(_) => return 5,
        }
    }
}

fn loopback_tcp_processes() {
    let l = TcpListener::bind(SocketAddr::v4(LO, 0)).unwrap();
    let port = l.local_addr().unwrap().port;
    let mut kids = Vec::new();
    let ps = alloc::format!("{port}");
    for _ in 0..3 {
        kids.push(crate::child("netecho", &[&ps], Vec::new(), None));
    }
    let mut conns = Vec::new();
    for _ in 0..3 {
        let (s, _) = l
            .accept_deadline(Some(Instant::after(Duration::from_secs(10))))
            .unwrap();
        conns.push(s);
    }
    for (k, s) in conns.iter_mut().enumerate() {
        let msg = pattern(10_000 + k * 1000, k as u32 + 1);
        s.write_all(&msg).unwrap();
        let mut got = vec![0u8; msg.len()];
        let mut off = 0;
        s.set_read_timeout(Some(Duration::from_secs(10)));
        while off < got.len() {
            let n = s.read(&mut got[off..]).unwrap();
            check!(n > 0, "early EOF");
            off += n;
        }
        check!(got == msg);
        s.shutdown(Shutdown::Write).unwrap();
    }
    for k in kids {
        check_eq!(k.wait().unwrap(), 0);
    }
}

fn loopback_udp() {
    let a = UdpSocket::bind(SocketAddr::v4(LO, 0)).unwrap();
    let mut b = UdpSocket::bind(SocketAddr::v4(LO, 0)).unwrap();
    let (aa, ba) = (a.local_addr().unwrap(), b.local_addr().unwrap());
    a.send_to(b"one", ba).unwrap();
    a.send_to(&[7u8; 1000], ba).unwrap();
    let mut buf = [0u8; 2048];
    b.set_read_timeout(Some(Duration::from_secs(5)));
    let (n, from) = b.recv_from(&mut buf).unwrap();
    check!(n == 3 && &buf[..3] == b"one" && from == aa);
    // Truncation: the rest of the datagram is dropped, the full length is reported.
    let mut info = vibe_rt::abi::DatagramInfo::default();
    let n = sys::socket_recvfrom(b.raw(), &mut buf[..10], &mut info, u64::MAX).unwrap();
    check!(n == 10 && info.len == 1000 && info.flags & nabi::DGRAM_TRUNCATED != 0);
    // Non-blocking empty read.
    check_eq!(
        b.recv_deadline(&mut buf, 0).unwrap_err(),
        Error::SHOULD_WAIT
    );
    // Connected: only the peer is heard.
    let c = UdpSocket::bind(SocketAddr::v4(LO, 0)).unwrap();
    b.connect(aa).unwrap();
    c.send_to(b"stranger", ba).unwrap();
    a.send_to(b"friend", ba).unwrap();
    let n = b.recv(&mut buf).unwrap();
    check_eq!(&buf[..n], b"friend");
    // Too big for a datagram over loopback (16 KiB MTU, no fragmentation).
    check_eq!(
        a.send_to(&vec![0u8; 20000], ba).unwrap_err(),
        Error::TOO_BIG
    );
    // Port unreachable on a connected socket.
    let d = UdpSocket::bind(SocketAddr::v4(LO, 0)).unwrap();
    let gone = UdpSocket::bind(SocketAddr::v4(LO, 0)).unwrap();
    let gone_addr = gone.local_addr().unwrap();
    drop(gone);
    vibe_rt::time::sleep(Duration::from_millis(20));
    d.connect(gone_addr).unwrap();
    d.send(b"x").unwrap();
    let r = d.recv_deadline(&mut buf, Instant::after(Duration::from_secs(2)).as_nanos());
    check_eq!(r.unwrap_err(), Error::CONN_REFUSED);
    // Port in use.
    check_eq!(UdpSocket::bind(ba).unwrap_err(), Error::ADDR_IN_USE);
}

fn wait_many_mixed() {
    let l = TcpListener::bind(SocketAddr::v4(LO, 0)).unwrap();
    let addr = l.local_addr().unwrap();
    let timer = Timer::create().unwrap();
    let (ch, ch2) = Channel::create().unwrap();
    // Nothing ready: the timer wins.
    timer
        .set(Some(Instant::after(Duration::from_millis(30))))
        .unwrap();
    let mut items = [
        wait_item(&l, signals::READABLE),
        wait_item(&timer, signals::SIGNALED),
        wait_item(&ch, signals::READABLE),
    ];
    check_eq!(wait_many(&mut items, None).unwrap(), 1);
    check!(
        items[1].observed & signals::SIGNALED != 0 && items[0].observed & signals::READABLE == 0
    );
    // A connection makes the listener readable.
    let c = TcpStream::connect(addr).unwrap();
    timer.set(None).unwrap();
    let mut items = [
        wait_item(&l, signals::READABLE),
        wait_item(&timer, signals::SIGNALED),
        wait_item(&ch, signals::READABLE),
    ];
    check_eq!(
        wait_many(&mut items, Some(Instant::after(Duration::from_secs(5)))).unwrap(),
        1
    );
    check!(items[0].observed & signals::READABLE != 0);
    let (mut s, _) = l.accept().unwrap();
    // The connected socket is writable, not readable; data makes it readable.
    let mut it = [wait_item(&s, signals::READABLE | signals::WRITABLE)];
    wait_many(&mut it, None).unwrap();
    check!(it[0].observed & signals::WRITABLE != 0 && it[0].observed & signals::READABLE == 0);
    let mut c = c;
    c.write_all(b"ping").unwrap();
    let mut it = [
        wait_item(&s, signals::READABLE),
        wait_item(&ch, signals::READABLE),
    ];
    check_eq!(
        wait_many(&mut it, Some(Instant::after(Duration::from_secs(5)))).unwrap(),
        1
    );
    let mut b = [0u8; 8];
    check_eq!(s.read(&mut b).unwrap(), 4);
    // Closing the peer: PEER_CLOSED and end of stream.
    drop(c);
    let mut it = [wait_item(&s, signals::PEER_CLOSED)];
    check!(wait_many(&mut it, Some(Instant::after(Duration::from_secs(5)))).is_ok());
    check_eq!(s.read(&mut b).unwrap(), 0);
    // Closing a waited socket handle from another thread cancels the wait.
    let u = UdpSocket::bind(SocketAddr::v4(LO, 0)).unwrap();
    let raw_h = u.raw();
    let t = thread::spawn(move || {
        vibe_rt::time::sleep(Duration::from_millis(50));
        let _ = sys::handle_close(raw_h);
    });
    let mut buf = [0u8; 4];
    let r = u.recv(&mut buf);
    t.unwrap().join().unwrap();
    check_eq!(r.unwrap_err(), Error::CANCELED);
    core::mem::forget(u); // its handle is already closed
    drop(ch2);
}

/// `n` connections to `l` in a row: connect, accept, 100 bytes, close.
fn churn(l: &TcpListener, n: usize) {
    let addr = l.local_addr().unwrap();
    for k in 0..n {
        let mut c = TcpStream::connect(addr).unwrap();
        let (mut s, _) = l.accept().unwrap();
        c.write_all(&[k as u8; 100]).unwrap();
        let mut b = [0u8; 128];
        let mut got = 0;
        while got < 100 {
            got += s.read(&mut b).unwrap();
        }
        // Alternate who closes first (TIME-WAIT on either side).
        if k % 2 == 0 {
            drop(c);
            drop(s);
        } else {
            drop(s);
            drop(c);
        }
    }
}

fn churn_no_leak() {
    // Warm up allocations (slabs, handle tables) before the baseline.
    let l = TcpListener::bind(SocketAddr::v4(LO, 0)).unwrap();
    let round = |n: usize| churn(&l, n);
    round(20);
    let before = socket_ids();
    let base = crate::t_soak::baseline();
    let heap0 = crate::meminfo().heap_in_use;
    round(300);
    // TIME-WAIT lasts 2 s.
    settle_new(&before, 3000, false, "connection churn");
    let heap1 = crate::meminfo().heap_in_use;
    println!(
        "  300 connections: kernel heap {} -> {} KiB",
        heap0 / 1024,
        heap1 / 1024
    );
    crate::t_soak::settle(&base, "net churn");
    check!(
        heap1 <= heap0 + 256 * 1024,
        "kernel heap grew {} KiB",
        (heap1 - heap0) / 1024
    );
}

/// Connection churn while the CPUs get busy: the network thread then falls behind by
/// milliseconds (most while the load ramps up, so the spinners start with the churn), and
/// nothing on loopback waits for it. Closes used to wait for that thread: their buffers
/// piled up to the stack's budget within a few hundred connections, and the listener reset
/// connections whose client was already established (`connect` failed with CONN_RESET).
fn churn_busy_cpus() {
    let before = socket_ids();
    let l = TcpListener::bind(SocketAddr::v4(LO, 0)).unwrap();
    let n = alloc::format!("{}", 2 * crate::cpus());
    let k = crate::child("spinners", &[&n], Vec::new(), None);
    // Well past the budget (1/8 of RAM, at most 64 MiB: 256 connections of 2 x 128 KiB).
    churn(&l, 2000);
    k.kill().unwrap();
    let _ = k.wait();
    drop(l);
    settle_new(&before, 3000, true, "connection churn on busy CPUs");
}

fn killed_process() {
    let before = socket_ids();
    let l = TcpListener::bind(SocketAddr::v4(LO, 0)).unwrap();
    let port = alloc::format!("{}", l.local_addr().unwrap().port);
    // The child connects and blocks in recv; we kill it mid-connection.
    let k = crate::child("netecho", &[&port], Vec::new(), None);
    let (mut s, _) = l
        .accept_deadline(Some(Instant::after(Duration::from_secs(10))))
        .unwrap();
    s.write_all(b"x").unwrap();
    let mut b = [0u8; 4];
    s.set_read_timeout(Some(Duration::from_secs(5)));
    check_eq!(s.read(&mut b).unwrap(), 1);
    k.kill().unwrap();
    check_eq!(k.wait().unwrap(), vibe_rt::abi::EXIT_KILLED);
    // Its socket was closed: we see end of stream.
    check_eq!(s.read(&mut b).unwrap(), 0);
    drop(s);
    drop(l);
    // What is left is the dead child's TIME-WAIT, if anything (it expires on its own; the
    // churn tests check that).
    settle_new(&before, 500, true, "killed process");
}

fn hostile() {
    let bad: &[u64] = &[
        0,
        8,
        0x1f_ffff,
        0x7000_0000_0000,
        0xffff_0000_0000_0000,
        u64::MAX - 7,
    ];
    let u = UdpSocket::bind(SocketAddr::v4(LO, 0)).unwrap();
    let h = u.raw() as u64;
    let t = TcpListener::bind(SocketAddr::v4(LO, 0)).unwrap();
    let th = t.raw() as u64;
    let (ch, _ch2) = Channel::create().unwrap();
    let chh = ch.raw() as u64;
    let good = SockAddr::v4([127, 0, 0, 1], 9);
    let ga = &good as *const SockAddr as u64;
    let mut buf = [0u8; 64];
    let bp = buf.as_mut_ptr() as u64;
    let me = u.local_addr().unwrap();
    for &p in bad {
        check_eq!(raw(nr::SOCKET_BIND, [h, p, 0, 0, 0, 0]), -err::FAULT);
        check_eq!(raw(nr::SOCKET_CONNECT, [h, p, 0, 0, 0, 0]), -err::FAULT);
        check_eq!(raw(nr::SOCKET_SEND, [h, p, 16, 0, 0, 0]), -err::FAULT);
        check_eq!(raw(nr::SOCKET_SENDTO, [h, p, 4, ga, 0, 0]), -err::FAULT);
        if p != 0 {
            // (0 = "no address"/"no info" for these.)
            check_eq!(raw(nr::SOCKET_SENDTO, [h, bp, 4, p, 0, 0]), -err::FAULT);
            // An address check happens before waiting; a buffer is written only when
            // there is something to deliver, so queue a datagram first.
            u.send_to(b"data", me).unwrap();
            check_eq!(
                raw(nr::SOCKET_RECVFROM, [h, bp, 4, p, 0, u64::MAX]),
                -err::FAULT
            );
            let r = raw(nr::SOCKET_ACCEPT, [th, p, 0, 0, 0, 0]);
            check!(r == -err::FAULT || r == -err::SHOULD_WAIT, "accept: {}", r);
        }
        u.send_to(b"data", me).unwrap();
        check_eq!(
            raw(nr::SOCKET_RECV, [h, p, 16, 0, u64::MAX, 0]),
            -err::FAULT
        );
        check_eq!(raw(nr::SOCKET_INFO, [h, p, 120, 0, 0, 0]), -err::FAULT);
        check_eq!(raw(nr::NET_INFO, [p, 280, 0, 0, 0, 0]), -err::FAULT);
        if p != 0 {
            check_eq!(raw(nr::NET_SOCKETS, [p, 4, 0, 0, 0, 0]), -err::FAULT);
            check_eq!(raw(nr::NET_IFACES, [p, 4, 0, 0, 0, 0]), -err::FAULT);
        }
    }
    // A zero-capacity listing only counts; a huge one is refused before any copy.
    check!(raw(nr::NET_SOCKETS, [0, 0, 0, 0, 0, 0]) >= 2);
    check_eq!(
        raw(nr::NET_SOCKETS, [bp, u64::MAX, 0, 0, 0, 0]),
        -err::FAULT
    );
    check!(raw(nr::NET_IFACES, [0, 0, 0, 0, 0, 0]) >= 0);
    check_eq!(
        raw(nr::NET_IFACES, [bp, u64::MAX, 0, 0, 0, 0]),
        -err::FAULT
    );
    // Huge lengths.
    check_eq!(
        raw(nr::SOCKET_SEND, [h, bp, u64::MAX, 0, 0, 0]),
        -err::FAULT
    );
    check_eq!(raw(nr::SOCKET_RECV, [h, bp, 1 << 47, 0, 0, 0]), -err::FAULT);
    check_eq!(
        raw(nr::SOCKET_SENDTO, [h, bp, 70_000, ga, 0, 0]),
        -err::TOO_BIG
    );
    // Wrong handle kinds and bad handles.
    check_eq!(
        raw(nr::SOCKET_SEND, [chh, bp, 4, 0, 0, 0]),
        -err::WRONG_TYPE
    );
    check_eq!(
        raw(nr::SOCKET_INFO, [chh, bp, 120, 0, 0, 0]),
        -err::WRONG_TYPE
    );
    check_eq!(
        raw(nr::SOCKET_RECV, [0x7fff_1234, bp, 4, 0, 0, 0]),
        -err::BAD_HANDLE
    );
    check_eq!(
        raw(nr::SOCKET_RECV, [u64::MAX, bp, 4, 0, 0, 0]),
        -err::BAD_HANDLE
    );
    check_eq!(
        raw(nr::NET_CONFIGURE, [chh, ga, 168, 0, 0, 0]),
        -err::WRONG_TYPE
    );
    check_eq!(
        raw(nr::NET_CONFIGURE, [0, ga, 168, 0, 0, 0]),
        -err::BAD_HANDLE
    );
    check_eq!(
        raw(nr::NET_CONFIGURE_IFACE, [chh, 0, ga, 168, 0, 0]),
        -err::WRONG_TYPE
    );
    check_eq!(
        raw(nr::NET_CONFIGURE_IFACE, [0, 0, ga, 168, 0, 0]),
        -err::BAD_HANDLE
    );
    // Bad families, kinds, reserved arguments, flags.
    check_eq!(
        raw(nr::SOCKET_CREATE, [6, 1, 0, 0, 0, 0]),
        -err::UNSUPPORTED
    );
    check_eq!(raw(nr::SOCKET_CREATE, [99, 1, 0, 0, 0, 0]), -err::INVALID);
    check_eq!(raw(nr::SOCKET_CREATE, [4, 9, 0, 0, 0, 0]), -err::INVALID);
    check_eq!(raw(nr::SOCKET_CREATE, [4, 1, 5, 0, 0, 0]), -err::INVALID);
    check_eq!(raw(nr::SOCKET_CREATE, [4, 1, 0, 1, 0, 0]), -err::INVALID);
    check_eq!(raw(nr::SOCKET_SEND, [h, bp, 4, 1, 0, 0]), -err::INVALID);
    let v6 = SockAddr {
        family: nabi::FAMILY_IPV6,
        ..SockAddr::default()
    };
    let junk = SockAddr {
        family: 77,
        ..SockAddr::default()
    };
    let u2 = UdpSocket::bind(SocketAddr::v4(LO, 0)).unwrap();
    check_eq!(
        sys::socket_bind(u2.raw(), &v6).unwrap_err(),
        Error::UNSUPPORTED
    );
    check_eq!(
        sys::socket_connect(u2.raw(), &junk, 0).unwrap_err(),
        Error::INVALID
    );
    // State errors.
    let s = sys::socket_create(nabi::FAMILY_IPV4, nabi::KIND_STREAM).unwrap();
    check_eq!(sys::socket_listen(s, 4).unwrap_err(), Error::BAD_STATE); // not bound
    check_eq!(
        sys::socket_sendto(s, b"x", &good, 0).unwrap_err(),
        Error::INVALID
    );
    check_eq!(
        sys::socket_recv(s, &mut buf, 0).unwrap_err(),
        Error::NOT_CONNECTED
    );
    check_eq!(sys::socket_shutdown(s, 9).unwrap_err(), Error::INVALID);
    check_eq!(
        sys::socket_accept(th as u32, &mut SockAddr::default(), 0).unwrap_err(),
        Error::SHOULD_WAIT
    );
    // Nothing listens on port 1 of loopback: refused.
    let refused = SockAddr::v4([127, 0, 0, 1], 1);
    check_eq!(
        sys::socket_connect(s, &refused, u64::MAX).unwrap_err(),
        Error::CONN_REFUSED
    );
    let _ = sys::handle_close(s);
    // Broadcast / multicast / port 0 destinations.
    let s = sys::socket_create(nabi::FAMILY_IPV4, nabi::KIND_STREAM).unwrap();
    check_eq!(
        sys::socket_connect(s, &SockAddr::v4([224, 0, 0, 1], 80), 0).unwrap_err(),
        Error::INVALID
    );
    check_eq!(
        sys::socket_connect(s, &SockAddr::v4([127, 0, 0, 1], 0), 0).unwrap_err(),
        Error::INVALID
    );
    let _ = sys::handle_close(s);
    // A random walk through the network syscalls never hurts the kernel.
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let pool = [h, th, chh, 0, u64::MAX, ga, bp, 4, 1, 2, 3];
    for _ in 0..20_000 {
        let n = nr::NET_FIRST + next() % (nr::NET_LAST - nr::NET_FIRST + 1);
        // (Reconfiguring needs root; a socket/interface listing into our own 64-byte stack
        // buffer would legitimately overwrite our stack frame.)
        if matches!(
            n,
            nr::NET_CONFIGURE | nr::NET_CONFIGURE_IFACE | nr::NET_SOCKETS | nr::NET_IFACES
        ) {
            continue;
        }
        let mut a = [0u64; 6];
        for v in a.iter_mut() {
            *v = match next() % 4 {
                0 => pool[(next() % pool.len() as u64) as usize],
                1 => next() % 70000,
                2 => next(),
                _ => 0,
            };
        }
        // Never block: deadline arguments 0.
        match n {
            nr::SOCKET_CONNECT | nr::SOCKET_ACCEPT => a[2] = 0,
            nr::SOCKET_SEND | nr::SOCKET_RECV => a[4] = 0,
            nr::SOCKET_SENDTO | nr::SOCKET_RECVFROM => a[5] = 0,
            _ => {}
        }
        let r = raw(n, a);
        if (n == nr::SOCKET_CREATE || n == nr::SOCKET_ACCEPT || n == nr::NET_WATCH) && r > 0 {
            let _ = sys::handle_close(r as u32);
        }
    }
    drop(u);
    drop(u2);
    drop(t);
}

fn interface_dhcp() {
    let i = net::interface().unwrap();
    if !i.present {
        println!(
            "  skipped: no network device ({})",
            if i.disabled { "net=off" } else { "absent" }
        );
        return;
    }
    check!(i.link_up);
    check_eq!(i.mtu, 1500);
    // DHCP is asynchronous: give it a moment if the suite started very early.
    let t0 = Instant::now();
    let mut i = i;
    while i.addr.is_none() && t0.elapsed() < Duration::from_secs(5) {
        vibe_rt::time::sleep(Duration::from_millis(20));
        i = net::interface().unwrap();
    }
    check_eq!(i.addr, Some((Ipv4Addr::new(10, 0, 2, 15), 24)));
    check_eq!(i.gateway, Some(HOST));
    check!(i.dns.contains(&Ipv4Addr::new(10, 0, 2, 3)));
    check_eq!(i.dhcp, Some("bound"));
    let ms = i.raw.configured_ns / 1_000_000;
    println!(
        "  {} by DHCP {} ms after boot, lease {} s",
        Ipv4Addr::new(10, 0, 2, 15),
        ms,
        i.lease_secs
    );
}

fn ping_gateway() {
    if external().is_none() {
        return;
    }
    let p = PingSocket::new().unwrap();
    let mut rtts = Vec::new();
    for seq in 1..=5u16 {
        let t = Instant::now();
        p.send_echo(HOST, seq, b"vibeos ping payload").unwrap();
        let r = p
            .recv_echo(Some(Instant::after(Duration::from_secs(2))))
            .unwrap();
        rtts.push(t.elapsed().as_micros());
        check_eq!(r.seq, seq);
        check_eq!(r.from, HOST);
        check_eq!(r.payload, b"vibeos ping payload");
    }
    rtts.sort_unstable();
    println!(
        "  ping 10.0.2.2: rtt min {} us, median {} us",
        rtts[0], rtts[2]
    );
    // Nobody answers on another network: no reply, a timeout.
    let r = p.send_echo(Ipv4Addr::new(10, 0, 2, 77), 9, b"x");
    if r.is_ok() {
        check_eq!(
            p.recv_echo(Some(Instant::after(Duration::from_millis(300))))
                .unwrap_err(),
            Error::TIMED_OUT
        );
    }
}

fn host_echo() {
    let Some((_, tcp, udp, _)) = external() else {
        return;
    };
    let mut s = TcpStream::connect(SocketAddr::v4(HOST, tcp)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10)));
    let data = pattern(300_000, 3);
    let mut w =
        TcpStream::from_handle(s.as_handle().duplicate(vibe_rt::abi::rights::SAME).unwrap());
    let d2 = data.clone();
    let wt = thread::spawn(move || w.write_all(&d2).is_ok());
    let mut got = vec![0u8; data.len()];
    let mut off = 0;
    while off < got.len() {
        let n = s.read(&mut got[off..]).unwrap();
        check!(n > 0);
        off += n;
    }
    check!(wt.unwrap().join().unwrap());
    check!(got == data, "TCP echo through SLIRP differs");
    let u = UdpSocket::bind(SocketAddr::v4(Ipv4Addr::UNSPECIFIED, 0)).unwrap();
    u.connect(SocketAddr::v4(HOST, udp)).unwrap();
    let mut buf = [0u8; 1500];
    for k in 0..20u8 {
        let msg = [k; 1200];
        u.send(&msg).unwrap();
        let n = u
            .recv_deadline(&mut buf, Instant::after(Duration::from_secs(2)).as_nanos())
            .unwrap()
            .0;
        check!(n == 1200 && buf[..n] == msg);
    }
}

fn fetch(url: &str, deadline: Option<Instant>) -> Result<(u16, Vec<u8>), HErr<HttpNetError>> {
    let mut k = HttpConnector::new(deadline);
    let mut r = http::fetch(
        &mut k,
        Request::get(Url::parse(url).unwrap()),
        &Options::default(),
        "vibeos-tests",
        &mut |_| {},
    )?;
    let body = r.read_to_end(1 << 20)?;
    Ok((r.head.status, body))
}

fn big_byte(i: usize) -> u8 {
    ((i as u32).wrapping_mul(2_654_435_761) >> 13) as u8 ^ (i as u8)
}

fn http_basic() {
    let Some((port, ..)) = external() else { return };
    let base = alloc::format!("http://10.0.2.2:{port}");
    let (st, body) = fetch(&alloc::format!("{base}/hello"), None).unwrap();
    check_eq!(st, 200);
    check_eq!(body, b"hello from the host\n");
    let (st, body) = fetch(&alloc::format!("{base}/chunked"), None).unwrap();
    check_eq!(st, 200);
    check_eq!(body.len(), 100_000);
    check!(
        body.iter().enumerate().all(|(i, &b)| b == big_byte(i)),
        "chunked body differs"
    );
    let (st, body) = fetch(&alloc::format!("{base}/redirect/3"), None).unwrap();
    check!(st == 200 && body == b"hello from the host\n");
    check_eq!(
        fetch(&alloc::format!("{base}/loop"), None).unwrap_err(),
        HErr::RedirectLoop
    );
    check_eq!(
        fetch(&alloc::format!("{base}/status/404"), None).unwrap().0,
        404
    );
    // Nothing listens on port 1 of the host: SLIRP refuses.
    let e = fetch("http://10.0.2.2:1/", None).unwrap_err();
    check!(matches!(e, HErr::Io(HttpNetError::Connect(_))), "{:?}", e);
    // POST.
    let mut k = HttpConnector::new(None);
    let mut req = Request::get(Url::parse(&alloc::format!("{base}/echo")).unwrap());
    req.method = String::from("POST");
    req.body = pattern(50_000, 9);
    let mut r = http::fetch(&mut k, req.clone(), &Options::default(), "t", &mut |_| {}).unwrap();
    check!(r.read_to_end(1 << 20).unwrap() == req.body);
}

fn http_large() {
    let Some((port, ..)) = external() else { return };
    let mut k = HttpConnector::new(None);
    let url = Url::parse(&alloc::format!("http://10.0.2.2:{port}/big")).unwrap();
    let t0 = Instant::now();
    let mut r = http::fetch(
        &mut k,
        Request::get(url),
        &Options::default(),
        "t",
        &mut |_| {},
    )
    .unwrap();
    let total = r.content_length().unwrap() as usize;
    check!(total > 8 << 20);
    let mut buf = vec![0u8; 64 * 1024];
    let mut off = 0usize;
    loop {
        let n = r.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        for (j, &b) in buf[..n].iter().enumerate() {
            if b != big_byte(off + j) {
                crate::fail(file!(), line!(), format_args!("byte {} differs", off + j));
            }
        }
        off += n;
    }
    check_eq!(off, total);
    let us = t0.elapsed().as_micros().max(1) as u64;
    println!(
        "  {} bytes from the host in {} ms: {} MB/s",
        total,
        us / 1000,
        total as u64 / us
    );
}

fn http_errors() {
    let Some((port, ..)) = external() else { return };
    let base = alloc::format!("http://10.0.2.2:{port}");
    // The server stalls: an overall deadline turns it into a timeout.
    let t0 = Instant::now();
    let e = fetch(
        &alloc::format!("{base}/slow"),
        Some(Instant::after(Duration::from_millis(700))),
    )
    .unwrap_err();
    check_eq!(e, HErr::Io(HttpNetError::Io(Error::TIMED_OUT)));
    let ms = t0.elapsed().as_millis();
    check!((600..3000).contains(&ms), "timeout after {} ms", ms);
    // The server resets mid-body: an error, never a short success.
    let e = fetch(
        &alloc::format!("{base}/reset"),
        Some(Instant::after(Duration::from_secs(10))),
    )
    .unwrap_err();
    println!("  /reset -> {:?}", e);
    check!(
        matches!(
            e,
            HErr::Truncated | HErr::Io(HttpNetError::Io(Error::CONN_RESET))
        ),
        "{:?}",
        e
    );
}

fn dns_lookups() {
    let Some((.., dns)) = external() else { return };
    let r = Resolver::with_servers(vec![SocketAddr::v4(HOST, dns)]);
    let l = r.lookup("host.test").unwrap();
    check_eq!(l.addrs, vec![HOST]);
    let l = r.lookup("alias.test").unwrap();
    check!(l.addrs == vec![HOST] && l.aliases == vec![String::from("host.test")]);
    // The answer for chain.test stops at a CNAME: a second query resolves it.
    let l = r.lookup("chain.test").unwrap();
    check_eq!(l.addrs, vec![HOST]);
    check_eq!(l.aliases.len(), 2);
    check_eq!(r.lookup("nx.test").unwrap_err(), Error::NOT_FOUND);
    // Numeric and /etc/hosts names never reach the server.
    check_eq!(
        net::resolve("10.1.2.3").unwrap(),
        vec![Ipv4Addr::new(10, 1, 2, 3)]
    );
    check_eq!(net::resolve("localhost").unwrap(), vec![LO]);
    // A server that never answers: retries, then a timeout.
    let mut dead = Resolver::with_servers(vec![SocketAddr::v4(HOST, 9)]);
    dead.timeout = Duration::from_millis(100);
    dead.attempts = 2;
    let t0 = Instant::now();
    let e = dead.lookup("host.test").unwrap_err();
    check!(e == Error::TIMED_OUT || e == Error::CONN_REFUSED, "{:?}", e);
    check!(t0.elapsed() < Duration::from_secs(2));
    check_eq!(r.lookup("bad..name").unwrap_err(), Error::INVALID);
}

fn fetch_churn() {
    // Earlier tests may leave TIME-WAITs (they only expire) and an orphan in FIN-WAIT-2.
    let before = socket_ids();
    let heap0 = crate::meminfo().heap_in_use;
    let ext = servers().filter(|_| net::interface().is_ok_and(|i| i.addr.is_some()));
    let n = 200;
    if let Some((port, ..)) = ext {
        let url = alloc::format!("http://10.0.2.2:{port}/hello");
        let t0 = Instant::now();
        for i in 0..n {
            let (st, body) = match fetch(&url, Some(Instant::after(Duration::from_secs(10)))) {
                Ok(v) => v,
                Err(e) => {
                    let ni = net::interface().unwrap().raw;
                    crate::fail(
                        file!(),
                        line!(),
                        format_args!(
                            "fetch {} of {}: {:?} (sockets {}, tcp {})",
                            i, n, e, ni.sockets, ni.tcp_connections
                        ),
                    );
                }
            };
            check!(st == 200 && body.len() == 20);
        }
        println!(
            "  {} fetches of /hello: {} us each",
            n,
            t0.elapsed().as_micros() / n as u128
        );
    } else {
        println!("  (no host servers: loopback only)");
    }
    // Loopback churn from several threads at once.
    let l = TcpListener::bind(SocketAddr::v4(LO, 0)).unwrap();
    let addr = l.local_addr().unwrap();
    let acceptor = thread::spawn(move || {
        for _ in 0..4 * 50 {
            let (mut s, _) = l.accept().unwrap();
            let mut b = [0u8; 16];
            let _ = s.read(&mut b);
        }
    });
    let mut ts = Vec::new();
    for _ in 0..4 {
        ts.push(thread::spawn(move || {
            for _ in 0..50 {
                let mut c = TcpStream::connect(addr).unwrap();
                c.write_all(b"x").unwrap();
            }
        }));
    }
    let t1 = Instant::now();
    for t in ts {
        t.unwrap().join().unwrap();
    }
    acceptor.unwrap().join().unwrap();
    println!(
        "  200 loopback connections in {} ms",
        t1.elapsed().as_millis()
    );
    settle_new(&before, 3000, false, "fetch churn");
    check_buffers_free("fetch churn");
    let heap1 = crate::meminfo().heap_in_use;
    check!(
        heap1 <= heap0 + 256 * 1024,
        "kernel heap grew {} KiB",
        (heap1 - heap0) / 1024
    );
    // Idle: the network takes no wakeups (no timers armed once TIME-WAITs expired).
    let s0 = sysinfo::system().unwrap();
    vibe_rt::time::sleep(Duration::from_secs(1));
    let s1 = sysinfo::system().unwrap();
    let irqs = s1.irqs - s0.irqs;
    println!(
        "  {} fetches + 200 loopback connections; idle afterwards: {} interrupts in 1 s",
        if ext.is_some() { n } else { 0 },
        irqs
    );
    check!(irqs < 20, "{} interrupts in an idle second", irqs);
    let _ = process::pid();
}

/// Connections one soak run may open to the host's servers. Each one leaves a socket in
/// TIME_WAIT on the *host's* loopback for 30 s (macOS: 2 x 15 s MSL) and the host has 16384
/// ephemeral ports: an unbounded run at release speed used them all, at which point SLIRP
/// answers a SYN with an ICMP unreachable (seen as `Connect(UNREACHABLE)`) and every other
/// program on the host fails to connect too. A rate, not a total: whatever the machine speed
/// and the soak length, one host TIME_WAIT window holds at most 30 s x this (1500, < 10 % of
/// the ports, leaving room for back-to-back runs and the rest of the host). Connection churn
/// comes from loopback.
const SOAK_HOST_FETCHES_PER_SEC: u64 = 50;

/// `soak=SECONDS`: four threads fetch from the host (small, chunked and 8 MiB bodies, at most
/// at most [`SOAK_HOST_FETCHES_PER_SEC`]) and churn loopback connections for that long; then sockets,
/// kernel heap and free RAM must be back and the idle system must take no wakeups.
fn soak() {
    let secs = crate::t_soak::soak_secs();
    if secs == 0 {
        println!("  soak::net skipped (no soak=SECONDS)");
        return;
    }
    let before = socket_ids();
    let base = crate::t_soak::baseline();
    let ext = servers().filter(|_| net::interface().is_ok_and(|i| i.addr.is_some()));
    let l = TcpListener::bind(SocketAddr::v4(LO, 0)).unwrap();
    let addr = l.local_addr().unwrap();
    let start = Instant::now();
    let end = Instant::after(Duration::from_secs(secs));
    static HOST_FETCHES: AtomicU64 = AtomicU64::new(0);
    HOST_FETCHES.store(0, Ordering::Relaxed);
    let acceptor = thread::spawn(move || {
        let mut n = 0u64;
        while let Ok((mut s, _)) = l.accept_deadline(Some(end + Duration::from_secs(5))) {
            let mut b = [0u8; 64];
            if let Ok(k) = s.read(&mut b) {
                let _ = s.write_all(&b[..k]);
            }
            n += 1;
        }
        n
    });
    let mut workers = Vec::new();
    for w in 0..4u32 {
        workers.push(thread::spawn(move || {
            let (mut fetches, mut conns, mut bytes) = (0u64, 0u64, 0u64);
            while Instant::now() < end {
                // The fetches the elapsed time allows so far, claimed atomically.
                let allowed =
                    SOAK_HOST_FETCHES_PER_SEC * start.elapsed().as_millis() as u64 / 1000 + 1;
                let claimed = HOST_FETCHES
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                        (n < allowed).then_some(n + 1)
                    })
                    .is_ok();
                if let Some((port, ..)) = ext.filter(|_| claimed) {
                    let path = match (fetches + w as u64) % 10 {
                        0 => "/big",
                        1..=3 => "/chunked",
                        _ => "/hello",
                    };
                    let url = alloc::format!("http://10.0.2.2:{port}{path}");
                    let mut k = HttpConnector::new(Some(Instant::after(Duration::from_secs(30))));
                    let mut r = http::fetch(
                        &mut k,
                        Request::get(Url::parse(&url).unwrap()),
                        &Options::default(),
                        "soak",
                        &mut |_| {},
                    )
                    .unwrap();
                    let mut buf = vec![0u8; 64 * 1024];
                    loop {
                        let n = r.read(&mut buf).unwrap();
                        if n == 0 {
                            break;
                        }
                        bytes += n as u64;
                    }
                    fetches += 1;
                } else {
                    // Pace the loopback-only rounds: the point is churn over time, not
                    // exhausting the guest's own ephemeral ports within one TIME-WAIT.
                    vibe_rt::time::sleep(Duration::from_millis(1));
                }
                let mut c = TcpStream::connect(addr).unwrap();
                c.set_read_timeout(Some(Duration::from_secs(10)));
                c.write_all(b"soak").unwrap();
                let mut b = [0u8; 8];
                check_eq!(c.read(&mut b).unwrap(), 4);
                conns += 1;
            }
            (fetches, conns, bytes)
        }));
    }
    let (mut f, mut c, mut b) = (0, 0, 0);
    for w in workers {
        let (x, y, z) = w.unwrap().join().unwrap();
        f += x;
        c += y;
        b += z;
    }
    let accepted = acceptor.unwrap().join().unwrap();
    check_eq!(accepted, c);
    settle_new(&before, 3000, false, "soak::net");
    check_buffers_free("soak::net");
    println!(
        "  soak::net {} s on {} CPUs: {} fetches ({} MiB), {} loopback connections",
        secs,
        crate::cpus(),
        f,
        b >> 20,
        c
    );
    crate::t_soak::settle(&base, "net soak");
    let s0 = sysinfo::system().unwrap();
    vibe_rt::time::sleep(Duration::from_secs(2));
    let s1 = sysinfo::system().unwrap();
    println!(
        "  idle after the soak: {} interrupts in 2 s",
        s1.irqs - s0.irqs
    );
    check!(s1.irqs - s0.irqs < 40);
}

// ---- configuration authority, change notification, net.conf ------------------------------

/// `tests child:netadmin` with an optional resource handle: tries a harmless
/// `NET_CONFIGURE` (link up, already up) with the startup resource, or with every small
/// handle number if it was given none. Exit code: 0 = allowed, else the error code.
pub fn admin_child() -> i32 {
    match process::take_startup_handle_of_type(vibe_rt::abi::obj::RESOURCE) {
        Some(r) => match net::set_link(&r, true) {
            Ok(()) => 0,
            Err(e) => e.0 as i32,
        },
        None => {
            for h in 1..64u32 {
                let c = vibe_rt::abi::NetConfig {
                    op: nabi::CONFIG_LINK_UP,
                    ..Default::default()
                };
                if sys::net_configure(h, &c).is_ok() {
                    return 0;
                }
            }
            err::ACCESS as i32
        }
    }
}

/// `NET_CONFIGURE` needs `MANAGE` or `NET_ADMIN`; a `NET_ADMIN` handle does nothing else and
/// cannot be widened.
fn config_capability() {
    use vibe_rt::abi::rights;
    let Some(res) = crate::t_polish::resource() else {
        check!(false, "init did not lend the suite a resource");
        return;
    };
    let present = net::interface().unwrap().present;
    let up = |h: &vibe_rt::Handle| net::set_link(h, true);
    let admin = res.duplicate(rights::BASIC | rights::NET_ADMIN).unwrap();
    let weak = res.duplicate(rights::BASIC | rights::OPEN_PROCESS).unwrap();
    if present {
        check_eq!(up(res), Ok(()));
        check_eq!(up(&admin), Ok(()));
    } else {
        // Allowed, but there is nothing to configure.
        check_eq!(up(&admin), Err(Error::NET_DOWN));
    }
    check_eq!(up(&weak), Err(Error::ACCESS));
    check_eq!(
        up(&res.duplicate(rights::BASIC).unwrap()),
        Err(Error::ACCESS)
    );
    // Other object types are not authority.
    let v = vibe_rt::vmo::Vmo::create(4096).unwrap();
    let c = vibe_rt::abi::NetConfig {
        op: nabi::CONFIG_LINK_UP,
        ..Default::default()
    };
    check_eq!(
        sys::net_configure(v.as_handle().raw(), &c),
        Err(Error::WRONG_TYPE)
    );
    let w = net::Watch::new().unwrap();
    check_eq!(
        sys::net_configure(w.as_handle().raw(), &c),
        Err(Error::WRONG_TYPE)
    );
    check_eq!(sys::net_configure(0, &c), Err(Error::BAD_HANDLE));
    // The reduced handle: no power off, no opening processes, no widening.
    check_eq!(sys::sys_poweroff(admin.raw(), 0), Err(Error::ACCESS));
    check_eq!(
        process::Process::open(&admin, process::pid(), rights::SAME).err(),
        Some(Error::ACCESS)
    );
    for wider in [rights::MANAGE, rights::OPEN_PROCESS, rights::WRITE] {
        check_eq!(
            admin
                .duplicate(rights::BASIC | rights::NET_ADMIN | wider)
                .err(),
            Some(Error::INVALID)
        );
    }
    check_eq!(
        admin.info().unwrap().rights,
        rights::BASIC | rights::NET_ADMIN
    );
    // Other processes: refused without the right (with a weak handle or with none, whatever
    // handle numbers it tries), allowed with it.
    let run = |h: Option<vibe_rt::Handle>| {
        crate::child("netadmin", &[], h.into_iter().collect(), None)
            .wait()
            .unwrap()
    };
    check_eq!(run(None), err::ACCESS);
    check_eq!(
        run(Some(weak.duplicate(rights::SAME).unwrap())),
        err::ACCESS
    );
    let want = if present { 0 } else { err::NET_DOWN };
    check_eq!(run(Some(admin.duplicate(rights::SAME).unwrap())), want);
}

/// Waits up to `ms` for the watch; true if it fired.
fn fired(w: &net::Watch, ms: u64) -> bool {
    let mut it = [wait_item(w, net::Watch::SIGNAL)];
    wait_many(&mut it, Some(Instant::after(Duration::from_millis(ms)))).is_ok()
}

/// Follows the watch (each change re-read) until `ok(interface)` or `ms` passed.
fn follow(w: &net::Watch, ms: u64, ok: impl Fn(&net::Interface) -> bool) -> net::Interface {
    let end = Instant::after(Duration::from_millis(ms));
    let mut i = w.interface().unwrap();
    while !ok(&i) && Instant::now() < end {
        let mut it = [wait_item(w, net::Watch::SIGNAL)];
        let _ = wait_many(&mut it, Some(end));
        i = w.interface().unwrap();
    }
    i
}

/// A net watch fires on configuration and link changes (each watch on its own), not on
/// traffic nor while idle; configure → `interface()` shows it → back to DHCP.
fn watch_and_configure() {
    let Some(res) = crate::t_polish::resource() else {
        check!(false, "no resource");
        return;
    };
    let w = net::Watch::new().unwrap();
    let w2 = net::Watch::new().unwrap();
    // NET_INFO's watch argument: a watch with READ, nothing else.
    let mut ni = vibe_rt::abi::NetInfo::default();
    let v = vibe_rt::vmo::Vmo::create(4096).unwrap();
    check_eq!(
        sys::net_info_watched(&mut ni, v.as_handle().raw()),
        Err(Error::WRONG_TYPE)
    );
    check_eq!(
        sys::net_info_watched(&mut ni, 0x7fff_0001),
        Err(Error::BAD_HANDLE)
    );
    let ro = w
        .as_handle()
        .duplicate(vibe_rt::abi::rights::BASIC)
        .unwrap();
    check_eq!(sys::net_info_watched(&mut ni, ro.raw()), Err(Error::ACCESS));
    check_eq!(
        w.as_handle().info().unwrap().obj_type,
        vibe_rt::abi::obj::NET_WATCH
    );
    let i0 = w.interface().unwrap();
    let _ = w2.interface().unwrap();
    // Idle (and loopback traffic): nothing fires, and the waiting thread is not woken early.
    let s0 = sysinfo::system().unwrap();
    let t0 = Instant::now();
    let u = UdpSocket::bind(SocketAddr::v4(LO, 0)).unwrap();
    let me = u.local_addr().unwrap();
    for _ in 0..50 {
        u.send_to(b"traffic", me).unwrap();
        let mut b = [0u8; 16];
        u.recv(&mut b).unwrap();
    }
    check!(!fired(&w, 300), "a net watch fired with nothing changing");
    let s1 = sysinfo::system().unwrap();
    check!(t0.elapsed() >= Duration::from_millis(300));
    check_eq!(w.interface().unwrap().raw.generation, i0.raw.generation);
    println!(
        "  idle 300 ms on a watch: {} interrupts machine-wide",
        s1.irqs - s0.irqs
    );
    if !i0.present {
        let st = net::conf::NetConf::Static(net::conf::Static {
            addr: [10, 0, 2, 20],
            prefix: 24,
            gateway: None,
            dns: Vec::new(),
        });
        check_eq!(net::apply_conf(res, &st), Err(Error::NET_DOWN));
        check!(!fired(&w, 50));
        println!("  skipped the rest: no network device");
        return;
    }
    let dhcp_at_start = i0.dhcp.is_some();
    // Static: both watches fire; the interface shows it; reading re-arms.
    let st = net::conf::NetConf::Static(net::conf::Static {
        addr: [10, 0, 2, 20],
        prefix: 24,
        gateway: Some([10, 0, 2, 2]),
        dns: vec![[10, 0, 2, 3]],
    });
    net::apply_conf(res, &st).unwrap();
    check!(
        fired(&w, 2000),
        "no notification for a static configuration"
    );
    check!(fired(&w2, 2000));
    let i = w.interface().unwrap();
    check_eq!(i.addr, Some((Ipv4Addr::new(10, 0, 2, 20), 24)));
    check_eq!(i.gateway, Some(HOST));
    check_eq!(i.dns, vec![Ipv4Addr::new(10, 0, 2, 3)]);
    check_eq!(i.dhcp, None);
    check!(i.raw.generation != i0.raw.generation);
    check!(!fired(&w, 100), "the watch stayed signalled after NET_INFO");
    check!(fired(&w2, 0), "w2 lost its notification when w was read");
    // The same configuration again: no change, no notification.
    let _ = w2.interface();
    net::apply_conf(res, &st).unwrap();
    check!(!fired(&w, 200));
    // The static address works: the host's gateway answers a ping.
    if servers().is_some() {
        let p = PingSocket::new().unwrap();
        p.send_echo(HOST, 1, b"static").unwrap();
        let r = p.recv_echo(Some(Instant::after(Duration::from_secs(3))));
        check!(
            r.is_ok(),
            "no ping reply from the static address: {:?}",
            r.err()
        );
    }
    // Link down and up.
    net::set_link(res, false).unwrap();
    let i = follow(&w, 2000, |i| !i.link_up);
    check!(!i.link_up, "link still up");
    net::set_link(res, true).unwrap();
    let i = follow(&w, 2000, |i| i.link_up);
    check!(i.link_up, "link still down");
    // Back to DHCP: notified as it starts, then again when it binds the lease.
    net::apply_conf(res, &net::conf::NetConf::Dhcp).unwrap();
    check!(fired(&w, 2000));
    let i = follow(&w, 10_000, |i| {
        i.dhcp == Some("bound") && i.addr == Some((Ipv4Addr::new(10, 0, 2, 15), 24))
    });
    check_eq!(i.addr, Some((Ipv4Addr::new(10, 0, 2, 15), 24)));
    check_eq!(i.dhcp, Some("bound"));
    check_eq!(i.gateway, Some(HOST));
    check!(dhcp_at_start);
    // Settled: idle again. A change that lands between the clear and the read inside
    // `interface()` is seen by that read and still leaves the watch signalled (one early
    // wake-up, never a lost one), so read once more before expecting silence; the generation
    // tells that early wake-up from a change after the lease was bound.
    let settled = w.interface().unwrap();
    check!(
        settled.raw.generation == i.raw.generation,
        "the interface changed after the lease was bound"
    );
    check!(!fired(&w, 200));
}

/// `net.conf` written by `save_conf` reads back; hostile contents are refused whole.
fn conf_file() {
    use net::conf::{self, NetConf, Static};
    if !vibe_rt::fs::exists("/data") {
        check_eq!(net::save_conf(&NetConf::Dhcp).err(), Some(Error::NOT_FOUND));
        println!("  no /data, skipped the rest");
        return;
    }
    let _ = vibe_rt::fs::remove_file(conf::PATH);
    check_eq!(net::load_conf(), Ok(None));
    let st = NetConf::Static(Static {
        addr: [192, 168, 7, 9],
        prefix: 20,
        gateway: Some([192, 168, 0, 1]),
        dns: vec![[1, 1, 1, 1], [9, 9, 9, 9]],
    });
    for c in [NetConf::Dhcp, st] {
        net::save_conf(&c).unwrap();
        check_eq!(net::load_conf(), Ok(Some(c)));
        check!(!vibe_rt::fs::exists("/data/etc/net.conf.tmp"));
    }
    let hostile: [&[u8]; 5] = [
        b"\x00\xff\xfe binary",
        b"mode = static\n",
        b"mode = static\naddress = 10.0.2.20/24\ngateway = 192.168.0.1\n",
        b"mode = dhcp\nmode = ???\n",
        &[b'#'; 5000],
    ];
    for h in hostile {
        vibe_rt::fs::write(conf::PATH, h).unwrap();
        let r = net::load_conf();
        check!(
            r.is_err(),
            "accepted {:?}: {:?}",
            String::from_utf8_lossy(h),
            r
        );
    }
    vibe_rt::fs::remove_file(conf::PATH).unwrap();
}

/// Lists interfaces via `NET_IFACES`, checks `/bin/ifconfig`, and when two NICs are present
/// (`--net2`), verifies DHCP on both subnets, ping to each gateway, TCP echo over each NIC,
/// per-IP port binding, default route selection by metric, and `ifconfig` output.
fn multi_iface() {
    use vibe_rt::process::Command;
    use vibe_rt::session::capture;

    let ifaces = net::interfaces().unwrap();
    let primary = net::interface().unwrap();
    if !primary.present {
        check!(ifaces.is_empty(), "expected 0 interfaces without a NIC");
        println!("  skipped: no network device");
        return;
    }
    check!(!ifaces.is_empty(), "NET_IFACES returned empty with NIC present");
    check_eq!(ifaces[0].id, 0);
    check_eq!(ifaces[0].name, "eth0");
    check_eq!(ifaces[0].mac, primary.mac);

    // `ifconfig` and `ifconfig eth0` work with 1 or 2 NICs.
    let cap_all = capture(
        Command::new("/bin/ifconfig"),
        b"",
        64 * 1024,
        Some(Instant::after(Duration::from_secs(10))),
    )
    .unwrap();
    check_eq!(cap_all.code, 0);
    let out_all = core::str::from_utf8(&cap_all.output).unwrap_or("");
    check!(out_all.contains("eth0:"), "ifconfig missing eth0:\n{out_all}");
    check!(out_all.contains("lo:"), "ifconfig missing lo:\n{out_all}");

    if ifaces.len() < 2 {
        println!("  1 NIC ({}); 2-NIC checks skipped", ifaces[0].name);
        return;
    }

    // Wait via Watch until both eth0 (10.0.2.x) and eth1 (10.0.3.x) obtain DHCP leases.
    let w = net::Watch::new().unwrap();
    let end = Instant::after(Duration::from_secs(15));
    let mut cur = w.interfaces().unwrap();
    let both_bound = |list: &[net::Iface]| {
        list.len() >= 2
            && list[0].addr.is_some()
            && list[0].gateway.is_some()
            && list[1].addr.is_some()
            && list[1].gateway.is_some()
    };
    while !both_bound(&cur) && Instant::now() < end {
        let mut it = [wait_item(&w, net::Watch::SIGNAL)];
        let _ = wait_many(&mut it, Some(end));
        cur = w.interfaces().unwrap();
    }
    check!(
        both_bound(&cur),
        "both NICs did not bind DHCP in time: {:?}",
        cur
    );
    let (ip0, p0) = cur[0].addr.unwrap();
    let (ip1, p1) = cur[1].addr.unwrap();
    let gw0 = cur[0].gateway.unwrap();
    let gw1 = cur[1].gateway.unwrap();
    check_eq!(cur[0].name, "eth0");
    check_eq!(cur[1].name, "eth1");
    check_eq!((ip0, p0, gw0), (Ipv4Addr::new(10, 0, 2, 15), 24, Ipv4Addr::new(10, 0, 2, 2)));
    check_eq!((ip1, p1, gw1), (Ipv4Addr::new(10, 0, 3, 15), 24, Ipv4Addr::new(10, 0, 3, 2)));
    check!(cur[0].mac != cur[1].mac, "eth0 and eth1 share a MAC");
    check!(cur[0].metric < cur[1].metric, "eth0 metric {} !< eth1 {}", cur[0].metric, cur[1].metric);

    // 1. Ping each gateway.
    for (gw, tag) in [(gw0, b"gw0".as_slice()), (gw1, b"gw1".as_slice())] {
        let p = PingSocket::new().unwrap();
        p.send_echo(gw, 1, tag).unwrap();
        let r = p
            .recv_echo(Some(Instant::after(Duration::from_secs(3))))
            .unwrap();
        check_eq!(r.from, gw);
        check_eq!(r.payload.as_slice(), tag);
    }

    // 2. TCP echo to host over each NIC (SLIRP maps host 127.0.0.1 to 10.0.2.2 and 10.0.3.2).
    if let Some((_, tcp_port, _, _)) = servers() {
        for (gw, expected_local, msg) in [
            (gw0, ip0, b"hello-via-eth0".as_slice()),
            (gw1, ip1, b"hello-via-eth1".as_slice()),
        ] {
            let mut s = TcpStream::connect_timeout(
                &SocketAddr::v4(gw, tcp_port),
                Duration::from_secs(5),
            )
            .unwrap();
            check_eq!(s.local_addr().unwrap().ip, net::IpAddr::V4(expected_local));
            s.set_read_timeout(Some(Duration::from_secs(5)));
            s.write_all(msg).unwrap();
            let mut buf = [0u8; 32];
            let mut got = 0;
            while got < msg.len() {
                let n = s.read(&mut buf[got..]).unwrap();
                check!(n > 0, "early EOF from TCP echo over {gw}");
                got += n;
            }
            check_eq!(&buf[..got], msg);
        }
    }

    // 3. Per-IP binds on the exact same port across the two interface addresses.
    {
        let la = TcpListener::bind(SocketAddr::v4(ip0, 18080)).unwrap();
        let lb = TcpListener::bind(SocketAddr::v4(ip1, 18080)).unwrap();
        check_eq!(
            TcpListener::bind(SocketAddr::v4(Ipv4Addr::UNSPECIFIED, 18080)).err(),
            Some(Error::ADDR_IN_USE)
        );
        check_eq!(
            TcpListener::bind(SocketAddr::v4(ip0, 18080)).err(),
            Some(Error::ADDR_IN_USE)
        );
        drop((la, lb));

        let ua = UdpSocket::bind(SocketAddr::v4(ip0, 18081)).unwrap();
        let ub = UdpSocket::bind(SocketAddr::v4(ip1, 18081)).unwrap();
        check_eq!(
            UdpSocket::bind(SocketAddr::v4(Ipv4Addr::UNSPECIFIED, 18081)).err(),
            Some(Error::ADDR_IN_USE)
        );
        drop((ua, ub));
    }

    // 4. Default route by metric: probe source IP selected for an off-subnet destination.
    let probe_default_src = || -> Ipv4Addr {
        let h = sys::socket_create(nabi::FAMILY_IPV4, nabi::KIND_STREAM).unwrap();
        let dst = SocketAddr::v4(Ipv4Addr::new(198, 51, 100, 1), 80).to_abi();
        // Non-blocking connect starts SYN synchronously and assigns local source IP from route.
        let r = sys::socket_connect(h, &dst, 0);
        check_eq!(r, Err(Error::SHOULD_WAIT));
        let mut si = vibe_rt::abi::SocketInfo::default();
        sys::socket_info(h, &mut si).unwrap();
        let _ = sys::handle_close(h);
        let net::IpAddr::V4(v) = SocketAddr::from_abi(&si.local).unwrap().ip;
        v
    };
    let Some(res) = crate::t_polish::resource() else {
        check!(false, "no resource");
        return;
    };
    let base_metric0 = cur[0].metric;
    let base_metric1 = cur[1].metric;
    check_eq!(probe_default_src(), ip0);

    // Make eth1 preferred (lower metric) -> watch fires and default route switches to eth1.
    let _ = w.interfaces().unwrap();
    net::set_metric_iface(res, 1, base_metric0.saturating_sub(50)).unwrap();
    check!(fired(&w, 2000), "watch did not fire on metric change");
    let after_m = w.interfaces().unwrap();
    check_eq!(after_m[1].metric, base_metric0.saturating_sub(50));
    check_eq!(probe_default_src(), ip1);

    // Restore original metric -> default route returns to eth0.
    net::set_metric_iface(res, 1, base_metric1).unwrap();
    check!(fired(&w, 2000), "watch did not fire restoring metric");
    check_eq!(probe_default_src(), ip0);

    // 5. Verify `ifconfig` lists both eth0 and eth1, and `ifconfig eth1` lists only eth1.
    let cap_both = capture(
        Command::new("/bin/ifconfig"),
        b"",
        64 * 1024,
        Some(Instant::after(Duration::from_secs(10))),
    )
    .unwrap();
    check_eq!(cap_both.code, 0);
    let out_both = core::str::from_utf8(&cap_both.output).unwrap_or("");
    check!(out_both.contains("eth0:") && out_both.contains("10.0.2.15/24"), "ifconfig missing eth0:\n{out_both}");
    check!(out_both.contains("eth1:") && out_both.contains("10.0.3.15/24"), "ifconfig missing eth1:\n{out_both}");

    let cap_one = capture(
        Command::new("/bin/ifconfig").arg("eth1"),
        b"",
        64 * 1024,
        Some(Instant::after(Duration::from_secs(10))),
    )
    .unwrap();
    check_eq!(cap_one.code, 0);
    let out_one = core::str::from_utf8(&cap_one.output).unwrap_or("");
    check!(out_one.contains("eth1:") && !out_one.contains("eth0:"), "ifconfig eth1 bad output:\n{out_one}");
    println!("  2 NICs verified: eth0={ip0}/24 eth1={ip1}/24");
}
