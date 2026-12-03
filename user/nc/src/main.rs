//! nc: connect standard input/output to a socket.
//!
//! `nc [-u] [-v] [-w SECS] HOST PORT` connects (TCP, or UDP with `-u`); `nc -l [-u] [-v]
//! PORT` waits for one connection (or the first datagram) on PORT. What you type is sent
//! line by line (with local echo when the input is a terminal; Ctrl-D ends the input:
//! TCP then half-closes and keeps printing until the peer closes); what arrives is printed.
//! `-w` gives up connecting / waiting after SECS.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write;

use vibe_rt::abi::{obj, signals};
use vibe_rt::cli::Io;
use vibe_rt::handle::{wait_item, wait_many};
use vibe_rt::io::Stream;
use vibe_rt::net::{self, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket};
use vibe_rt::time::{Duration, Instant};
use vibe_rt::{AsHandle, Error, process};

vibe_rt::entry!(main);

const USAGE: &str = "usage: nc [-u] [-v] [-w SECS] HOST PORT\n       nc -l [-u] [-v] PORT\n";

enum Sock {
    Tcp(TcpStream),
    Udp(UdpSocket, Option<SocketAddr>),
}

/// Terminal input: echo, Backspace, Enter sends the line, Ctrl-D ends.
struct LineIn {
    cooked: bool,
    line: Vec<u8>,
}

impl LineIn {
    /// Feeds raw input; returns complete chunks to send and whether input ended.
    fn feed(&mut self, raw: &[u8], echo: &mut dyn FnMut(&[u8]), out: &mut Vec<u8>) -> bool {
        if !self.cooked {
            out.extend_from_slice(raw);
            return false;
        }
        for &b in raw {
            match b {
                0x04 => {
                    out.extend_from_slice(&self.line);
                    self.line.clear();
                    return true;
                }
                b'\r' | b'\n' => {
                    echo(b"\n");
                    self.line.push(b'\n');
                    out.append(&mut self.line);
                }
                0x7f | 0x08 => {
                    if self.line.pop().is_some() {
                        echo(b"\x08 \x08");
                    }
                }
                0x1b => {} // escape sequences (arrows) are not line editing here
                b if b >= 0x20 || b == b'\t' => {
                    echo(&[b]);
                    self.line.push(b);
                }
                _ => {}
            }
        }
        false
    }
}

fn main() -> i32 {
    let mut io = Io::take();
    let args: Vec<&str> = process::args().skip(1).collect();
    let (mut listen, mut udp, mut verbose) = (false, false, false);
    let mut wait: Option<Duration> = None;
    let mut pos = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "-l" => listen = true,
            "-u" => udp = true,
            "-v" => verbose = true,
            "-w" => {
                i += 1;
                wait = args
                    .get(i)
                    .and_then(|v| v.parse().ok())
                    .map(Duration::from_secs);
                if wait.is_none() {
                    let _ = io.err().write_str(USAGE);
                    return 2;
                }
            }
            a if !a.starts_with('-') => pos.push(a),
            _ => {
                let _ = io.err().write_str(USAGE);
                return 2;
            }
        }
        i += 1;
    }
    let deadline = wait.map(Instant::after);
    let sock = if listen {
        let Some(port) = pos
            .first()
            .and_then(|p| p.parse::<u16>().ok())
            .filter(|_| pos.len() == 1)
        else {
            let _ = io.err().write_str(USAGE);
            return 2;
        };
        let any = SocketAddr::v4(Ipv4Addr::UNSPECIFIED, port);
        if udp {
            match UdpSocket::bind(any) {
                Ok(s) => {
                    if verbose {
                        let _ = writeln!(io.err(), "listening on udp port {port}");
                    }
                    Sock::Udp(s, None)
                }
                Err(e) => {
                    let _ = writeln!(io.err(), "nc: bind: {}", net::error_text(e));
                    return 1;
                }
            }
        } else {
            let l = match TcpListener::bind(any) {
                Ok(l) => l,
                Err(e) => {
                    let _ = writeln!(io.err(), "nc: bind: {}", net::error_text(e));
                    return 1;
                }
            };
            if verbose {
                let _ = writeln!(io.err(), "listening on port {port}");
            }
            match l.accept_deadline(deadline) {
                Ok((s, peer)) => {
                    if verbose {
                        let _ = writeln!(io.err(), "connection from {peer}");
                    }
                    Sock::Tcp(s)
                }
                Err(e) => {
                    let _ = writeln!(io.err(), "nc: accept: {}", net::error_text(e));
                    return 1;
                }
            }
        }
    } else {
        let (Some(host), Some(port)) =
            (pos.first(), pos.get(1).and_then(|p| p.parse::<u16>().ok()))
        else {
            let _ = io.err().write_str(USAGE);
            return 2;
        };
        let addrs = match net::resolve(host) {
            Ok(a) => a,
            Err(e) => {
                let _ = writeln!(io.err(), "nc: {host}: {}", net::error_text(e));
                return 1;
            }
        };
        let to = SocketAddr::v4(addrs[0], port);
        if udp {
            let s = match UdpSocket::bind(SocketAddr::v4(Ipv4Addr::UNSPECIFIED, 0))
                .and_then(|s| s.connect(to).map(|_| s))
            {
                Ok(s) => s,
                Err(e) => {
                    let _ = writeln!(io.err(), "nc: {to}: {}", net::error_text(e));
                    return 1;
                }
            };
            Sock::Udp(s, Some(to))
        } else {
            match TcpStream::connect_deadline(to, deadline) {
                Ok(s) => {
                    if verbose {
                        let _ = writeln!(io.err(), "connected to {to}");
                    }
                    Sock::Tcp(s)
                }
                Err(e) => {
                    let _ = writeln!(io.err(), "nc: connect to {to}: {}", net::error_text(e));
                    return 1;
                }
            }
        }
    };
    run(&mut io, sock)
}

