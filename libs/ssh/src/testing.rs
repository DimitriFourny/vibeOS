//! Test support (feature `testing`, or this crate's own tests): an in-memory session between a
//! [`Server`] and the test [`Client`] in one thread, and what must not be found in its dead
//! stack afterwards. The target suite (`user/tests`) runs the same check on the target's own
//! code generation. Nothing here is used by the library itself.
//!
//! The secrets are learned without a hook in the protocol code: both sides draw their
//! ephemeral X25519 keys from a [`RecordingRng`] (the only 32-byte draws), the shared secret
//! follows from the two ephemeral keys, and the direction keys from it, the exchange hashes
//! (public) and [`kex::derive`]. All of it is computed after the dead stack was copied.

use core::sync::atomic::{AtomicUsize, Ordering};

use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;

use vibe_crypto::rand::CryptoRng;
use vibe_crypto::x25519;
use vibe_crypto::zeroize::Zeroize;

use crate::client::{Client, ClientEvent};
use crate::error::{Error, Result};
use crate::kex;
use crate::keys::{AuthorizedKeys, HostKey};
use crate::server::{Config, Event, Limits, Server};

/// Calls of [`kex::scrub_exchange`] (the server's and the client's key-exchange steps).
pub static EXCHANGE_SCRUBS: AtomicUsize = AtomicUsize::new(0);
/// Key-exchange temporaries (the derived keys and the shared secret's encoding) checked to be
/// all zero right after their erasure, and those found not erased (must stay 0).
pub static ERASURES_CHECKED: AtomicUsize = AtomicUsize::new(0);
pub static ERASURES_MISSED: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn note_erased(bufs: &[&[u8]]) {
    for b in bufs {
        ERASURES_CHECKED.fetch_add(1, Ordering::Relaxed);
        if b.iter().any(|&x| x != 0) {
            ERASURES_MISSED.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// What `n` complete key exchanges between a [`Server`] and the test [`Client`] add to
/// [`EXCHANGE_SCRUBS`] and [`ERASURES_CHECKED`]: three scrubs each (the server's reply step,
/// the client's start and its reply step) and, on each side, `K1` and `K2` of both direction
/// keys plus the two keys and the secret's encoding (seven).
pub fn exchange_counts(n: usize) -> (usize, usize) {
    (3 * n, 14 * n)
}

/// Deterministic randomness (splitmix64, not cryptographic) that appends every 32-byte draw
/// to a shared heap buffer: the ephemeral X25519 keys, in order. Draws are copied straight to
/// the heap, never through a stack array.
pub struct RecordingRng {
    state: u64,
    pub draws: Rc<RefCell<Vec<u8>>>,
}

impl RecordingRng {
    pub fn new(seed: u64) -> RecordingRng {
        RecordingRng {
            state: seed,
            draws: Rc::new(RefCell::new(Vec::new())),
        }
    }
}

impl CryptoRng for RecordingRng {
    fn fill_bytes(&mut self, out: &mut [u8]) {
        for c in out.chunks_mut(8) {
            self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^= z >> 31;
            for (o, b) in c.iter_mut().zip(z.to_le_bytes()) {
                *o = b;
            }
        }
        if out.len() == 32 {
            self.draws.borrow_mut().extend_from_slice(out);
        }
    }
}

/// What a session leaves for the needles: both sides' ephemeral keys (32 bytes each, one per
/// exchange, in order) and the exchange hashes (the first is the session id).
pub struct SessionRecord {
    pub server_ephemeral: Vec<u8>,
    pub client_ephemeral: Vec<u8>,
    pub hashes: Vec<[u8; 32]>,
    /// Channel bytes delivered each way.
    pub up: usize,
    pub down: usize,
}

struct Link {
    s: Server<RecordingRng>,
    c: Client<RecordingRng>,
    remote: Option<u32>,
    channel: Option<u32>,
    hashes: Vec<[u8; 32]>,
    up: usize,
    down: usize,
}

impl Link {
    fn poll_server(&mut self) -> Result<()> {
        loop {
            match self.s.poll(0)? {
                Some(Event::Data { channel, data }) => {
                    let n = data.len();
                    self.up += n;
                    self.s.channel_consumed(channel, n)?;
                }
                Some(Event::Start { channel }) => self.channel = Some(channel),
                Some(_) => {}
                None => return Ok(()),
            }
        }
    }

    fn feed_server(&mut self, mut bytes: &[u8]) -> Result<()> {
        loop {
            self.poll_server()?;
            if bytes.is_empty() {
                return Ok(());
            }
            let space = self.s.input_space();
            if space.is_empty() {
                return Ok(());
            }
            let n = space.len().min(bytes.len());
            space[..n].copy_from_slice(&bytes[..n]);
            self.s.input_filled(n);
            bytes = &bytes[n..];
        }
    }

    /// Moves bytes both ways until nothing moves; notes each finished exchange's hash.
    fn pump(&mut self) -> Result<()> {
        for _ in 0..10_000 {
            let to_server = self.c.take_output();
            let mut moved = !to_server.is_empty();
            self.feed_server(&to_server)?;
            let out = self.s.output().to_vec();
            if !out.is_empty() {
                moved = true;
                self.s.output_sent(out.len());
                self.c.input(&out)?;
            }
            for e in self.c.take_events() {
                match e {
                    ClientEvent::KexDone(_) => {
                        let h = self
                            .s
                            .last_exchange_hash()
                            .ok_or(Error::kex("no exchange hash"))?;
                        self.hashes.push(h);
                    }
                    ClientEvent::Opened { remote, .. } => self.remote = Some(remote),
                    ClientEvent::Data(_, d) => self.down += d.len(),
                    _ => {}
                }
            }
            if !moved {
                return Ok(());
            }
        }
        Err(Error::proto("pump did not settle"))
    }

    /// `n` chunks of channel data each way (the client's only outside a key exchange).
    fn data(&mut self, n: usize, size: usize) -> Result<()> {
        let (Some(remote), Some(ch)) = (self.remote, self.channel) else {
            return Err(Error::proto("no channel"));
        };
        for i in 0..n {
            let d = vec![i as u8 ^ 0x5a; size];
            if !self.c.in_kex() {
                self.c.data(remote, &d)?;
            }
            let room = self.s.channel_room(ch).min(d.len());
            self.s.channel_send(ch, &d[..room])?;
            self.pump()?;
        }
        Ok(())
    }
}

/// The phases of a [`Session`], in order: after each, the dead stack is checked.
pub const PHASES: [&str; 7] = [
    "initial key exchange",
    "authentication and channel open",
    "channel data both ways",
    "client-initiated re-key",
    "more channel data",
    "server-initiated re-keys",
    "end of the session",
];

/// One whole session in memory, in this thread, run phase by phase ([`PHASES`]): the
/// initial exchange, authentication with a user key, a session channel with data both ways,
/// a client-initiated re-key, more data, server-initiated re-keys (a small byte limit), and
/// the end (everything dropped). The server, the client and their buffers live on the heap;
/// each [`Session::phase`] runs out of line, so the dead stack below its caller holds what
/// the phase left.
pub struct Session {
    link: Option<Box<Link>>,
    user: HostKey,
    server_draws: Rc<RefCell<Vec<u8>>>,
    client_draws: Rc<RefCell<Vec<u8>>>,
    hashes: Vec<[u8; 32]>,
    up: usize,
    down: usize,
}

impl Session {
    #[inline(never)]
    pub fn new() -> Session {
        let host = Rc::new(HostKey::from_seed(&[0x11; 32]));
        let user = HostKey::from_seed(&[0x22; 32]);
        let cfg = Config {
            authorized_keys: AuthorizedKeys::from_keys(vec![*user.public()]).into(),
            limits: Limits {
                rekey_bytes: 150_000,
                ..Limits::default()
            },
        };
        let (srng, crng) = (RecordingRng::new(1), RecordingRng::new(2));
        let (server_draws, client_draws) = (srng.draws.clone(), crng.draws.clone());
        let link = Box::new(Link {
            s: Server::new(host, cfg, srng, 0),
            c: Client::new(crng),
            remote: None,
            channel: None,
            hashes: Vec::new(),
            up: 0,
            down: 0,
        });
        Session {
            link: Some(link),
            user,
            server_draws,
            client_draws,
            hashes: Vec::new(),
            up: 0,
            down: 0,
        }
    }

    /// Runs phase `i` of [`PHASES`].
    #[inline(never)]
    pub fn phase(&mut self, i: usize) -> Result<()> {
        let r = self.phase_inner(i);
        if let Some(l) = &mut self.link {
            self.hashes.clone_from(&l.hashes);
            (self.up, self.down) = (l.up, l.down);
        }
        r
    }

    fn phase_inner(&mut self, i: usize) -> Result<()> {
        let Some(l) = &mut self.link else {
            return Err(Error::Closed("session ended"));
        };
        let exchanges = l.hashes.len();
        match i {
            0 => {
                l.pump()?;
                if l.hashes.len() != 1 {
                    return Err(Error::kex("initial exchange did not finish"));
                }
            }
            1 => {
                l.c.service_request(b"ssh-userauth")?;
                l.pump()?;
                l.c.userauth_request("vibe", &self.user, true)?;
                l.pump()?;
                if !l.s.is_authenticated() {
                    return Err(Error::proto("not authenticated"));
                }
                l.c.open_session(1 << 20, 32768)?;
                l.pump()?;
                let remote = l.remote.ok_or(Error::proto("channel not opened"))?;
                l.c.exec(remote, "cat")?;
                l.pump()?;
            }
            2 | 4 => l.data(4, 3000)?,
            3 => {
                l.c.start_kex()?;
                l.pump()?;
                if l.hashes.len() != exchanges + 1 {
                    return Err(Error::kex("re-key did not finish"));
                }
            }
            5 => {
                // Past the server's byte limit: it starts the next exchanges itself.
                while l.hashes.len() < exchanges + 2 && l.down < 1 << 20 {
                    l.data(1, 30_000)?;
                }
                if l.hashes.len() < exchanges + 2 {
                    return Err(Error::kex("no server-initiated re-key"));
                }
            }
            6 => self.link = None,
            _ => return Err(Error::proto("no such phase")),
        }
        Ok(())
    }

    /// What the needles are made from: valid after any phase.
    pub fn record(&self) -> SessionRecord {
        SessionRecord {
            server_ephemeral: self.server_draws.borrow().clone(),
            client_ephemeral: self.client_draws.borrow().clone(),
            hashes: self.hashes.clone(),
            up: self.up,
            down: self.down,
        }
    }
}

impl Default for Session {
    fn default() -> Session {
        Session::new()
    }
}

/// A needle: what it is, the exchange it belongs to, and the bytes.
pub struct Needle {
    pub what: &'static str,
    pub exchange: usize,
    pub bytes: Vec<u8>,
}

/// What must not be found in dead stack after any phase of a [`Session`]: per exchange, both ephemeral
/// private keys and the shared secret (whole, and their middle 16 bytes, which clamping
/// leaves alone), and both 64-byte direction keys (each 32-byte half, each 16-byte quarter,
/// and two 16-byte windows straddling the quarters).
pub fn session_needles(rec: &SessionRecord) -> Result<Vec<Needle>> {
    let n = rec.hashes.len();
    if n == 0 || rec.server_ephemeral.len() != 32 * n || rec.client_ephemeral.len() != 32 * n {
        return Err(Error::proto("record does not match the exchanges"));
    }
    let sid = rec.hashes[0];
    let mut out = Vec::new();
    let mut push = |what, exchange, b: &[u8]| {
        out.push(Needle {
            what,
            exchange,
            bytes: b.to_vec(),
        })
    };
    for (i, h) in rec.hashes.iter().enumerate() {
        let es: [u8; 32] = rec.server_ephemeral[32 * i..32 * (i + 1)]
            .try_into()
            .unwrap();
        let ec: [u8; 32] = rec.client_ephemeral[32 * i..32 * (i + 1)]
            .try_into()
            .unwrap();
        let mut k =
            x25519::x25519_unchecked(&es, &x25519::x25519_unchecked(&ec, &x25519::BASEPOINT));
        let mut buf = [0u8; 37];
        let km = crate::wire::mpint32(&k, &mut buf);
        let (mut c2s, mut s2c) = ([0u8; 64], [0u8; 64]);
        kex::derive(km, h, b'C', &sid, &mut c2s);
        kex::derive(km, h, b'D', &sid, &mut s2c);
        for (what, s) in [
            ("server ephemeral key", &es),
            ("client ephemeral key", &ec),
            ("shared secret", &k),
        ] {
            push(what, i, &s[..]);
            push(what, i, &s[8..24]);
        }
        for (what, key) in [
            ("client-to-server key", &c2s),
            ("server-to-client key", &s2c),
        ] {
            for r in [0..32, 32..64, 0..16, 16..32, 32..48, 48..64, 8..24, 40..56] {
                push(what, i, &key[r]);
            }
        }
        k.zeroize();
        buf.zeroize();
    }
    Ok(out)
}

/// The needles found in `dead` (a copy of dead stack): `(needle index, offset in dead)`.
pub fn find_needles(needles: &[Needle], dead: &[u8]) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    for (i, n) in needles.iter().enumerate() {
        for (at, w) in dead.windows(n.bytes.len()).enumerate() {
            if w == &n.bytes[..] {
                found.push((i, at));
            }
        }
    }
    found
}

/// The transport's key slots on their own: in each direction a switch needs a staged key and
/// erases the key it replaces (the freed slot is unkeyed), and the second key is the one in
/// use. The heap slot is outside the dead-stack checks, so this is how its erasure is pinned
/// on the target (`transport`'s unit test does the same on the host).
pub fn key_switch_erases_old_key() -> bool {
    use crate::transport::{Receiver, Sender};
    let (mut tx, mut rx) = (Sender::new(), Receiver::new());
    if tx.switch_key().is_ok() || rx.switch_key().is_ok() {
        return false;
    }
    for k in [[1u8; 64], [2u8; 64]] {
        tx.stage_key(&k);
        rx.stage_key(&k);
        if !(tx.has_staged_key() && rx.has_staged_key()) {
            return false;
        }
        if tx.switch_key().is_err() || rx.switch_key().is_err() {
            return false;
        }
        if tx.has_staged_key() || rx.has_staged_key() || !(tx.encrypted() && rx.encrypted()) {
            return false;
        }
    }
    rx.set_max_len(crate::transport::MAX_PACKET);
    if tx.send(&[b"hello"]).is_err() {
        return false;
    }
    let wire = tx.pending().to_vec();
    let sp = rx.space();
    if sp.len() < wire.len() {
        return false;
    }
    sp[..wire.len()].copy_from_slice(&wire);
    rx.filled(wire.len());
    match rx.next_packet() {
        Ok(Some(r)) => rx.buf[r] == *b"hello",
        _ => false,
    }
}
