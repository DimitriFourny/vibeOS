//! TCP between stacks over the virtual segment.

mod common;

use common::*;
use vibe_net::tcp::State;
use vibe_net::wire::tcp as wtcp;
use vibe_net::*;

fn state(n: &mut Net, h: usize, s: SocketId) -> Option<State> {
    n.s(h).socket_info(s).ok().and_then(|i| i.tcp_state)
}

#[test]
fn handshake_and_both_directions() {
    let mut n = Net::new(2, 1);
    let (c, s, _l) = n.connect_pair(0, 1, 80);
    assert_eq!(state(&mut n, 0, c), Some(State::Established));
    assert_eq!(state(&mut n, 1, s), Some(State::Established));
    let info = n.s(0).socket_info(c).unwrap();
    assert_eq!(info.mss, 1460);
    let up = pattern(300_000, 7);
    let got = n.transfer(0, c, 1, s, &up, false, 60 * S);
    same(&got, &up);
    let down = pattern(500_000, 8);
    let got = n.transfer(1, s, 0, c, &down, true, 60 * S);
    same(&got, &down);
    // Client saw EOF; it closes too; both sides end up freed.
    {
        let t = n.now;
        n.s(0).close(c, t)
    };
    {
        let t = n.now;
        n.s(1).close(s, t)
    };
    // The close costs a handful of segments, never a stream of them.
    n.keep_log = true;
    n.run_for(10 * S);
    let after = n
        .log
        .iter()
        .filter(|(_, _, f)| parse_tcp(f).is_some())
        .count();
    assert!(after <= 4, "{after} segments after both sides closed");
    assert_eq!(n.s(0).socket_count(), 0);
    assert_eq!(n.s(1).socket_count(), 1); // the listener
    assert_eq!(n.s(0).buffer_bytes(), 0);
    assert_eq!(n.s(1).buffer_bytes(), 0);
}

fn lossy_transfer(seed: u64, im: Impair, size: usize) {
    let mut n = Net::new(2, seed);
    n.impair = im;
    let (c, s, _l) = n.connect_pair(0, 1, 5000);
    let up = pattern(size, seed);
    let got = n.transfer(0, c, 1, s, &up, true, 600 * S);
    same(&got, &up);
    let down = pattern(size / 2, seed + 1);
    let got = n.transfer(1, s, 0, c, &down, true, 600 * S);
    same(&got, &down);
    {
        let t = n.now;
        n.s(0).close(c, t)
    };
    {
        let t = n.now;
        n.s(1).close(s, t)
    };
    n.run_for(120 * S);
    assert_eq!(n.s(0).socket_count(), 0, "seed {seed}: client leaked");
    assert_eq!(n.s(1).socket_count(), 1, "seed {seed}: server leaked");
}

#[test]
fn transfer_with_loss_reorder_duplication() {
    for (k, (loss, dup, reorder)) in [
        (0, 0, 0),
        (10, 0, 0),
        (50, 0, 0),
        (100, 0, 0),
        (0, 50, 0),
        (0, 0, 100),
        (20, 20, 100),
        (50, 50, 200),
    ]
    .into_iter()
    .enumerate()
    {
        let im = Impair {
            loss,
            dup,
            reorder,
            delay: MS,
            jitter: 5 * MS,
        };
        lossy_transfer(100 + k as u64, im, 200_000);
    }
}

#[test]
fn fuzz_seeds_lossy() {
    for seed in 0..12u64 {
        let mut r = Rng(seed * 31 + 5);
        let im = Impair {
            loss: r.below(80) as u32,
            dup: r.below(50) as u32,
            reorder: r.below(300) as u32,
            delay: r.below(20) * MS,
            jitter: (1 + r.below(20)) * MS,
        };
        lossy_transfer(1000 + seed, im, 50_000 + r.below(100_000) as usize);
    }
}

#[test]
fn syn_retransmission_timing() {
    let mut n = Net::new(2, 3);
    // Host 1 never answers (but does resolve ARP).
    n.filter = Some(Box::new(|_, from, f| from == 1 && parse_tcp(f).is_some()));
    n.keep_log = true;
    let c = n.s(0).socket(Kind::Tcp).unwrap();
    let t0 = n.now;
    n.s(0).connect(c, sa(2, 80), t0).unwrap();
    let ok = n.run_until(200 * S, |n| {
        n.s(0).connect_status(c) == Err(Error::TimedOut)
    });
    assert!(ok, "connect never timed out");
    let syns: Vec<u64> = n
        .log
        .iter()
        .filter(|(_, from, f)| *from == 0 && parse_tcp(f).is_some_and(|t| t.4 & wtcp::SYN != 0))
        .map(|(t, _, _)| (t - t0) / MS)
        .collect();
    // RFC 6298: initial RTO 1 s, doubling: 0, 1, 3, 7, 15, 31, 63 s (6 retries).
    assert_eq!(
        syns,
        vec![0, 1000, 3000, 7000, 15000, 31000, 63000],
        "SYN times {syns:?}"
    );
    // Then one more RTO (64 s, capped at 60 s) before giving up.
    assert!(n.now - t0 >= 123 * S);
}

#[test]
fn syn_ack_retransmission_timing() {
    let mut n = Net::new(2, 3);
    // The client's SYN gets through, nothing after it does.
    n.filter = Some(Box::new(|_, from, f| {
        from == 0 && parse_tcp(f).is_some_and(|t| t.4 & wtcp::SYN == 0)
    }));
    n.keep_log = true;
    let l = n.s(1).socket(Kind::Tcp).unwrap();
    n.s(1).bind(l, sa(2, 80)).unwrap();
    n.s(1).listen(l, 4).unwrap();
    let c = n.s(0).socket(Kind::Tcp).unwrap();
    let t0 = n.now;
    n.s(0).connect(c, sa(2, 80), t0).unwrap();
    n.run_for(200 * S);
    let syn_acks: Vec<u64> = n
        .log
        .iter()
        .filter(|(_, from, f)| *from == 1 && parse_tcp(f).is_some_and(|t| t.4 & wtcp::SYN != 0))
        .map(|(t, _, _)| (t - t0) / MS)
        .collect();
    // Like the SYN: a first transmission, then 6 retries from an initial RTO of 1 s.
    assert_eq!(
        syn_acks,
        vec![0, 1000, 3000, 7000, 15000, 31000, 63000],
        "SYN-ACK times {syn_acks:?}"
    );
    assert_eq!(n.s(1).socket_count(), 1, "the half-open child gave up");
}

