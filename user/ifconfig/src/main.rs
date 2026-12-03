//! ifconfig: the network interface — link, MAC, address, gateway, DNS, DHCP lease, counters.
//!
//! `ifconfig` shows everything. Changing the configuration needs the root resource
//! (`NET_CONFIGURE` requires `MANAGE`), which only init holds: `ifconfig eth0 ADDR/PREFIX
//! [GATEWAY [DNS]]`, `ifconfig eth0 dhcp`, `ifconfig eth0 up|down` work only when a resource
//! handle was passed at startup (the shell does not pass its own to programs).

#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use core::fmt::Write;

use vibe_rt::abi::obj;
use vibe_rt::cli::Io;
use vibe_rt::net::{self, Ipv4Addr};
use vibe_rt::process;

vibe_rt::entry!(main);

struct Bytes(u64);

impl core::fmt::Display for Bytes {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let b = self.0;
        if b < 1024 {
            write!(f, "{b} B")
        } else if b < 1024 * 1024 {
            write!(f, "{}.{} KiB", b / 1024, b % 1024 * 10 / 1024)
        } else {
            let m = b * 10 / (1024 * 1024);
            write!(f, "{}.{} MiB", m / 10, m % 10)
        }
    }
}

fn mask(prefix: u8) -> Ipv4Addr {
    let m = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix.min(32) as u32)
    };
    Ipv4Addr(m.to_be_bytes())
}

fn show(io: &mut Io) -> i32 {
    let i = match net::interface() {
        Ok(i) => i,
        Err(e) => {
            let _ = writeln!(io.err(), "ifconfig: {}", net::error_text(e));
            return 1;
        }
    };
    let o = &mut io.out;
    if i.present {
        let mut flags = Vec::new();
        if i.link_up {
            flags.push("UP");
            flags.push("RUNNING");
        } else {
            flags.push("DOWN");
        }
        if i.dhcp.is_some() {
            flags.push("DHCP");
        }
        let _ = writeln!(o, "eth0: flags=<{}>  mtu {}", flags.join(","), i.mtu);
        match i.addr {
            Some((a, p)) => {
                let m = mask(p);
                let b =
                    Ipv4Addr((u32::from_be_bytes(a.0) | !u32::from_be_bytes(m.0)).to_be_bytes());
                let _ = writeln!(o, "        inet {a}/{p}  netmask {m}  broadcast {b}");
            }
            None => {
                let _ = writeln!(o, "        inet (none)");
            }
        }
        let m = i.mac;
        let _ = writeln!(
            o,
            "        ether {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            m[0], m[1], m[2], m[3], m[4], m[5]
        );
        let _ = write!(o, "        gateway ");
        match i.gateway {
            Some(g) => {
                let _ = write!(o, "{g}");
            }
            None => {
                let _ = write!(o, "(none)");
            }
        }
        let _ = write!(o, "  dns");
        if i.dns.is_empty() {
            let _ = write!(o, " (none)");
        }
        for d in &i.dns {
            let _ = write!(o, " {d}");
        }
        let _ = writeln!(o);
        match i.dhcp {
            Some(state) if i.lease_secs > 0 => {
                let r = i.lease_remaining.as_secs();
                let _ = writeln!(
                    o,
                    "        dhcp {state}, lease {} s, {}h{:02}m left",
                    i.lease_secs,
                    r / 3600,
                    r / 60 % 60
                );
            }
            Some(state) => {
                let _ = writeln!(o, "        dhcp {state}");
            }
            None => {
                let _ = writeln!(o, "        static configuration");
            }
        }
        let r = &i.raw;
        let _ = writeln!(
            o,
            "        RX packets {}  bytes {} ({})  dropped {}",
            r.rx_packets,
            r.rx_bytes,
            Bytes(r.rx_bytes),
            r.rx_dropped
        );
        let _ = writeln!(
            o,
            "        TX packets {}  bytes {} ({})  dropped {}",
            r.tx_packets,
            r.tx_bytes,
            Bytes(r.tx_bytes),
            r.tx_dropped
        );
        let _ = writeln!(
            o,
            "        sockets {}  tcp {}  buffers {}  retransmits {}",
            r.sockets,
            r.tcp_connections,
            Bytes(r.buffer_bytes),
            r.tcp_retransmits
        );
    } else if i.disabled {
        let _ = writeln!(o, "eth0: disabled (net=off)");
    } else {
        let _ = writeln!(o, "eth0: no network device");
    }
    let _ = writeln!(o, "lo: flags=<UP,LOOPBACK>\n        inet 127.0.0.1/8");
    0
}

fn configure(io: &mut Io, args: &[&str]) -> i32 {
    let Some(res) = process::take_startup_handle_of_type(obj::RESOURCE) else {
        let _ = writeln!(
            io.err(),
            "ifconfig: changing the configuration needs the root resource, which is not \
             passed to shell programs (configure with ip=ADDR/PREFIX,GATEWAY[,DNS] on the \
             kernel command line)"
        );
        return 1;
    };
    let r = match args {
        ["dhcp"] => net::configure(&res, true, None, None, &[]),
        ["up"] => net::set_link(&res, true),
        ["down"] => net::set_link(&res, false),
        [cidr, rest @ ..] => {
            let Some((a, p)) = cidr.split_once('/') else {
                let _ = writeln!(io.err(), "ifconfig: expected ADDR/PREFIX");
                return 2;
            };
            let (Some(a), Ok(p)) = (Ipv4Addr::parse(a), p.parse::<u8>()) else {
                let _ = writeln!(io.err(), "ifconfig: bad address {cidr}");
                return 2;
            };
            let gw = rest.first().and_then(|g| Ipv4Addr::parse(g));
            let dns: Vec<Ipv4Addr> = rest
                .iter()
                .skip(1)
                .filter_map(|d| Ipv4Addr::parse(d))
                .collect();
            net::configure(&res, false, Some((a, p)), gw, &dns)
        }
        [] => return show(io),
    };
    match r {
        Ok(()) => 0,
        Err(e) => {
            let _ = writeln!(io.err(), "ifconfig: {}", net::error_text(e));
            1
        }
    }
}

fn main() -> i32 {
    let mut io = Io::take();
    let args: Vec<&str> = process::args().skip(1).collect();
    match args.as_slice() {
        [] | ["-a"] | ["eth0"] => show(&mut io),
        ["eth0", rest @ ..] => configure(&mut io, rest),
        _ => {
            let _ = io.err().write_str(
                "usage: ifconfig [eth0 [ADDR/PREFIX [GATEWAY [DNS]] | dhcp | up | down]]\n",
            );
            2
        }
    }
}
