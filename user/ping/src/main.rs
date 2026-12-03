//! ping: ICMP echo through a ping socket (no privilege needed).
//!
//! `ping HOST [-c COUNT] [-i INTERVAL] [-s SIZE] [-W TIMEOUT]` — one request per interval
//! (default 1 s), a line per reply (`64 bytes from A: icmp_seq=N ttl=T time=X ms`), and the
//! statistics at the end or on Ctrl-C. Exit status: 0 if any reply came back, 1 if none,
//! 2 on errors (unknown host, network down, bad arguments).

#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write;

use vibe_rt::cli::Io;
use vibe_rt::handle::{wait_item, wait_many};
use vibe_rt::net::{self, Ipv4Addr, PingSocket};
use vibe_rt::time::{Duration, Instant};
use vibe_rt::tty::Control;
use vibe_rt::{Error, process};

vibe_rt::entry!(main);

const USAGE: &str = "usage: ping HOST [-c COUNT] [-i INTERVAL] [-s SIZE] [-W TIMEOUT]\n";

fn parse_secs(s: &str) -> Option<Duration> {
    let v: f64 = s.parse().ok()?;
    (v.is_finite() && (0.0..=3600.0).contains(&v)).then(|| Duration::from_micros((v * 1e6) as u64))
}

/// Milliseconds with three decimals.
struct Ms(u64);

impl core::fmt::Display for Ms {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let us = self.0 / 1000;
        write!(f, "{}.{:03}", us / 1000, us % 1000)
    }
}

fn main() -> i32 {
    let mut io = Io::take();
    let args: Vec<&str> = process::args().skip(1).collect();
    let mut host = None;
    let mut count: Option<u32> = None;
    let mut interval = Duration::from_secs(1);
    let mut size = 56usize;
    let mut wait = Duration::from_secs(2);
    let mut i = 0;
    while i < args.len() {
        let a = args[i];
        let mut val = || {
            i += 1;
            args.get(i).copied()
        };
        let ok = match a {
            "-c" => val()
                .and_then(|v| v.parse().ok())
                .map(|v| count = Some(v))
                .is_some(),
            "-i" => val()
                .and_then(parse_secs)
                .map(|v| interval = v.max(Duration::from_millis(10)))
                .is_some(),
            "-s" => val()
                .and_then(|v| v.parse().ok())
                .filter(|&s: &usize| s <= 1472)
                .map(|v| size = v)
                .is_some(),
            "-W" => val().and_then(parse_secs).map(|v| wait = v).is_some(),
            "-h" | "--help" => {
                let _ = io.out.write_str(USAGE);
                return 2;
            }
            a if !a.starts_with('-') && host.is_none() => {
                host = Some(a);
                true
            }
            _ => false,
        };
        if !ok {
            let _ = io.err().write_str(USAGE);
            return 2;
        }
        i += 1;
    }
    let Some(host) = host else {
        let _ = io.err().write_str(USAGE);
        return 2;
    };
    let dst: Ipv4Addr = match net::resolve(host) {
        Ok(a) if !a.is_empty() => a[0],
        Ok(_) | Err(_) => {
            let _ = writeln!(io.err(), "ping: {host}: Name or service not known");
            return 2;
        }
    };
    let sock = match PingSocket::new() {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(io.err(), "ping: socket: {}", net::error_text(e));
            return 2;
        }
    };
    let catches = io.catch_interrupts();
    let _ = writeln!(io.out, "PING {host} ({dst}): {size} data bytes");
    let payload: Vec<u8> = (0..size).map(|k| (k & 0xff) as u8).collect();
    let mut sent_at: Vec<Option<Instant>> = Vec::new();
    let (mut sent, mut received, mut errors) = (0u32, 0u32, 0u32);
    let mut rtts: Vec<u64> = Vec::new();
    let start = Instant::now();
    let mut next_send = start;
    let mut last_deadline = None;
    loop {
        let now = Instant::now();
        let done_sending = count.is_some_and(|c| sent >= c);
        if !done_sending && now >= next_send {
            let seq = (sent + 1) as u16;
            match sock.send_echo(dst, seq, &payload) {
                Ok(()) => {}
                Err(e) => {
                    errors += 1;
                    let _ = writeln!(io.err(), "ping: sendto: {}", net::error_text(e));
                    if e == Error::NET_DOWN || e == Error::UNREACHABLE && sent == 0 {
                        return 2;
                    }
                }
            }
            sent_at.push(Some(Instant::now()));
            sent += 1;
            next_send = next_send + interval;
            if count.is_some_and(|c| sent >= c) {
                last_deadline = Some(Instant::now() + wait);
            }
            continue;
        }
        if done_sending && (received >= sent || last_deadline.is_some_and(|d| now >= d)) {
            break;
        }
        let deadline = if done_sending {
            last_deadline.unwrap_or(now)
        } else {
            next_send
        };
        let mut items = vec![wait_item(&sock, vibe_rt::abi::signals::READABLE)];
        if catches && let Some(h) = io.interrupt_handle() {
            items.push(wait_item(h, Control::SIGNALS));
        }
        let _ = wait_many(&mut items, Some(deadline));
        if items.len() > 1 && items[1].observed != 0 && io.interrupted() {
            let _ = io.out.write_str("^C\n");
            break;
        }
        if items[0].observed & vibe_rt::abi::signals::READABLE != 0 {
            // Drain every reply that is there.
            while let Ok(r) = sock.recv_echo(Some(Instant::from_nanos(0))) {
                let idx = r.seq as usize;
                let Some(Some(t)) = sent_at.get(idx.wrapping_sub(1)).copied() else {
                    continue; // not ours, or a duplicate
                };
                sent_at[idx - 1] = None;
                let rtt = (Instant::now() - t).as_nanos() as u64;
                rtts.push(rtt);
                received += 1;
                let _ = writeln!(
                    io.out,
                    "{} bytes from {}: icmp_seq={} ttl={} time={} ms",
                    r.len,
                    r.from,
                    r.seq,
                    r.ttl,
                    Ms(rtt)
                );
            }
        }
    }
    let elapsed = (Instant::now() - start).as_millis();
    let loss = ((sent - received.min(sent)) * 100)
        .checked_div(sent)
        .unwrap_or(0);
    let _ = writeln!(io.out, "--- {host} ping statistics ---");
    let _ = write!(
        io.out,
        "{sent} packets transmitted, {received} received, {loss}% packet loss, time {elapsed}ms"
    );
    if errors > 0 {
        let _ = write!(io.out, ", {errors} errors");
    }
    let _ = io.out.write_str("\n");
    if !rtts.is_empty() {
        let min = *rtts.iter().min().unwrap_or(&0);
        let max = *rtts.iter().max().unwrap_or(&0);
        let avg = rtts.iter().sum::<u64>() / rtts.len() as u64;
        let _ = writeln!(
            io.out,
            "rtt min/avg/max = {}/{}/{} ms",
            Ms(min),
            Ms(avg),
            Ms(max)
        );
    }
    io.out.flush();
    if received > 0 { 0 } else { 1 }
}