#[test]
fn data_retransmission_and_rto_backoff() {
    let mut n = Net::new(2, 4);
    let (c, _s, _l) = n.connect_pair(0, 1, 80);
    let rto0 = n.s(0).socket_info(c).unwrap().rto_ns;
    assert!(
        (200 * MS..1100 * MS).contains(&rto0),
        "rto after handshake {rto0}"
    );
    // Cut TCP from now on (ARP still works): data is retransmitted with doubling intervals.
    n.filter = Some(Box::new(|_, _, f| parse_tcp(f).is_some()));
    n.keep_log = true;
    let now = n.now;
    n.s(0).send(c, b"hello", now).unwrap();
    let ok = n.run_until(1000 * S, |n| {
        n.s(0).socket_info(c).unwrap().error == Some(Error::TimedOut)
    });
    assert!(ok);
    let times: Vec<u64> = n
        .log
        .iter()
        .filter(|(_, from, f)| *from == 0 && parse_tcp(f).is_some_and(|t| t.5 == 5))
        .map(|(t, _, _)| t - now)
        .collect();
    assert_eq!(times.len(), 11, "1 send + 10 retries: {times:?}");
    assert_eq!(n.s(0).info().counters.tcp_retransmits, 10);
    assert_eq!(n.s(0).info().counters.tcp_timeouts, 10);
    for w in times.windows(3) {
        let (a, b) = (w[1] - w[0], w[2] - w[1]);
        assert!(
            b == (2 * a).min(60 * S) || b == 60 * S,
            "backoff {a} -> {b}"
        );
    }
    assert!(n.s(0).readiness(c).hangup);
    assert_eq!(n.s(0).recv(c, &mut [0; 4]), Err(Error::TimedOut));
}

#[test]
fn fast_retransmit_recovers_single_loss() {
    let mut n = Net::new(2, 5);
    let (c, s, _l) = n.connect_pair(0, 1, 80);
    // Drop exactly the 20th data segment from host 0.
    let mut k = 0;
    n.filter = Some(Box::new(move |_, from, f| {
        if from == 0 && parse_tcp(f).is_some_and(|t| t.5 > 0) {
            k += 1;
            return k == 20;
        }
        false
    }));
    let t0 = n.now;
    let data = pattern(200_000, 9);
    let got = n.transfer(0, c, 1, s, &data, false, 30 * S);
    same(&got, &data);
    // Recovered without waiting for an RTO (≥ 200 ms): fast retransmit.
    assert!(n.now - t0 < 150 * MS, "took {} ms", (n.now - t0) / MS);
    let rx = n.s(0).socket_info(c).unwrap().retransmits;
    assert!((1..=3).contains(&rx), "retransmits {rx}");
}

#[test]
fn zero_window_probe_and_reopen() {
    let mut n = Net::with(2, 6, |_, c| {
        c.tcp.rx_buf = 16 * 1024;
    });
    n.keep_log = true;
    let (c, s, _l) = n.connect_pair(0, 1, 80);
    let data = pattern(100_000, 2);
    let mut sent = 0;
    // Fill: the receiver does not read.
    let ok = n.run_until(10 * S, |n| {
        let now = n.now;
        while let Ok(k) = n.s(0).send(c, &data[sent..], now) {
            sent += k;
        }
        n.s(1).socket_info(s).unwrap().recv_queued == 16 * 1024
    });
    assert!(ok, "receiver did not fill");
    // Probes go out with backoff while the window stays closed.
    let start = n.log.len();
    n.run_for(30 * S);
    let probes = n.log[start..]
        .iter()
        .filter(|(_, from, f)| *from == 0 && parse_tcp(f).is_some_and(|t| t.5 == 0))
        .count();
    assert!((3..=8).contains(&probes), "{probes} window probes in 30 s");
    assert_eq!(state(&mut n, 0, c), Some(State::Established));
    // Read everything: the window reopens and the transfer completes.
    let mut got = Vec::new();
    let mut buf = vec![0u8; 4096];
    let ok = n.run_until(120 * S, |n| {
        let now = n.now;
        while sent < data.len() {
            match n.s(0).send(c, &data[sent..], now) {
                Ok(k) => sent += k,
                Err(_) => break,
            }
        }
        while let Ok(k) = n.s(1).recv(s, &mut buf) {
            got.extend_from_slice(&buf[..k]);
        }
        got.len() == data.len()
    });
    assert!(ok, "got {} of {}", got.len(), data.len());
    same(&got, &data);
}

#[test]
fn simultaneous_close() {
    let mut n = Net::new(2, 7);
    n.impair.delay = 10 * MS;
    let (c, s, _l) = n.connect_pair(0, 1, 80);
    let now = n.now;
    n.s(0).shutdown(c, Shutdown::Write).unwrap();
    n.s(1).shutdown(s, Shutdown::Write).unwrap();
    let _ = now;
    n.run_for(5 * MS);
    let (a, b) = (state(&mut n, 0, c), state(&mut n, 1, s));
    assert_eq!((a, b), (Some(State::FinWait1), Some(State::FinWait1)));
    n.run_for(50 * MS);
    assert_eq!(state(&mut n, 0, c), Some(State::TimeWait));
    assert_eq!(state(&mut n, 1, s), Some(State::TimeWait));
    assert_eq!(n.s(0).recv(c, &mut [0; 8]), Ok(0));
    n.run_for(3 * S);
    assert_eq!(state(&mut n, 0, c), Some(State::Closed));
    {
        let t = n.now;
        n.s(0).close(c, t)
    };
    {
        let t = n.now;
        n.s(1).close(s, t)
    };
    assert_eq!(n.s(0).socket_count(), 0);
}

#[test]
fn simultaneous_open() {
    let mut n = Net::new(2, 8);
    n.impair.delay = 5 * MS;
    let a = n.s(0).socket(Kind::Tcp).unwrap();
    let b = n.s(1).socket(Kind::Tcp).unwrap();
    n.s(0).bind(a, sa(1, 7000)).unwrap();
    n.s(1).bind(b, sa(2, 7001)).unwrap();
    let now = n.now;
    // ARP first, so both SYNs really cross.
    n.s(0).connect(a, sa(2, 7001), now).unwrap();
    n.s(1).connect(b, sa(1, 7000), now).unwrap();
    let ok = n.run_until(10 * S, |n| {
        n.s(0).connect_status(a).is_ok() && n.s(1).connect_status(b).is_ok()
    });
    assert!(
        ok,
        "{:?} {:?}",
        n.s(0).connect_status(a),
        n.s(1).connect_status(b)
    );
    let data = pattern(10_000, 3);
    same(&n.transfer(0, a, 1, b, &data, false, 10 * S), &data);
}

#[test]
fn connect_refused_by_rst() {
    let mut n = Net::new(2, 9);
    let c = n.s(0).socket(Kind::Tcp).unwrap();
    let now = n.now;
    n.s(0).connect(c, sa(2, 81), now).unwrap();
    let ok = n.run_until(5 * S, |n| {
        n.s(0).connect_status(c) != Err(Error::WouldBlock)
    });
    assert!(ok);
    assert_eq!(n.s(0).connect_status(c), Err(Error::Refused));
    let r = n.s(0).readiness(c);
    assert!(r.readable && r.writable && r.hangup);
    {
        let t = n.now;
        n.s(0).close(c, t)
    };
    assert_eq!(n.s(0).socket_count(), 0);
}

