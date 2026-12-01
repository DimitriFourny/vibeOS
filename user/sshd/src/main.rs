//! sshd: the SSH server (remote shell). Off by default.
//!
//! ```text
//! sshd                  start if /data/etc/sshd.conf says `enabled = yes`
//! sshd --boot VALUE     init passes the kernel command line's `sshd=VALUE` (on, off, PORT)
//! sshd --port N         start on port N whatever the file says (tests)
//! ```
//!
//! The protocol is the pure library `vibe-ssh` (its docs hold the threat model and what is
//! deliberately absent); this program is the glue: one thread, one wait set over the
//! listener, the connections and their programs, no polling. It refuses to start without an
//! entropy source (fail closed: host and session keys need it) or without a writable
//! `/data` for a first host key.
//!
//! Files: `/data/etc/ssh/host_ed25519_key` (+ `.pub`), `/data/etc/ssh/authorized_keys`
//! (OpenSSH format, `ssh-ed25519` lines only; re-read at each connection, so adding a key
//! needs no restart). A client gets `/bin/sh` (interactive with a pty, `sh -c COMMAND` for
//! `exec`) without the root resource: no `poweroff`, no `kill` of other users' programs from
//! a remote shell.
//!
//! Limits: [`MAX_CONNECTIONS`] connections, at most [`MAX_UNAUTHENTICATED`] of them still
//! authenticating (more wait in the listen backlog), 2 sessions per connection; every
//! connection must authenticate within 30 s.

#![no_std]
#![no_main]

extern crate alloc;

mod conn;
mod hostkey;

use alloc::rc::Rc;
use alloc::vec::Vec;

use vibe_rt::abi::{limits, signals};
use vibe_rt::handle::{wait_item, wait_many};
use vibe_rt::net::{Ipv4Addr, SocketAddr, TcpListener};
use vibe_rt::random::{self, OsRng};
use vibe_rt::time::Instant;
use vibe_rt::{Error, fs, println, process};
use vibe_ssh::conf::{self, SshdConf};
use vibe_ssh::keys::AuthorizedKeys;
use vibe_ssh::{Config, Limits, Server};

use conn::Conn;

vibe_rt::entry!(main);

pub const AUTHORIZED_KEYS: &str = "/data/etc/ssh/authorized_keys";
const MAX_CONNECTIONS: usize = 6;
const MAX_UNAUTHENTICATED: usize = 3;
/// Largest `authorized_keys` read.
const AUTHORIZED_KEYS_MAX: u64 = 64 * 1024;

// Every item fits one wait: the listener, and per connection its socket and per channel
// the program, its output, its control channel and its input.
const WAIT_ITEMS: usize = 1 + MAX_CONNECTIONS * (1 + 2 * 4);
const _: () = assert!(WAIT_ITEMS <= limits::WAIT_MANY_MAX);

fn settings(args: &[&str]) -> Result<SshdConf, alloc::string::String> {
    let mut c = SshdConf::default();
    match fs::read(conf::PATH) {
        Ok(b) if b.len() > conf::MAX_LEN => {
            return Err(alloc::format!("{}: too large", conf::PATH));
        }
        Ok(b) => {
            let text = core::str::from_utf8(&b)
                .map_err(|_| alloc::format!("{}: not UTF-8", conf::PATH))?;
            c.apply_file(text)
                .map_err(|e| alloc::format!("{}: {}", conf::PATH, e))?;
        }
        Err(Error::NOT_FOUND) => {}
        Err(e) => return Err(alloc::format!("{}: {:?}", conf::PATH, e)),
    }
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match *a {
            "--boot" => c
                .apply_boot(it.next().copied().unwrap_or(""))
                .map_err(|e| alloc::format!("{e}"))?,
            "--port" => {
                let p = it
                    .next()
                    .and_then(|v| v.parse::<u16>().ok())
                    .filter(|&p| p != 0);
                c.port = p.ok_or("--port needs 1..65535")?;
                c.enabled = true;
            }
            other => return Err(alloc::format!("unknown argument '{other}'")),
        }
    }
    Ok(c)
}