fn run(io: &mut Io, mut sock: Sock) -> i32 {
    let mut input: Option<Stream> = io.input.take();
    let cooked = input.as_ref().is_some_and(|s| {
        s.handle()
            .info()
            .is_ok_and(|i| i.obj_type == obj::CHANNEL || i.obj_type == obj::CONSOLE)
    });
    let mut lin = LineIn {
        cooked,
        line: Vec::new(),
    };
    let mut buf = vec![0u8; 16 * 1024];
    let mut pending: Vec<u8> = Vec::new();
    loop {
        let sh = match &sock {
            Sock::Tcp(s) => s.as_handle(),
            Sock::Udp(s, _) => s.as_handle(),
        };
        let mut items = vec![wait_item(sh, signals::READABLE | signals::PEER_CLOSED)];
        if let Some(inp) = &input {
            items.push(wait_item(inp, signals::READABLE | signals::PEER_CLOSED));
        }
        if wait_many(&mut items, None).is_err() {
            return 1;
        }
        // Network → output.
        if items[0].observed != 0 {
            let r = match &mut sock {
                Sock::Tcp(s) => s.try_read(&mut buf),
                Sock::Udp(s, peer) => match s.recv_deadline(&mut buf, 0) {
                    Ok((n, from)) => {
                        if peer.is_none() {
                            *peer = Some(from);
                            let _ = s.connect(from);
                        }
                        Ok(n)
                    }
                    Err(e) => Err(e),
                },
            };
            match r {
                Ok(0) if matches!(sock, Sock::Tcp(_)) => {
                    io.out.flush();
                    return 0;
                }
                Ok(n) => {
                    io.out.write_bytes(&buf[..n]);
                    io.out.flush();
                }
                Err(Error::SHOULD_WAIT) => {}
                Err(e) => {
                    io.out.flush();
                    let _ = writeln!(io.err(), "nc: {}", net::error_text(e));
                    return 1;
                }
            }
        }
        // Input → network.
        if items.len() > 1 && items[1].observed != 0 {
            let mut eof = false;
            if let Some(inp) = &mut input {
                match inp.try_read(&mut buf) {
                    Ok(0) => eof = true,
                    Ok(n) => {
                        let out = &mut io.out;
                        let mut echo = |b: &[u8]| {
                            out.write_bytes(b);
                            out.flush();
                        };
                        eof = lin.feed(&buf[..n], &mut echo, &mut pending);
                    }
                    Err(Error::SHOULD_WAIT) => {}
                    Err(_) => eof = true,
                }
            }
            if !pending.is_empty() {
                let r = match &mut sock {
                    Sock::Tcp(s) => s.write_all(&pending),
                    Sock::Udp(s, Some(p)) => s.send_to(&pending, *p).map(|_| ()),
                    Sock::Udp(_, None) => Ok(()), // nobody to send to yet
                };
                pending.clear();
                if let Err(e) = r {
                    let _ = writeln!(io.err(), "nc: {}", net::error_text(e));
                    return 1;
                }
            }
            if eof {
                input = None;
                match &sock {
                    Sock::Tcp(s) => {
                        let _ = s.shutdown(Shutdown::Write);
                    }
                    Sock::Udp(..) => return 0,
                }
            }
        }
    }
}