#[test]
fn rst_resets_established_and_out_of_window_rst_is_ignored() {
    let mut n = Net::new(2, 10);
    n.keep_log = true;
    let (c, s, _l) = n.connect_pair(0, 1, 80);
    // Learn the current sequence numbers from the last segment host 1 sent.
    let (src, dst, seq, _, flags, _) = n
        .log
        .iter()
        .rev()
        .find(|(_, from, f)| *from == 1 && parse_tcp(f).is_some())
        .map(|(_, _, f)| parse_tcp(f).unwrap())
        .unwrap();
    let seq = seq.wrapping_add((flags & wtcp::SYN != 0) as u32);
    // Out of window: challenge ACK, connection survives.
    let f = tcp_frame(
        mac(2),
        mac(1),
        src,
        dst,
        seq.wrapping_add(1 << 30),
        0,
        wtcp::RST,
        &[],
    );
    n.inject(0, f);
    n.run_for(10 * MS);
    assert_eq!(state(&mut n, 0, c), Some(State::Established));
    // In window but not exact: challenge ACK too.
    let f = tcp_frame(
        mac(2),
        mac(1),
        src,
        dst,
        seq.wrapping_add(10),
        0,
        wtcp::RST,
        &[],
    );
    n.inject(0, f);
    n.run_for(10 * MS);
    assert_eq!(state(&mut n, 0, c), Some(State::Established));
    // Exact: reset.
    let f = tcp_frame(mac(2), mac(1), src, dst, seq, 0, wtcp::RST, &[]);
    n.inject(0, f);
    assert_eq!(n.s(0).recv(c, &mut [0; 4]), Err(Error::Reset));
    assert!(n.s(0).readiness(c).hangup);
    let _ = s;
}

#[test]
fn close_with_unread_data_sends_rst() {
    let mut n = Net::new(2, 11);
    let (c, s, _l) = n.connect_pair(0, 1, 80);
    let now = n.now;
    n.s(0).send(c, b"unread", now).unwrap();
    n.run_for(100 * MS);
    {
        let t = n.now;
        n.s(1).close(s, t)
    };
    n.run_for(100 * MS);
    assert_eq!(n.s(0).recv(c, &mut [0; 4]), Err(Error::Reset));
    assert_eq!(n.s(1).socket_count(), 1);
}

#[test]
fn orphan_close_delivers_queued_data_then_fin() {
    let mut n = Net::new(2, 12);
    n.impair.loss = 30;
    let (c, s, _l) = n.connect_pair(0, 1, 80);
    let data = pattern(60_000, 4);
    let now = n.now;
    let k = n.s(0).send(c, &data, now).unwrap();
    assert_eq!(k, 60_000);
    n.s(0).close(c, now); // still sending in the background
    let mut got = Vec::new();
    let mut buf = vec![0u8; 4096];
    let ok = n.run_until(60 * S, |n| {
        loop {
            match n.s(1).recv(s, &mut buf) {
                Ok(0) => return true,
                Ok(k) => got.extend_from_slice(&buf[..k]),
                Err(_) => return false,
            }
        }
    });
    assert!(ok);
    same(&got, &data);
    {
        let t = n.now;
        n.s(1).close(s, t)
    };
    n.run_for(60 * S);
    assert_eq!(n.s(0).socket_count(), 0);
    assert_eq!(n.s(1).socket_count(), 1);
}

#[test]
fn listen_backlog_overflow() {
    let mut n = Net::new(2, 13);
    let l = n.s(1).socket(Kind::Tcp).unwrap();
    n.s(1).bind(l, sa(2, 80)).unwrap();
    n.s(1).listen(l, 2).unwrap();
    let now = n.now;
    let clients: Vec<SocketId> = (0..5)
        .map(|_| {
            let c = n.s(0).socket(Kind::Tcp).unwrap();
            n.s(0).connect(c, sa(2, 80), now).unwrap();
            c
        })
        .collect();
    n.run_for(500 * MS);
    let info = n.s(1).socket_info(l).unwrap();
    assert_eq!(info.recv_queued, 2, "accept queue holds the backlog");
    assert!(n.s(1).readiness(l).readable);
    // Accepting makes room; the others complete as their handshakes are retried.
    let mut accepted = Vec::new();
    let ok = n.run_until(60 * S, |n| {
        while let Ok((a, _)) = n.s(1).accept(l) {
            accepted.push(a);
        }
        accepted.len() == 5
    });
    assert!(ok, "accepted {}", accepted.len());
    for c in clients {
        assert_eq!(n.s(0).connect_status(c), Ok(()));
    }
}

#[test]
fn syn_flood_memory_is_bounded() {
    let mut n = Net::with(1, 14, |_, c| {
        c.max_half_open = 64;
        c.max_sockets = 512;
    });
    let l = n.s(0).socket(Kind::Tcp).unwrap();
    n.s(0).bind(l, sa(1, 80)).unwrap();
    n.s(0).listen(l, 16).unwrap();
    let mut r = Rng(77);
    for k in 0..5000u32 {
        let src = SocketAddr::v4(
            Ipv4Addr::new(10, 0, 0, 2 + (k % 200) as u8),
            1024 + (r.next() as u16 % 60000),
        );
        let f = tcp_frame(
            mac(9),
            mac(1),
            src,
            sa(1, 80),
            r.next() as u32,
            0,
            wtcp::SYN,
            &[],
        );
        n.inject(0, f);
        if k % 64 == 0 {
            n.pump();
            n.hosts[0].link.out.clear();
        }
    }
    n.pump();
    assert!(
        n.s(0).socket_count() <= 1 + 64,
        "sockets {}",
        n.s(0).socket_count()
    );
    assert_eq!(n.s(0).buffer_bytes(), 0);
    // Half-open children give up after their SYN-ACK retries.
    n.run_for(200 * S);
    assert_eq!(n.s(0).socket_count(), 1);
    // The listener still works.
    let mut m = Net::new(2, 15);
    let (c, s, _) = m.connect_pair(0, 1, 80);
    let d = pattern(1000, 1);
    same(&m.transfer(0, c, 1, s, &d, false, S), &d);
}

#[test]
fn time_wait_reuse_and_expiry() {
    let mut n = Net::new(2, 16);
    let (c, s, l) = n.connect_pair(0, 1, 80);
    {
        let t = n.now;
        n.s(0).close(c, t)
    };
    n.run_for(50 * MS);
    {
        let t = n.now;
        n.s(1).close(s, t)
    };
    n.run_for(50 * MS);
    // The active closer (client) is in TIME-WAIT, an orphan.
    assert_eq!(n.s(0).socket_count(), 1);
    n.run_for(3 * S);
    assert_eq!(n.s(0).socket_count(), 0);
    // Many connections in a row: no growth.
    for k in 0..50u16 {
        let c = n.s(0).socket(Kind::Tcp).unwrap();
        let now = n.now;
        n.s(0).connect(c, sa(2, 80), now).unwrap();
        let mut acc = None;
        assert!(n.run_until(5 * S, |n| {
            if let Ok((a, _)) = n.s(1).accept(l) {
                acc = Some(a);
            }
            acc.is_some() && n.s(0).connect_status(c).is_ok()
        }));
        let a = acc.unwrap();
        let now = n.now;
        n.s(1).send(a, &k.to_le_bytes(), now).unwrap();
        n.s(1).close(a, now);
        n.run_for(20 * MS);
        let mut b = [0u8; 4];
        assert_eq!(n.s(0).recv(c, &mut b), Ok(2));
        {
            let t = n.now;
            n.s(0).close(c, t)
        };
    }
    n.run_for(5 * S);
    assert_eq!(n.s(0).socket_count(), 0);
    assert_eq!(n.s(1).socket_count(), 1);
}