/// The keys allowed in, read for each new connection (bounded; skipped lines reported).
fn authorized_keys(verbose: bool) -> AuthorizedKeys {
    let text = match fs::metadata(AUTHORIZED_KEYS) {
        Ok(m) if m.len() > AUTHORIZED_KEYS_MAX => {
            println!("sshd: {} is larger than 64 KiB: ignored", AUTHORIZED_KEYS);
            return AuthorizedKeys::default();
        }
        Ok(_) => fs::read(AUTHORIZED_KEYS).unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    let (keys, skipped) = AuthorizedKeys::parse(&alloc::string::String::from_utf8_lossy(&text));
    if verbose {
        for (line, why) in skipped {
            println!("sshd: {} line {}: ignored ({})", AUTHORIZED_KEYS, line, why);
        }
        if keys.is_empty() {
            println!(
                "sshd: no authorized keys in {}: nobody can log in",
                AUTHORIZED_KEYS
            );
        }
    }
    keys
}

fn main() -> i32 {
    let argv: Vec<&str> = process::args().skip(1).collect();
    let cfg = match settings(&argv) {
        Ok(c) => c,
        Err(e) => {
            println!("sshd: {e}; not started");
            return 2;
        }
    };
    if !cfg.enabled {
        println!("sshd: disabled");
        return 0;
    }
    if !random::available() {
        println!(
            "sshd: no entropy source: refusing to start (host and session keys need random bytes)"
        );
        return 1;
    }
    let host = match hostkey::load_or_create() {
        Ok(k) => Rc::new(k),
        Err(e) => {
            println!("sshd: {e}; not started");
            return 1;
        }
    };
    let listener = match TcpListener::bind(SocketAddr::v4(Ipv4Addr::UNSPECIFIED, cfg.port)) {
        Ok(l) => l,
        Err(e) => {
            println!("sshd: cannot listen on port {}: {:?}", cfg.port, e);
            return 1;
        }
    };
    authorized_keys(true);
    println!(
        "sshd: listening on port {}, host key {}",
        cfg.port,
        host.fingerprint()
    );

    let limits = Limits::default();
    let mut conns: Vec<Conn> = Vec::new();
    let mut next_id = 1u32;
    let mut items = Vec::with_capacity(limits::WAIT_MANY_MAX);
    loop {
        for c in conns.iter_mut() {
            c.step();
        }
        conns.retain(|c| !c.is_dead());
        // Accept while there is room (the rest waits in the backlog).
        loop {
            let unauth = conns.iter().filter(|c| !c.is_authenticated()).count();
            if conns.len() >= MAX_CONNECTIONS || unauth >= MAX_UNAUTHENTICATED {
                break;
            }
            match listener.accept_deadline(Some(Instant::from_nanos(0))) {
                Ok((sock, peer)) => {
                    let sc = Config {
                        authorized_keys: authorized_keys(false),
                        limits,
                    };
                    let srv = Server::new(host.clone(), sc, OsRng, conn::now_ms());
                    let mut c = Conn::new(next_id, sock, peer, srv, limits.max_channels);
                    next_id = next_id.wrapping_add(1);
                    c.step();
                    conns.push(c);
                }
                Err(Error::SHOULD_WAIT) => break,
                Err(e) => {
                    println!("sshd: accept: {:?}", e);
                    break;
                }
            }
        }
        items.clear();
        let full = conns.len() >= MAX_CONNECTIONS
            || conns.iter().filter(|c| !c.is_authenticated()).count() >= MAX_UNAUTHENTICATED;
        if !full {
            items.push(wait_item(&listener, signals::READABLE));
        }
        let mut deadline: Option<Instant> = None;
        for c in conns.iter_mut() {
            c.wait_items(&mut items);
            if let Some(d) = c.deadline() {
                deadline = Some(deadline.map_or(d, |x| x.min(d)));
            }
        }
        if items.is_empty() && deadline.is_none() {
            // Full and nothing to do cannot happen (every connection has a deadline before
            // authentication); be safe anyway.
            deadline = Some(Instant::after(vibe_rt::time::Duration::from_secs(1)));
        }
        match wait_many(&mut items, deadline) {
            Ok(_) | Err(Error::TIMED_OUT) => {}
            Err(e) => {
                println!("sshd: wait: {:?}", e);
                return 1;
            }
        }
    }
}
