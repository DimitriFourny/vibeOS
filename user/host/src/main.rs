//! host: DNS lookup. `host NAME [SERVER[:PORT]]` prints the aliases followed and the IPv4
//! addresses of NAME, asking the configured DNS servers (or SERVER). Exit status 1 if the
//! name does not resolve.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write;

use vibe_rt::cli::Io;
use vibe_rt::net::{self, Ipv4Addr, Resolver, SocketAddr};
use vibe_rt::{Error, process};

vibe_rt::entry!(main);

fn main() -> i32 {
    let mut io = Io::take();
    let args: Vec<&str> = process::args().skip(1).collect();
    let Some(&name) = args.first().filter(|a| !a.starts_with('-')) else {
        let _ = io.err().write_str("usage: host NAME [SERVER[:PORT]]\n");
        return 2;
    };
    let resolver = match args.get(1) {
        Some(s) => {
            let (h, p) = match s.rsplit_once(':') {
                Some((h, p)) => (h, p.parse().ok()),
                None => (*s, Some(53)),
            };
            let (Some(ip), Some(port)) = (Ipv4Addr::parse(h), p) else {
                let _ = writeln!(io.err(), "host: bad server address {s}");
                return 2;
            };
            let _ = writeln!(io.out, "Using domain server:\nAddress: {ip}#{port}\n");
            Resolver::with_servers(vec![SocketAddr::v4(ip, port)])
        }
        None => Resolver::system(),
    };
    match resolver.lookup(name) {
        Ok(l) => {
            let mut owner = name;
            for a in &l.aliases {
                let _ = writeln!(io.out, "{owner} is an alias for {a}.");
                owner = a;
            }
            for a in &l.addrs {
                let _ = writeln!(io.out, "{owner} has address {a}");
            }
            0
        }
        Err(Error::NOT_FOUND) => {
            let _ = writeln!(io.out, "Host {name} not found: 3(NXDOMAIN)");
            1
        }
        Err(e) => {
            let _ = writeln!(io.err(), "host: {name}: {}", net::error_text(e));
            1
        }
    }
}