#[test]
fn loopback_tcp_in_one_stack() {
    let mut n = Net::new(1, 17);
    let l = n.s(0).socket(Kind::Tcp).unwrap();
    n.s(0)
        .bind(l, SocketAddr::v4(Ipv4Addr::LOCALHOST, 9000))
        .unwrap();
    n.s(0).listen(l, 4).unwrap();
    let c = n.s(0).socket(Kind::Tcp).unwrap();
    let now = n.now;
    n.s(0)
        .connect(c, SocketAddr::v4(Ipv4Addr::LOCALHOST, 9000), now)
        .unwrap();
    n.pump();
    let (a, from) = n.s(0).accept(l).unwrap();
    assert_eq!(from.ip, IpAddr::V4(Ipv4Addr::LOCALHOST));
    assert_eq!(n.s(0).connect_status(c), Ok(()));
    assert_eq!(n.s(0).socket_info(c).unwrap().mss, 16384 - 40);
    let data = pattern(2_000_000, 5);
    let got = n.transfer(0, c, 0, a, &data, true, 10 * S);
    same(&got, &data);
    // Also via the interface's own address.
    let c2 = n.s(0).socket(Kind::Tcp).unwrap();
    let l2 = n.s(0).socket(Kind::Tcp).unwrap();
    n.s(0).bind(l2, sa(1, 9001)).unwrap();
    n.s(0).listen(l2, 4).unwrap();
    let now = n.now;
    n.s(0).connect(c2, sa(1, 9001), now).unwrap();
    n.pump();
    assert!(n.s(0).accept(l2).is_ok());
    assert!(n.hosts[0].link.out.is_empty());
}

/// An ACK that does not acknowledge a half-open connection's SYN-ACK is answered with RST
/// (RFC 9293 3.10.7.4) and costs no buffers: only the real completing ACK allocates them.
#[test]
fn bogus_ack_to_half_open_connection_allocates_nothing() {
    let mut n = Net::new(2, 25);
    // Host 1's SYN gets through, its ACKs do not: we play them.
    n.filter = Some(Box::new(|_, from, f| {
        from == 1 && parse_tcp(f).is_some_and(|t| t.4 & wtcp::SYN == 0)
    }));
    n.keep_log = true;
    let l = n.s(0).socket(Kind::Tcp).unwrap();
    n.s(0).bind(l, sa(1, 80)).unwrap();
    n.s(0).listen(l, 4).unwrap();
    let c = n.s(1).socket(Kind::Tcp).unwrap();
    let now = n.now;
    n.s(1).connect(c, sa(1, 80), now).unwrap();
    n.run_for(10 * MS);
    let (_, peer, iss, ack, ..) = n
        .log
        .iter()
        .filter(|(_, from, _)| *from == 0)
        .filter_map(|(_, _, f)| parse_tcp(f))
        .find(|t| t.4 & wtcp::SYN != 0)
        .expect("SYN-ACK");
    let resets = n.s(0).info().counters.tcp_resets_sent;
    let seg = |a: u32| tcp_frame(mac(2), mac(1), peer, sa(1, 80), ack, a, wtcp::ACK, &[]);
    for bad in [iss, iss.wrapping_add(2), iss.wrapping_add(100_000)] {
        n.inject(0, seg(bad));
        n.pump();
        assert_eq!(n.s(0).buffer_bytes(), 0, "ack {bad}: buffers allocated");
    }
    assert_eq!(n.s(0).info().counters.tcp_resets_sent, resets + 3);
    // The right one completes the handshake.
    n.inject(0, seg(iss.wrapping_add(1)));
    n.pump();
    assert!(n.s(0).accept(l).is_ok());
    assert_eq!(n.s(0).buffer_bytes(), 2 * 64 * 1024);
}

/// A clean handshake retransmits nothing on either side and leaves both with an RTT sample
/// (RFC 6298 2.2): the passive side's SYN-ACK is a first transmission, not a timeout.
#[test]
fn clean_handshake_has_no_timeouts() {
    for loopback in [false, true] {
        let mut n = Net::new(2, 24);
        let (c, s) = if loopback {
            let lo = SocketAddr::v4(Ipv4Addr::LOCALHOST, 80);
            let l = n.s(0).socket(Kind::Tcp).unwrap();
            n.s(0).bind(l, lo).unwrap();
            n.s(0).listen(l, 4).unwrap();
            let c = n.s(0).socket(Kind::Tcp).unwrap();
            let now = n.now;
            n.s(0).connect(c, lo, now).unwrap();
            n.pump();
            (c, n.s(0).accept(l).unwrap().0)
        } else {
            n.impair.delay = 10 * MS;
            let (c, s, _) = n.connect_pair(0, 1, 80);
            (c, s)
        };
        let h = if loopback { 0 } else { 1 };
        for (host, id) in [(0, c), (h, s)] {
            let i = n.s(host).socket_info(id).unwrap();
            assert_eq!(i.retransmits, 0, "loopback {loopback} host {host}");
            assert!(
                i.srtt_ns > 0,
                "loopback {loopback} host {host}: no RTT sample"
            );
            assert!(
                i.rto_ns < S,
                "loopback {loopback} host {host}: rto {}",
                i.rto_ns
            );
        }
        for host in [0, h] {
            assert_eq!(n.s(host).info().counters.tcp_timeouts, 0);
            assert_eq!(n.s(host).info().counters.tcp_retransmits, 0);
        }
    }
}

