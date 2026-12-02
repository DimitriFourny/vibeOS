//! Host tests: a [`Pair`] (server + test client, bytes moved in memory) for the protocol
//! paths, the forbidden ones above all; [`fuzz`] for mutated streams; [`interop`] against
//! the host's OpenSSH client (ignored by default).

mod fuzz;
mod interop;
mod paths;
#[cfg(target_arch = "aarch64")]
mod residue;
mod review;

use std::rc::Rc;
use std::vec::Vec;

use vibe_crypto::rand::CryptoRng;

use crate::client::{Client, ClientEvent};
use crate::error::Error;
use crate::keys::{AuthorizedKeys, HostKey};
use crate::server::{Config, Event, Limits, Server, Signal, WinSize};

/// splitmix64: deterministic test randomness (not cryptographic).
#[derive(Clone)]
pub struct TestRng(pub u64);

impl TestRng {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

impl CryptoRng for TestRng {
    fn fill_bytes(&mut self, out: &mut [u8]) {
        for c in out.chunks_mut(8) {
            let v = self.next().to_le_bytes();
            c.copy_from_slice(&v[..c.len()]);
        }
    }
}

/// Server events, owned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Got {
    Authenticated([u8; 32]),
    AuthRejected(Option<[u8; 32]>),
    Start(u32),
    Data(u32, Vec<u8>),
    WindowChange(u32, WinSize),
    Signal(u32, Signal),
    Eof(u32),
    Closed(u32),
}

pub fn own(e: Event<'_>) -> Got {
    match e {
        Event::Authenticated { key, .. } => Got::Authenticated(key),
        Event::AuthRejected { key, .. } => Got::AuthRejected(key),
        Event::Start { channel } => Got::Start(channel),
        Event::Data { channel, data } => Got::Data(channel, data.to_vec()),
        Event::WindowChange { channel, size } => Got::WindowChange(channel, size),
        Event::Signal { channel, signal } => Got::Signal(channel, signal),
        Event::Eof { channel } => Got::Eof(channel),
        Event::Closed { channel } => Got::Closed(channel),
    }
}

pub fn host_key() -> Rc<HostKey> {
    Rc::new(HostKey::from_seed(&[0x11; 32]))
}

pub fn user_key() -> HostKey {
    HostKey::from_seed(&[0x22; 32])
}

pub fn stranger_key() -> HostKey {
    HostKey::from_seed(&[0x33; 32])
}

pub struct Pair {
    pub s: Server<TestRng>,
    pub c: Client<TestRng>,
    pub now: u64,
    /// Server events not yet looked at.
    pub got: Vec<Got>,
    /// The server's first error, if any.
    pub err: Option<Error>,
    /// Acknowledge data events at once (the glue delivered them).
    pub auto_consume: bool,
    /// Move server output to the client.
    pub client_reads: bool,
}

impl Pair {
    pub fn new(limits: Limits) -> Pair {
        Pair::with_seeds(limits, 1, 2)
    }

    pub fn with_seeds(limits: Limits, s: u64, c: u64) -> Pair {
        let cfg = Config {
            authorized_keys: AuthorizedKeys::from_keys(std::vec![*user_key().public()]).into(),
            limits,
        };
        Pair {
            s: Server::new(host_key(), cfg, TestRng(s), 0),
            c: Client::new(TestRng(c)),
            now: 0,
            got: Vec::new(),
            err: None,
            auto_consume: true,
            client_reads: true,
        }
    }

    /// Feeds `bytes` to the server and polls it; returns false once it failed.
    pub fn feed_server(&mut self, mut bytes: &[u8]) -> bool {
        loop {
            self.poll_server();
            if self.err.is_some() {
                return false;
            }
            if bytes.is_empty() {
                return true;
            }
            let space = self.s.input_space();
            if space.is_empty() {
                // Output backlog (client not reading) or a packet pending: stop here.
                return true;
            }
            let n = space.len().min(bytes.len());
            space[..n].copy_from_slice(&bytes[..n]);
            self.s.input_filled(n);
            bytes = &bytes[n..];
        }
    }

    pub fn poll_server(&mut self) {
        while self.err.is_none() {
            match self.s.poll(self.now) {
                Ok(Some(e)) => {
                    let g = own(e);
                    if let Got::Data(ch, d) = &g
                        && self.auto_consume
                    {
                        let (ch, n) = (*ch, d.len());
                        if let Err(e) = self.s.channel_consumed(ch, n) {
                            self.err = Some(e);
                        }
                    }
                    self.got.push(g);
                }
                Ok(None) => break,
                Err(e) => self.err = Some(e),
            }
        }
    }

    /// Moves bytes both ways until nothing moves. Returns false once the server failed.
    pub fn pump(&mut self) -> bool {
        for _ in 0..10_000 {
            let to_server = self.c.take_output();
            let mut moved = !to_server.is_empty();
            let ok = self.feed_server(&to_server);
            if self.client_reads {
                let out = self.s.output().to_vec();
                if !out.is_empty() {
                    moved = true;
                    self.s.output_sent(out.len());
                    self.c
                        .input(&out)
                        .expect("client accepts the server's bytes");
                }
            }
            if !ok {
                return false;
            }
            if !moved {
                return true;
            }
        }
        panic!("pump did not settle");
    }

    pub fn take(&mut self) -> Vec<Got> {
        std::mem::take(&mut self.got)
    }

    /// Key exchange, service, authentication with the authorized key.
    pub fn login(&mut self) {
        assert!(self.pump(), "{:?}", self.err);
        let ev = self.c.take_events();
        assert!(
            matches!(ev[0], ClientEvent::KexDone(h) if h == *host_key().public()),
            "{ev:?}"
        );
        assert!(ev.contains(&ClientEvent::ExtInfo));
        self.c.service_request(b"ssh-userauth").unwrap();
        assert!(self.pump());
        assert_eq!(self.c.take_events(), [ClientEvent::ServiceAccept]);
        self.c.userauth_request("vibe", &user_key(), true).unwrap();
        assert!(self.pump());
        assert_eq!(self.c.take_events(), [ClientEvent::AuthSuccess]);
        assert_eq!(self.take(), [Got::Authenticated(*user_key().public())]);
        assert!(self.s.is_authenticated());
    }

    /// Opens a session and starts `cmd` (or a shell); returns the server's channel id.
    pub fn start(&mut self, cmd: Option<&str>) -> u32 {
        let local = self.c.open_session(1 << 20, 32768).unwrap();
        assert!(self.pump());
        let ev = self.c.take_events();
        let ClientEvent::Opened { local: l, remote } = ev[0] else {
            panic!("{ev:?}");
        };
        assert_eq!(l, local);
        match cmd {
            Some(c) => self.c.exec(remote, c).unwrap(),
            None => self.c.request(remote, "shell", true, &[]).unwrap(),
        }
        assert!(self.pump());
        assert_eq!(self.c.take_events(), [ClientEvent::Success(local)]);
        assert_eq!(self.take(), [Got::Start(remote)]);
        remote
    }
}