/// The buffer budget runs out between a connect (whose own buffers still fit) and the
/// completing ACK of its passive side (whose buffers no longer do). The client is already
/// ESTABLISHED, so a reset would kill a connection it considers open; like an accept queue
/// overflow (and like Linux), the ACK is dropped instead and the handshake completes on a
/// retransmission once memory is back.
#[test]
fn passive_open_without_buffers_waits_instead_of_resetting() {
    let conn = 2 * 64 * 1024;
    let mut n = Net::with(1, 23, |_, c| c.buffer_budget = 3 * conn + conn / 2);
    let lo = |p| SocketAddr::v4(Ipv4Addr::LOCALHOST, p);
    let l = n.s(0).socket(Kind::Tcp).unwrap();
    n.s(0).bind(l, lo(7000)).unwrap();
    n.s(0).listen(l, 4).unwrap();
    // One open connection holds two connections' worth of buffers (both ends are here).
    let c0 = n.s(0).socket(Kind::Tcp).unwrap();
    let now = n.now;
    n.s(0).connect(c0, lo(7000), now).unwrap();
    n.pump();
    let (a0, _) = n.s(0).accept(l).unwrap();
    assert_eq!(n.s(0).buffer_bytes(), 2 * conn);
    let resets = n.s(0).info().counters.tcp_resets_sent;
    // The client's buffers fit, the accepted side's do not.
    let c1 = n.s(0).socket(Kind::Tcp).unwrap();
    let now = n.now;
    n.s(0).connect(c1, lo(7000), now).unwrap();
    n.pump();
    assert_eq!(n.s(0).connect_status(c1), Ok(()));
    let msg = [7u8; 100];
    assert_eq!(n.s(0).send(c1, &msg, now), Ok(100));
    n.run_for(3 * S);
    assert_eq!(n.s(0).connect_status(c1), Ok(()), "the client was reset");
    assert_eq!(n.s(0).accept(l).err(), Some(Error::WouldBlock));
    let c = n.s(0).info().counters;
    assert_eq!(c.tcp_resets_sent, resets, "no reset sent");
    assert!(c.tcp_listen_drops > 0);
    // Memory comes back: the handshake completes and the data arrives.
    let now = n.now;
    n.s(0).close(c0, now);
    n.s(0).close(a0, now);
    let mut acc = None;
    assert!(n.run_until(30 * S, |n| {
        if acc.is_none() {
            acc = n.s(0).accept(l).ok().map(|a| a.0);
        }
        acc.is_some_and(|a| n.s(0).socket_info(a).unwrap().recv_queued == 100)
    }));
    let mut b = [0u8; 128];
    assert_eq!(n.s(0).recv(acc.unwrap(), &mut b), Ok(100));
    assert_eq!(b[..100], msg);
    assert_eq!(n.s(0).info().counters.tcp_resets_sent, resets);
}

#[test]
fn window_scaling_with_large_buffers() {
    let mut n = Net::with(2, 18, |_, c| {
        c.tcp.rx_buf = 1 << 20;
        c.tcp.tx_buf = 1 << 20;
    });
    n.impair.delay = 20 * MS;
    let (c, s, _l) = n.connect_pair(0, 1, 80);
    let data = pattern(8 << 20, 6);
    let t0 = n.now;
    let got = n.transfer(0, c, 1, s, &data, false, 600 * S);
    same(&got, &data);
    // 8 MiB over a 40 ms RTT path close to the 1 MiB-window limit (8 RTTs + slow start),
    // far from the 5.1 s an unscaled 64 KiB window would need.
    let secs = (n.now - t0) as f64 / 1e9;
    eprintln!("window scaling: {} bytes in {secs} s simulated", got.len());
    assert!(secs < 1.0, "took {secs} s");
}

#[test]
fn half_close_keeps_other_direction() {
    let mut n = Net::new(2, 19);
    let (c, s, _l) = n.connect_pair(0, 1, 80);
    n.s(0).shutdown(c, Shutdown::Write).unwrap();
    n.run_for(10 * MS);
    assert_eq!(n.s(1).recv(s, &mut [0; 4]), Ok(0));
    assert_eq!(state(&mut n, 1, s), Some(State::CloseWait));
    assert_eq!(
        {
            let t = n.now;
            n.s(0).send(c, b"x", t)
        },
        Err(Error::Closed)
    );
    let data = pattern(100_000, 7);
    let got = n.transfer(1, s, 0, c, &data, true, 10 * S);
    same(&got, &data);
}

#[test]
fn active_close_with_idle_peer_is_quiet() {
    let mut n = Net::new(2, 20);
    let (c, s, _l) = n.connect_pair(0, 1, 80);
    n.keep_log = true;
    {
        let t = n.now;
        n.s(0).close(c, t);
    }
    // The peer neither reads the FIN nor closes: FIN + ACK, then silence.
    n.run_for(20 * S);
    let segs = n
        .log
        .iter()
        .filter(|(_, _, f)| parse_tcp(f).is_some())
        .count();
    assert!(segs <= 3, "{segs} segments while the peer idles");
    assert_eq!(state(&mut n, 1, s), Some(State::CloseWait));
    // FIN-WAIT-2 of an orphan gives up after 30 s.
    n.run_for(20 * S);
    assert_eq!(n.s(0).socket_count(), 0);
}

/// What the QEMU soak found: a client that gave up on a stalled response (closed its
/// socket) sat in FIN-WAIT-2 for the 30 s orphan timeout with 128 KiB of buffers. An orphan
/// keeps no receive buffer, and its send buffer only until the FIN is acknowledged.
#[test]
fn orphan_holds_no_buffers_once_its_fin_is_acked() {
    let mut n = Net::new(2, 21);
    let (c, s, _l) = n.connect_pair(0, 1, 80);
    // The server sent part of a response the client read; then it stalls.
    let now = n.now;
    n.s(1).send(s, b"0123456789", now).unwrap();
    n.run_for(10 * MS);
    let mut b = [0u8; 16];
    assert_eq!(n.s(0).recv(c, &mut b), Ok(10));
    assert_eq!(n.s(0).buffer_bytes(), 128 * 1024);
    {
        let t = n.now;
        n.s(0).close(c, t);
    }
    n.run_for(10 * MS);
    let all = sockets(&mut n, 0);
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].tcp_state, Some(State::FinWait2));
    assert!(!all[0].open);
    assert_eq!(
        all[0].buffer_bytes, 0,
        "orphan in FIN-WAIT-2 still holds buffers"
    );
    assert_eq!(n.s(0).buffer_bytes(), 0);
    // The stalled server finally closes: TIME-WAIT, then nothing.
    {
        let t = n.now;
        n.s(1).close(s, t);
    }
    n.run_for(10 * MS);
    assert_eq!(sockets(&mut n, 0)[0].tcp_state, Some(State::TimeWait));
    n.run_for(3 * S);
    assert_eq!(n.s(0).socket_count(), 0);
}

#[test]
fn orphan_with_unsent_data_keeps_its_send_buffer_until_acked() {
    let mut n = Net::with(2, 22, |_, c| c.tcp.rx_buf = 8 * 1024);
    let (c, s, _l) = n.connect_pair(0, 1, 80);
    let data = pattern(60_000, 3);
    let now = n.now;
    assert_eq!(n.s(0).send(c, &data, now), Ok(60_000));
    n.s(0).close(c, now);
    n.run_for(10 * MS);
    // The peer's window holds it back: the send buffer is needed, the receive one is not.
    assert_eq!(n.s(0).buffer_bytes(), 64 * 1024);
    let mut got = Vec::new();
    let mut buf = vec![0u8; 4096];
    assert!(n.run_until(30 * S, |n| {
        loop {
            match n.s(1).recv(s, &mut buf) {
                Ok(0) => return true,
                Ok(k) => got.extend_from_slice(&buf[..k]),
                Err(_) => return false,
            }
        }
    }));
    same(&got, &data);
    n.run_for(10 * MS); // the ACK of the FIN
    assert_eq!(n.s(0).buffer_bytes(), 0);
}

#[test]
fn data_sent_to_an_orphan_resets() {
    let mut n = Net::new(2, 23);
    let (c, s, _l) = n.connect_pair(0, 1, 80);
    {
        let t = n.now;
        n.s(0).close(c, t);
    }
    n.run_for(10 * MS);
    assert_eq!(state(&mut n, 1, s), Some(State::CloseWait));
    // The server answers anyway: the orphan resets instead of buffering it.
    let now = n.now;
    n.s(1).send(s, b"too late", now).unwrap();
    n.run_for(10 * MS);
    assert_eq!(n.s(0).socket_count(), 0);
    // (It read the FIN before: end of stream, then the reset on its next send.)
    assert_eq!(n.s(1).recv(s, &mut [0; 4]), Ok(0));
    let t = n.now;
    assert_eq!(n.s(1).send(s, b"x", t), Err(Error::Reset));
    assert!(n.s(0).info().counters.tcp_resets_sent >= 1);
}

#[test]
fn fin_is_accepted_with_a_full_receive_buffer() {
    let mut n = Net::with(2, 24, |_, c| c.tcp.rx_buf = 4096);
    let (c, s, _l) = n.connect_pair(0, 1, 80);
    let now = n.now;
    // Fill the server's window exactly, then close: the FIN arrives at a zero window.
    assert_eq!(n.s(0).send(c, &[7u8; 4096], now), Ok(4096));
    n.run_for(100 * MS);
    assert_eq!(n.s(1).socket_info(s).unwrap().recv_queued, 4096);
    n.s(0).shutdown(c, Shutdown::Write).unwrap();
    n.run_for(100 * MS);
    assert_eq!(n.s(1).socket_info(s).unwrap().recv_queued, 4096);
    assert_eq!(state(&mut n, 1, s), Some(State::CloseWait));
    assert_eq!(state(&mut n, 0, c), Some(State::FinWait2));
}

fn sockets(n: &mut Net, h: usize) -> Vec<SocketSummary> {
    let mut v = Vec::new();
    n.s(h).sockets(&mut v);
    v
}

#[test]
fn orphan_facing_a_closed_window_is_bounded() {
    let mut n = Net::with(2, 25, |_, c| c.tcp.rx_buf = 4096);
    let (c, s, _l) = n.connect_pair(0, 1, 80);
    let now = n.now;
    // The server never reads: its window stays shut; the client closes with data queued.
    assert_eq!(n.s(0).send(c, &[1u8; 20_000], now), Ok(20_000));
    n.run_for(100 * MS);
    n.s(0).close(c, now);
    n.run_for(30 * S);
    assert_eq!(n.s(0).socket_count(), 1, "probing for a while is fine");
    // ...but not for ever: 10 backed-off probes (capped at 60 s each), then it is freed.
    n.run_for(600 * S);
    assert_eq!(n.s(0).socket_count(), 0);
    assert_eq!(n.s(0).buffer_bytes(), 0);
    let _ = s;
}

/// An accepted connection holds no port (its listener does): once the listener is closed,
/// its TIME-WAIT keeps the 4-tuple while the port is free. A connect walking onto that
/// port towards the same peer must take another port, not fail with AddrInUse.
#[test]
fn connect_skips_a_port_whose_four_tuple_is_taken() {
    let mut n = Net::new(1, 26);
    let lo = |p| SocketAddr::v4(Ipv4Addr::LOCALHOST, p);
    // Listener A, client from port C; the server closes first: its side ends in
    // TIME-WAIT, the client's is freed (port C released). Then the listener goes (A free).
    let l = n.s(0).socket(Kind::Tcp).unwrap();
    n.s(0).bind(l, lo(0)).unwrap();
    n.s(0).listen(l, 4).unwrap();
    let a = n.s(0).socket_info(l).unwrap().local.port;
    let c = n.s(0).socket(Kind::Tcp).unwrap();
    let now = n.now;
    n.s(0).connect(c, lo(a), now).unwrap();
    n.pump();
    let (s, _) = n.s(0).accept(l).unwrap();
    let cport = n.s(0).socket_info(c).unwrap().local.port;
    n.s(0).close(s, now);
    n.pump();
    n.s(0).close(c, now);
    n.pump();
    n.s(0).close(l, now);
    n.pump();
    let mut v = Vec::new();
    n.s(0).sockets(&mut v);
    assert_eq!(v.len(), 1, "only the accepted side's TIME-WAIT is left");
    assert_eq!(
        (v[0].local.port, v[0].remote.map(|r| r.port)),
        (a, Some(cport))
    );
    // Connects to port C walk through the whole ephemeral range, port A included.
    for k in 0..16384 {
        let x = n.s(0).socket(Kind::Tcp).unwrap();
        let now = n.now;
        assert_eq!(n.s(0).connect(x, lo(cport), now), Ok(()), "connect {k}");
        assert_ne!(n.s(0).socket_info(x).unwrap().local.port, a);
        n.s(0).close(x, now);
    }
    n.s(0).check_consistency().unwrap();
}

/// RFC 6056 algorithm 3 advances its counter for every port it tries. A connection that had
/// to skip a busy port must not leave its own port as the next connection's first choice:
/// the next connection to the same server would reuse the 4-tuple the server still holds in
/// TIME-WAIT. QEMU's user networking answers such a SYN with RST ("connection refused": the
/// intermittent TLS guest-test failures); other peers drop or challenge it.
#[test]
fn a_skipped_port_does_not_hand_the_last_four_tuple_back() {
    let mut n = Net::new(2, 27);
    let l = n.s(1).socket(Kind::Tcp).unwrap();
    n.s(1)
        .bind(l, SocketAddr::v4(Ipv4Addr::UNSPECIFIED, 80))
        .unwrap();
    n.s(1).listen(l, 16).unwrap();
    // One connection to the server, closed by the server first (it keeps the TIME-WAIT,
    // the client's side is freed at once): the client's port, and how long it took.
    let once = |n: &mut Net| -> (u16, u64) {
        let c = n.s(0).socket(Kind::Tcp).unwrap();
        let (t0, now) = (n.now, n.now);
        n.s(0).connect(c, sa(2, 80), now).unwrap();
        let port = n.s(0).socket_info(c).unwrap().local.port;
        let mut acc = None;
        let ok = n.run_until(10 * S, |n| {
            if acc.is_none()
                && let Ok((s, _)) = n.s(1).accept(l)
            {
                acc = Some(s);
            }
            acc.is_some() && n.s(0).connect_status(c).is_ok()
        });
        assert!(ok, "port {port}: {:?}", n.s(0).connect_status(c));
        let took = n.now - t0;
        let now = n.now;
        n.s(1).close(acc.unwrap(), now);
        n.run_for(10 * MS);
        let now = n.now;
        n.s(0).close(c, now);
        n.run_for(10 * MS);
        (port, took)
    };
    for round in 0..20 {
        let (z, _) = once(&mut n);
        // Z's successor (A's first choice) is busy: A takes the port after it, B's first
        // choice under a per-connection counter.
        let hold = n.s(0).socket(Kind::Tcp).unwrap();
        n.s(0)
            .bind(hold, SocketAddr::v4(Ipv4Addr::UNSPECIFIED, z + 1))
            .unwrap();
        n.s(0).listen(hold, 1).unwrap();
        let (a, _) = once(&mut n);
        assert_eq!(a, z + 2, "round {round}");
        let (b, took) = once(&mut n);
        assert_ne!(
            b, a,
            "round {round}: B reuses A's 4-tuple (the server's TIME-WAIT)"
        );
        assert!(took < 100 * MS, "round {round}: B took {} ms", took / MS);
        let now = n.now;
        n.s(0).close(hold, now);
        n.run_for(10 * MS);
    }
    // Busy ports just ahead of the walk (other connections, listeners): no port to this
    // server comes back before the whole range has been walked.
    let mut r = Rng(27);
    let mut held = Vec::new();
    let mut used: Vec<u16> = Vec::new();
    for _ in 0..300 {
        if let Some(&last) = used.last()
            && r.chance(300)
        {
            let h = n.s(0).socket(Kind::Tcp).unwrap();
            let p = last.wrapping_add(1 + r.below(3) as u16).max(49152);
            if n.s(0)
                .bind(h, SocketAddr::v4(Ipv4Addr::UNSPECIFIED, p))
                .is_ok()
            {
                held.push(h);
            } else {
                let now = n.now;
                n.s(0).close(h, now);
            }
        }
        let (p, _) = once(&mut n);
        assert!(
            !used.contains(&p),
            "port {p} came back after {} connections",
            used.len()
        );
        used.push(p);
    }
    for h in held {
        let now = n.now;
        n.s(0).close(h, now);
    }
    n.run_for(10 * MS);
    assert_eq!(n.s(0).socket_count(), 0);
    n.s(0).check_consistency().unwrap();
}

/// Loopback churn in a small ephemeral range (ports collide all the time): listeners come
/// and go, connections close in every order, time jumps through TIME-WAIT. No connect may
/// fail with AddrInUse while a port is left (each blocked port needs a socket of its own,
/// so fewer sockets than ports means one is free), and the socket table stays consistent.
#[test]
fn port_churn_keeps_tables_consistent() {
    const SPAN: u16 = 48;
    let lo = |p| SocketAddr::v4(Ipv4Addr::LOCALHOST, p);
    let mut addr_in_use = 0;
    let mut connects = 0;
    for seed in 1..=40u64 {
        let mut n = Net::with(1, seed, |_, c| {
            c.ephemeral = (50000, 50000 + SPAN - 1);
            c.max_sockets = 4096;
            c.buffer_budget = 1 << 30;
        });
        let mut r = Rng(seed * 7 + 1);
        let mut listeners: Vec<(SocketId, u16)> = Vec::new();
        let mut open: Vec<SocketId> = Vec::new();
        let mut gone_ports: Vec<u16> = Vec::new();
        for step in 0..3000 {
            let now = n.now;
            match r.below(100) {
                0..=7 if listeners.len() < 4 => {
                    let l = n.s(0).socket(Kind::Tcp).unwrap();
                    // Sometimes the port of a listener that went away.
                    let want = match gone_ports.pop() {
                        Some(p) if r.chance(500) => p,
                        _ => 0,
                    };
                    if n.s(0).bind(l, lo(want)).is_ok() && n.s(0).listen(l, 8).is_ok() {
                        let p = n.s(0).socket_info(l).unwrap().local.port;
                        listeners.push((l, p));
                    } else {
                        n.s(0).close(l, now);
                    }
                }
                8..=10 if !listeners.is_empty() => {
                    let (l, p) = listeners.swap_remove(r.below(listeners.len() as u64) as usize);
                    n.s(0).close(l, now);
                    gone_ports.push(p);
                }
                11..=30 => {
                    let port = match listeners.len() {
                        0 => 50000 + r.below(SPAN as u64) as u16,
                        k => listeners[r.below(k as u64) as usize].1,
                    };
                    let c = n.s(0).socket(Kind::Tcp).unwrap();
                    match n.s(0).connect(c, lo(port), now) {
                        Ok(()) => {
                            open.push(c);
                            connects += 1;
                        }
                        Err(Error::AddrInUse) => {
                            let live = n.s(0).socket_count();
                            assert!(
                                live > SPAN as usize,
                                "seed {seed} step {step}: AddrInUse with {live} sockets"
                            );
                            addr_in_use += 1;
                            n.s(0).close(c, now);
                        }
                        Err(e) => panic!("seed {seed} step {step}: connect {e:?}"),
                    }
                }
                41..=60 if !listeners.is_empty() => {
                    let (l, _) = listeners[r.below(listeners.len() as u64) as usize];
                    if let Ok((s, _)) = n.s(0).accept(l) {
                        open.push(s);
                    }
                }
                61..=70 if !open.is_empty() => {
                    let s = open[r.below(open.len() as u64) as usize];
                    let _ = n.s(0).send(s, b"data", now);
                }
                71..=74 if !open.is_empty() => {
                    let s = open[r.below(open.len() as u64) as usize];
                    let mut b = [0u8; 64];
                    let _ = n.s(0).recv(s, &mut b);
                    let _ = n.s(0).shutdown(s, Shutdown::Write);
                }
                75..=92 if !open.is_empty() => {
                    let s = open.swap_remove(r.below(open.len() as u64) as usize);
                    let mut b = [0u8; 64];
                    // Read first most of the time (a close with unread data resets).
                    if r.chance(800) {
                        while matches!(n.s(0).recv(s, &mut b), Ok(k) if k > 0) {}
                    }
                    n.s(0).close(s, now);
                }
                93..=96 => n.now += r.below(50) * MS,
                31..=36 | 97..=99 => n.now += (1 + r.below(3)) * S,
                _ => {}
            }
            n.pump();
            if let Err(e) = n.s(0).check_consistency() {
                panic!("seed {seed} step {step}: {e}");
            }
        }
        let now = n.now;
        for s in open.drain(..) {
            n.s(0).close(s, now);
        }
        for (l, _) in listeners.drain(..) {
            n.s(0).close(l, now);
        }
        n.run_for(60 * S);
        n.s(0).check_consistency().unwrap();
        assert_eq!(n.s(0).socket_count(), 0, "seed {seed}: sockets left");
        assert_eq!(n.s(0).buffer_bytes(), 0, "seed {seed}: buffers left");
    }
    eprintln!("port churn: {connects} connects, {addr_in_use} found every port taken");
}

/// Buffers take pages as data comes and give them back once it is gone: an idle connection
/// holds none, a busy one what its data spans.
#[test]
fn idle_connections_hold_no_buffer_pages() {
    let mut n = Net::new(2, 27);
    let (c, s, _l) = n.connect_pair(0, 1, 80);
    assert_eq!(
        (
            n.s(0).resident_buffer_bytes(),
            n.s(1).resident_buffer_bytes()
        ),
        (0, 0)
    );
    // Reserved all the same (budgets count the capacity).
    assert_eq!(n.s(0).buffer_bytes(), 2 * 64 * 1024);
    let data = pattern(100_000, 9);
    let now = n.now;
    assert_eq!(n.s(0).send(c, &data[..10_000], now), Ok(10_000));
    assert!(n.s(0).resident_buffer_bytes() <= 3 * 4096);
    let mut got = n.transfer(0, c, 1, s, &data[10_000..], false, 10 * S);
    // (`transfer` read the first 10 000 bytes too: it stops at the length it was given.)
    let mut rest = vec![0u8; 20_000];
    n.run_for(S);
    while let Ok(k) = n.s(1).recv(s, &mut rest) {
        got.extend_from_slice(&rest[..k]);
    }
    same(&got, &data);
    n.run_for(S);
    assert_eq!(
        (
            n.s(0).resident_buffer_bytes(),
            n.s(1).resident_buffer_bytes()
        ),
        (0, 0)
    );
}

/// Each ring may hold two pages only (as when the allocator has nothing more): sends are
/// refused with NoMemory once those are full (back-pressure, never a spin on "writable"),
/// segments that do not fit are dropped and resent; the stream arrives intact and the
/// connection stays consistent.
#[test]
fn transfer_with_buffer_pages_running_out() {
    let mut n = Net::new(2, 28);
    let (c, s, _l) = n.connect_pair(0, 1, 80);
    n.s(0).set_page_limit(c, 2).unwrap();
    n.s(1).set_page_limit(s, 2).unwrap();
    let data = pattern(300_000, 10);
    let (mut sent, mut got) = (0, Vec::new());
    let mut no_memory = 0;
    let mut buf = vec![0u8; 3000];
    let limit = n.now + 600 * S;
    while got.len() < data.len() {
        let now = n.now;
        while sent < data.len() {
            match n.s(0).send(c, &data[sent..], now) {
                Ok(k) => sent += k,
                Err(Error::WouldBlock) => break,
                Err(Error::NoMemory) => {
                    no_memory += 1;
                    break;
                }
                Err(e) => panic!("send: {e:?}"),
            }
        }
        // A slow reader: a little at a time.
        if let Ok(k) = n.s(1).recv(s, &mut buf) {
            got.extend_from_slice(&buf[..k]);
        }
        assert!(n.s(0).socket_info(c).unwrap().send_queued <= 2 * 4096);
        assert!(
            n.step(limit) || n.now < limit,
            "stalled at {} bytes",
            got.len()
        );
    }
    same(&got, &data);
    assert!(no_memory > 0, "the page limit never showed");
    n.s(0).check_consistency().unwrap();
    n.s(1).check_consistency().unwrap();
}

#[test]
fn in_order_segment_advances_when_ooo_table_is_full() {
    let mut n = Net::new(2, 29);
    n.keep_log = true;
    let (c, _s, _l) = n.connect_pair(0, 1, 80);
    let (src, dst, seq, ack, flags, _) = n
        .log
        .iter()
        .rev()
        .find(|(_, from, f)| *from == 1 && parse_tcp(f).is_some())
        .map(|(_, _, f)| parse_tcp(f).unwrap())
        .unwrap();
    let base_seq = seq.wrapping_add((flags & wtcp::SYN != 0) as u32);
    // Fill all 8 out-of-order assembler slots ahead of rcv_nxt.
    for k in 0..8u32 {
        let off = 200 + k * 200;
        let f = tcp_frame(
            mac(2),
            mac(1),
            src,
            dst,
            base_seq.wrapping_add(off),
            ack,
            wtcp::ACK,
            &[0xaa; 10],
        );
        n.inject(0, f);
    }
    // Now deliver an in-order segment that does not touch the first OOO range.
    let head = [0x55u8; 100];
    let f = tcp_frame(mac(2), mac(1), src, dst, base_seq, ack, wtcp::ACK, &head);
    n.inject(0, f);
    let mut got = [0u8; 100];
    assert_eq!(n.s(0).recv(c, &mut got), Ok(head.len()));
    assert_eq!(got, head);
    n.s(0).check_consistency().unwrap();
}

#[test]
fn data_with_fin_after_shutdown_read_transitions_state() {
    let mut n = Net::new(2, 30);
    n.keep_log = true;
    let (c, _s, _l) = n.connect_pair(0, 1, 80);
    let (src, dst, seq, ack, flags, _) = n
        .log
        .iter()
        .rev()
        .find(|(_, from, f)| *from == 1 && parse_tcp(f).is_some())
        .map(|(_, _, f)| parse_tcp(f).unwrap())
        .unwrap();
    let base_seq = seq.wrapping_add((flags & wtcp::SYN != 0) as u32);
    n.s(0).shutdown(c, Shutdown::Read).unwrap();
    let f = tcp_frame(
        mac(2),
        mac(1),
        src,
        dst,
        base_seq,
        ack,
        wtcp::ACK | wtcp::FIN,
        b"tail",
    );
    n.inject(0, f);
    assert_eq!(state(&mut n, 0, c), Some(State::CloseWait));
    n.s(0).check_consistency().unwrap();
}

#[test]
fn reclaim_time_wait_does_not_evict_open_socket() {
    let mut n = Net::new(2, 31);
    let (c, s, _l) = n.connect_pair(0, 1, 80);
    // Enter TIME-WAIT on host 0 while `c` is still open and has unread bytes in rx.
    let now = n.now;
    n.s(0).shutdown(c, Shutdown::Write).unwrap();
    n.s(1).send(s, b"keep-me", now).unwrap();
    n.s(1).shutdown(s, Shutdown::Write).unwrap();
    n.run_for(200 * MS);
    assert_eq!(state(&mut n, 0, c), Some(State::TimeWait));

    // Exhaust the socket table on host 0 so alloc_slot invokes reclaim_time_wait.
    let mut fillers = Vec::new();
    while let Ok(u) = n.s(0).socket(Kind::Udp) {
        fillers.push(u);
    }
    assert_eq!(n.s(0).socket(Kind::Udp), Err(Error::NoBuffers));

    // Open TIME-WAIT socket `c` must still exist and preserve its unread payload.
    assert_eq!(state(&mut n, 0, c), Some(State::TimeWait));
    let mut buf = [0u8; 16];
    assert_eq!(n.s(0).recv(c, &mut buf), Ok(7));
    assert_eq!(&buf[..7], b"keep-me");
    n.s(0).check_consistency().unwrap();
}
