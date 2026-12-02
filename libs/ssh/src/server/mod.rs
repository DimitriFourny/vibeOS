//! The server state machine: identification, key exchange (initial and re-keys), user
//! authentication, then the connection protocol ([`channel`]).
//!
//! # Driving it
//!
//! ```text
//! let mut s = Server::new(host_key, config, rng, now_ms);
//! loop {
//!     sock.write(s.output()) -> n;  s.output_sent(n);        // when there is output
//!     sock.read(s.input_space()) -> n;  s.input_filled(n);   // when input_space() is not empty
//!     while let Some(ev) = s.poll(now_ms)? { ... }           // events for the glue
//!     s.channel_send(ch, data); s.channel_consumed(ch, n); ... // glue calls
//!     wait for the socket, the programs, or s.deadline()
//! }
//! ```
//!
//! [`Server::poll`] processes at most what is buffered and stops while the output backlog is
//! above [`OUTPUT_LIMIT`] (a client that does not read cannot make us queue replies without
//! bound). Any error is final.
//!
//! # Message rules
//!
//! * Strict key exchange (`kex-strict-*-v00@openssh.com`) is required: during the first
//!   exchange the client may send exactly KEXINIT, KEX_ECDH_INIT, NEWKEYS (or DISCONNECT);
//!   anything else, IGNORE included, ends the connection. Sequence numbers restart at each
//!   NEWKEYS.
//! * During any later exchange, only transport messages (1..=4) and the exchange's own.
//! * SERVICE_REQUEST once, for `ssh-userauth`, after the first exchange; USERAUTH_REQUEST
//!   only after it; connection messages (80 and up) only after authentication; before it,
//!   any other message ends the connection.

pub mod channel;

use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use vibe_crypto::rand::CryptoRng;
use vibe_crypto::x25519;

pub use channel::{LOCAL_MAX_PACKET, LOCAL_WINDOW, MAX_COMMAND, Pty, Signal, WinSize};

use crate::error::{Error, Result, reason};
use crate::kex::{self, Transcript};
use crate::keys::{self, AuthorizedKeys, HostKey};
use crate::msg::*;
use crate::transport::{MAX_PACKET, Receiver, Sender};
use crate::wire::{Reader, put_bool, put_string, put_u32};

/// [`Server::channel_room`] is zero while this much output is queued.
pub const OUTPUT_HIGH: usize = 128 * 1024;
/// [`Server::poll`] processes no input while this much output is queued.
pub const OUTPUT_LIMIT: usize = 192 * 1024;
/// Messages held back during a key exchange (replies, window adjustments: small). A client
/// that makes us hold more is disconnected.
const DEFERRED_MAX: usize = 64 * 1024;

/// Limits and timeouts (milliseconds).
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// From connection to the client's identification line.
    pub version_timeout_ms: u64,
    /// From connection to the end of the first key exchange.
    pub initial_kex_timeout_ms: u64,
    /// From connection to successful authentication (version, key exchange, auth). All three
    /// count from the connection's start: nothing the peer sends extends them.
    pub login_grace_ms: u64,
    /// A re-key must finish within this.
    pub kex_timeout_ms: u64,
    /// Failed authentication attempts before disconnecting.
    pub max_auth_failures: u32,
    /// Session channels open at once.
    pub max_channels: usize,
    /// Re-key after this many bytes in either direction under one key...
    pub rekey_bytes: u64,
    /// ... or this many packets (well before a sequence number can wrap) ...
    pub rekey_packets: u64,
    /// ... or this long.
    pub rekey_interval_ms: u64,
    /// After this long without receiving anything from an authenticated client, ask it for
    /// a sign of life (`keepalive@openssh.com` with want-reply; every client answers, with
    /// success or failure)...
    pub alive_interval_ms: u64,
    /// ... and disconnect when this many such probes in a row got nothing back.
    pub alive_max: u32,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            version_timeout_ms: 5_000,
            initial_kex_timeout_ms: 10_000,
            login_grace_ms: 30_000,
            kex_timeout_ms: 60_000,
            max_auth_failures: 6,
            max_channels: 2,
            rekey_bytes: 1 << 30,
            rekey_packets: 1 << 31,
            rekey_interval_ms: 3_600_000,
            // A vanished client (sleeping laptop, broken link) frees its slot and kills its
            // programs within about 4 minutes, for one small packet per idle minute.
            alive_interval_ms: 60_000,
            alive_max: 3,
        }
    }
}

pub struct Config {
    pub authorized_keys: KeySource,
    pub limits: Limits,
}

/// Where the authorized keys come from.
pub enum KeySource {
    Keys(AuthorizedKeys),
    /// Called once, at the connection's first authentication request (so a connection that
    /// never gets that far costs no file read or key parsing). The glue does the I/O; this
    /// library only calls it.
    Load(alloc::boxed::Box<dyn FnMut() -> AuthorizedKeys>),
}

impl From<AuthorizedKeys> for KeySource {
    fn from(k: AuthorizedKeys) -> KeySource {
        KeySource::Keys(k)
    }
}

/// What the glue must act on. Borrowed data is valid until the next call on the server.
#[derive(Debug, PartialEq, Eq)]
pub enum Event<'a> {
    /// The client proved possession of an authorized key. `user` is the name it gave
    /// (untrusted text, for the log; vibeOS has one user).
    Authenticated {
        user: &'a str,
        key: [u8; 32],
    },
    /// An authentication attempt was refused (`key`: the one offered, if any).
    AuthRejected {
        user: &'a str,
        key: Option<[u8; 32]>,
    },
    /// Start the program of `channel`: [`Server::channel_command`] (`None` = a shell),
    /// [`Server::channel_pty`], [`Server::channel_env`]; the request was granted.
    Start {
        channel: u32,
    },
    /// Input for the program; report what was delivered with [`Server::channel_consumed`].
    Data {
        channel: u32,
        data: &'a [u8],
    },
    WindowChange {
        channel: u32,
        size: WinSize,
    },
    Signal {
        channel: u32,
        signal: Signal,
    },
    /// The client will send no more input.
    Eof {
        channel: u32,
    },
    /// The channel is gone (the client closed it): stop the program.
    Closed {
        channel: u32,
    },
}

/// Internal events: ranges instead of borrows, resolved in [`Server::poll`].
#[derive(Debug)]
pub(crate) enum Ev {
    Authenticated {
        key: [u8; 32],
    },
    AuthRejected {
        key: Option<[u8; 32]>,
    },
    Start {
        channel: u32,
    },
    /// `off` from the start of the payload.
    Data {
        channel: u32,
        off: usize,
        len: usize,
    },
    WindowChange {
        channel: u32,
        size: WinSize,
    },
    Signal {
        channel: u32,
        signal: Signal,
    },
    Eof {
        channel: u32,
    },
    Closed {
        channel: u32,
    },
}

enum Kex {
    /// Current keys in use, no exchange running.
    Idle,
    /// We sent KEXINIT; the client's has not come.
    Sent,
    /// Both KEXINITs are known; waiting for KEX_ECDH_INIT.
    WaitInit,
    /// We sent the reply and NEWKEYS; the client's NEWKEYS switches to the receive key
    /// staged in the transport.
    WaitNewKeys,
}

pub struct Server<R: CryptoRng> {
    rng: R,
    host: Rc<HostKey>,
    cfg: Config,
    pub(crate) rx: Receiver,
    pub(crate) tx: Sender,
    /// The client's identification line, once received.
    v_c: Option<Vec<u8>>,
    kex: Kex,
    our_kexinit: Vec<u8>,
    their_kexinit: Vec<u8>,
    session_id: Option<[u8; 32]>,
    /// The first exchange finished (the client's first NEWKEYS arrived). NEWKEYS travels in
    /// the clear: this proves nothing about the client.
    initial_done: bool,
    /// A packet from the client passed its tag check under the first exchange's keys (in
    /// practice its SERVICE_REQUEST): it holds the shared secret, so it did an X25519.
    keys_proven: bool,
    ext_info: bool,
    service: bool,
    user: String,
    authenticated: bool,
    auth_failures: u32,
    start_ms: u64,
    kex_start_ms: u64,
    keys_ms: u64,
    /// When the last packet arrived, and when the last keep-alive probe went out.
    rx_ms: u64,
    probe_ms: u64,
    /// Probes sent since the client last sent anything.
    probes: u32,
    /// Replies the client still owes us (REQUEST_SUCCESS/FAILURE to our probes).
    replies_due: u32,
    /// Bytes arrived or left since the last poll: the client is alive even while its packets
    /// wait (input processing pauses when the output backlog is full).
    traffic: bool,
    /// The exchange hash of the last key exchange (the first one is the session id).
    last_h: Option<[u8; 32]>,
    /// Connection-layer messages held during a key exchange: `u32 length || payload`.
    deferred: Vec<u8>,
    pub(crate) channels: Vec<Option<channel::Channel>>,
    no_more_sessions: bool,
    pub(crate) error: Option<Error>,
    /// Payload start of the packet the last event borrows from.
    payload_at: usize,
}

impl<R: CryptoRng> Server<R> {
    /// A server for one accepted connection; queues our identification line and KEXINIT.
    pub fn new(host: Rc<HostKey>, cfg: Config, rng: R, now_ms: u64) -> Server<R> {
        let channels = (0..cfg.limits.max_channels.max(1)).map(|_| None).collect();
        let mut s = Server {
            rng,
            host,
            cfg,
            rx: Receiver::new(),
            tx: Sender::new(),
            v_c: None,
            kex: Kex::Idle,
            our_kexinit: Vec::new(),
            their_kexinit: Vec::new(),
            session_id: None,
            initial_done: false,
            keys_proven: false,
            ext_info: false,
            service: false,
            user: String::new(),
            authenticated: false,
            auth_failures: 0,
            start_ms: now_ms,
            kex_start_ms: now_ms,
            keys_ms: now_ms,
            rx_ms: now_ms,
            probe_ms: now_ms,
            probes: 0,
            replies_due: 0,
            traffic: false,
            last_h: None,
            deferred: Vec::new(),
            channels,
            no_more_sessions: false,
            error: None,
            payload_at: 0,
        };
        s.tx.raw(SERVER_VERSION);
        s.tx.raw(b"\r\n");
        match s.send_kexinit(now_ms) {
            Ok(()) => s.kex = Kex::Sent,
            Err(e) => s.error = Some(e),
        }
        s
    }

    // ---- I/O -------------------------------------------------------------------------

    /// Where to read socket bytes into; empty when the server wants no input now (a packet
    /// waits to be processed, or the connection failed).
    pub fn input_space(&mut self) -> &mut [u8] {
        if self.error.is_some() {
            return &mut [];
        }
        self.rx.space()
    }

    pub fn input_filled(&mut self, n: usize) {
        self.rx.filled(n);
        self.traffic |= n > 0;
    }

    /// Bytes to write to the socket.
    pub fn output(&self) -> &[u8] {
        self.tx.pending()
    }

    pub fn output_sent(&mut self, n: usize) {
        self.traffic |= n > 0;
        self.tx.sent(n);
        self.tx.shrink();
    }

    /// The connection failed (or [`Server::close`] was called): flush [`Server::output`]
    /// if possible, then drop it.
    pub fn error(&self) -> Option<Error> {
        self.error
    }

    pub fn is_authenticated(&self) -> bool {
        self.authenticated
    }

    /// How far the connection got (for [`crate::admit`]).
    pub fn progress(&self) -> crate::admit::Progress {
        use crate::admit::Progress;
        if self.authenticated {
            Progress::Authenticated
        } else if self.keys_proven {
            Progress::Authenticating
        } else if self.v_c.is_some() {
            Progress::KeyExchange
        } else {
            Progress::Connected
        }
    }

    /// The session identifier (the first exchange hash), once known.
    pub fn session_id(&self) -> Option<&[u8; 32]> {
        self.session_id.as_ref()
    }

    /// Ends the connection with a DISCONNECT (`BY_APPLICATION`) carrying `why`.
    pub fn close(&mut self, why: &'static str) {
        if self.error.is_none() {
            self.disconnect(reason::BY_APPLICATION, why);
            self.error = Some(Error::Closed(why));
        }
    }

    /// When [`Server::poll`] must run again even without input (a timeout or a time-based
    /// re-key).
    pub fn deadline(&self) -> Option<u64> {
        if self.error.is_some() {
            return None;
        }
        let l = &self.cfg.limits;
        if !self.authenticated {
            let phase = if self.v_c.is_none() {
                l.version_timeout_ms
            } else if !self.keys_proven {
                l.initial_kex_timeout_ms
            } else {
                l.login_grace_ms
            };
            return Some(self.start_ms.saturating_add(phase.min(l.login_grace_ms)));
        }
        let kex = match self.kex {
            Kex::Idle => self.keys_ms.saturating_add(l.rekey_interval_ms),
            _ => self.kex_start_ms.saturating_add(l.kex_timeout_ms),
        };
        let alive = self
            .rx_ms
            .max(self.probe_ms)
            .saturating_add(l.alive_interval_ms);
        Some(kex.min(alive))
    }

    /// Processes buffered input and timers; returns the next event, `None` when there is
    /// nothing more to do now. After an error every call returns it.
    pub fn poll(&mut self, now_ms: u64) -> Result<Option<Event<'_>>> {
        if let Some(e) = self.error {
            return Err(e);
        }
        match self.poll_inner(now_ms) {
            Ok(Some(ev)) => Ok(Some(self.resolve(ev))),
            Ok(None) => Ok(None),
            Err(e) => {
                self.fail(e);
                Err(e)
            }
        }
    }

    /// Records the result of a glue call: an error becomes the connection's (reported by
    /// the next [`Server::poll`]), so nothing is silently lost (a dropped WINDOW_ADJUST, EOF
    /// or CLOSE would stall a channel).
    pub(crate) fn latch<T>(&mut self, r: Result<T>) -> Result<T> {
        if let Err(e) = &r
            && self.error.is_none()
        {
            self.fail(*e);
        }
        r
    }

    fn fail(&mut self, e: Error) {
        self.error = Some(e);
        match e {
            Error::Protocol { reason, what } => self.disconnect(reason, what),
            Error::Timeout(what) => self.disconnect(reason::BY_APPLICATION, what),
            // Nothing more goes out after a forged packet or the peer's DISCONNECT.
            Error::Mac | Error::PeerDisconnected(_) | Error::Closed(_) => self.tx.discard(),
        }
    }

    /// Queues a DISCONNECT (best effort: it goes before anything deferred).
    fn disconnect(&mut self, code: u32, why: &str) {
        let mut m = Vec::with_capacity(16 + why.len());
        m.push(DISCONNECT);
        put_u32(&mut m, code);
        put_string(&mut m, why.as_bytes());
        put_string(&mut m, b"");
        let _ = self.tx.send(&[&m]);
    }

    fn resolve(&self, ev: Ev) -> Event<'_> {
        match ev {
            Ev::Authenticated { key } => Event::Authenticated {
                user: &self.user,
                key,
            },
            Ev::AuthRejected { key } => Event::AuthRejected {
                user: &self.user,
                key,
            },
            Ev::Start { channel } => Event::Start { channel },
            Ev::Data { channel, off, len } => Event::Data {
                channel,
                data: &self.rx.buf[self.payload_at + off..self.payload_at + off + len],
            },
            Ev::WindowChange { channel, size } => Event::WindowChange { channel, size },
            Ev::Signal { channel, signal } => Event::Signal { channel, signal },
            Ev::Eof { channel } => Event::Eof { channel },
            Ev::Closed { channel } => Event::Closed { channel },
        }
    }

    fn poll_inner(&mut self, now: u64) -> Result<Option<Ev>> {
        if core::mem::take(&mut self.traffic) {
            self.rx_ms = now;
            self.probes = 0;
        }
        self.check_time(now)?;
        if self.v_c.is_none() {
            let Some(r) = self.rx.line()? else {
                return Ok(None);
            };
            let line = &self.rx.buf[r];
            if !(line.starts_with(b"SSH-2.0-") || line.starts_with(b"SSH-1.99-"))
                || line.iter().any(|&b| !(0x20..0x7f).contains(&b))
            {
                return Err(Error::Protocol {
                    reason: reason::PROTOCOL_VERSION_NOT_SUPPORTED,
                    what: "not an SSH-2.0 client",
                });
            }
            self.v_c = Some(line.to_vec());
        }
        loop {
            if self.tx.pending_len() > OUTPUT_LIMIT {
                return Ok(None);
            }
            let Some(range) = self.rx.next_packet()? else {
                return Ok(None);
            };
            // `next_packet` released it only after its tag verified under the new keys.
            if self.initial_done && self.rx.encrypted() {
                self.keys_proven = true;
            }
            // The payload is lent out of the receive buffer while handlers mutate the rest
            // of the server (the buffer's contents are not touched until the next packet).
            self.rx_ms = now;
            self.probes = 0;
            let buf = core::mem::take(&mut self.rx.buf);
            self.payload_at = range.start;
            let r = self.dispatch(&buf[range], now);
            self.rx.buf = buf;
            if let Some(ev) = r? {
                return Ok(Some(ev));
            }
        }
    }

    fn check_time(&mut self, now: u64) -> Result<()> {
        let l = self.cfg.limits;
        let age = now.saturating_sub(self.start_ms);
        if !self.authenticated {
            if self.v_c.is_none() && age >= l.version_timeout_ms {
                return Err(Error::Timeout("no identification line in time"));
            }
            // Until the client proved it holds the keys (not just sent NEWKEYS, which canned
            // bytes can do), the key exchange deadline applies.
            if !self.keys_proven && age >= l.initial_kex_timeout_ms {
                return Err(Error::Timeout("key exchange not completed in time"));
            }
            if age >= l.login_grace_ms {
                return Err(Error::Timeout("authentication not completed in time"));
            }
            return Ok(());
        }
        if now.saturating_sub(self.rx_ms.max(self.probe_ms)) >= l.alive_interval_ms {
            if self.probes >= l.alive_max {
                return Err(Error::Timeout("client not answering keep-alives"));
            }
            let mut m = vec![GLOBAL_REQUEST];
            put_string(&mut m, b"keepalive@openssh.com");
            put_bool(&mut m, true);
            self.send_conn(&[&m])?;
            self.probes += 1;
            self.replies_due += 1;
            self.probe_ms = now;
        }
        match self.kex {
            Kex::Idle => {
                let used = |c: crate::transport::Counters| {
                    c.bytes >= l.rekey_bytes || c.packets >= l.rekey_packets
                };
                if used(self.rx.counters)
                    || used(self.tx.counters)
                    || now.saturating_sub(self.keys_ms) >= l.rekey_interval_ms
                {
                    self.send_kexinit(now)?;
                    self.kex = Kex::Sent;
                }
            }
            _ => {
                if now.saturating_sub(self.kex_start_ms) >= l.kex_timeout_ms {
                    return Err(Error::Timeout("key exchange not completed in time"));
                }
            }
        }
        Ok(())
    }

    // ---- sending ---------------------------------------------------------------------

    pub(crate) fn send_packet(&mut self, parts: &[&[u8]]) -> Result<()> {
        self.tx.send(parts)
    }

    /// From our KEXINIT until our NEWKEYS only transport messages may go out.
    fn kex_blocks_output(&self) -> bool {
        matches!(self.kex, Kex::Sent | Kex::WaitInit)
    }

    /// A connection-layer message: held back during a key exchange.
    pub(crate) fn send_conn(&mut self, parts: &[&[u8]]) -> Result<()> {
        if !self.kex_blocks_output() {
            return self.tx.send(parts);
        }
        let len: usize = parts.iter().map(|p| p.len()).sum();
        if self.deferred.len() + 4 + len > DEFERRED_MAX {
            return Err(Error::proto("too many requests during key exchange"));
        }
        self.deferred.extend_from_slice(&(len as u32).to_be_bytes());
        for p in parts {
            self.deferred.extend_from_slice(p);
        }
        Ok(())
    }

    fn flush_deferred(&mut self) -> Result<()> {
        let d = core::mem::take(&mut self.deferred);
        let mut r = Reader::new(&d);
        while !r.is_empty() {
            let m = r.string()?;
            self.tx.send(&[m])?;
        }
        Ok(())
    }

    fn send_kexinit(&mut self, now: u64) -> Result<()> {
        let mut cookie = [0u8; 16];
        self.rng.fill_bytes(&mut cookie);
        self.our_kexinit = kex::server_kexinit(&cookie);
        self.kex_start_ms = now;
        let m = core::mem::take(&mut self.our_kexinit);
        let r = self.tx.send(&[&m]);
        self.our_kexinit = m;
        r
    }

    // ---- receiving -------------------------------------------------------------------

    fn dispatch(&mut self, p: &[u8], now: u64) -> Result<Option<Ev>> {
        let t = p[0];
        if t == DISCONNECT {
            let mut r = Reader::new(&p[1..]);
            return Err(Error::PeerDisconnected(r.u32().unwrap_or(0)));
        }
        // The first exchange is strict: its three messages in order, nothing else.
        if !self.initial_done {
            return match (t, &self.kex) {
                (KEXINIT, Kex::Sent) => self.on_kexinit(p, now).map(|_| None),
                (KEX_ECDH_INIT, Kex::WaitInit) => self.on_ecdh_init(p).map(|_| None),
                (NEWKEYS, Kex::WaitNewKeys) => self.on_newkeys(p, now).map(|_| None),
                _ => Err(Error::kex(
                    "unexpected message during the initial key exchange",
                )),
            };
        }
        if t == NEWKEYS {
            return match self.kex {
                Kex::WaitNewKeys => self.on_newkeys(p, now).map(|_| None),
                _ => Err(Error::kex("unexpected NEWKEYS")),
            };
        }
        // During a re-key, after the client's KEXINIT: transport and exchange messages only.
        let in_exchange = matches!(self.kex, Kex::WaitInit | Kex::WaitNewKeys);
        match t {
            IGNORE | DEBUG | UNIMPLEMENTED => Ok(None),
            // A re-key before authentication only costs us work: none is allowed.
            KEXINIT if !self.authenticated => Err(Error::kex("re-key before authentication")),
            KEXINIT if matches!(self.kex, Kex::Idle | Kex::Sent) => {
                self.on_kexinit(p, now).map(|_| None)
            }
            KEX_ECDH_INIT if matches!(self.kex, Kex::WaitInit) => {
                self.on_ecdh_init(p).map(|_| None)
            }
            _ if in_exchange => Err(Error::kex("unexpected message during key exchange")),
            SERVICE_REQUEST if !self.service => {
                let mut r = Reader::new(&p[1..]);
                let name = r.string()?;
                r.finish()?;
                if name != b"ssh-userauth" {
                    return Err(Error::Protocol {
                        reason: reason::SERVICE_NOT_AVAILABLE,
                        what: "unknown service requested",
                    });
                }
                self.service = true;
                let mut m = vec![SERVICE_ACCEPT];
                put_string(&mut m, name);
                self.send_conn(&[&m])?;
                Ok(None)
            }
            USERAUTH_REQUEST if self.service => self.on_userauth(p),
            // Answers to our keep-alive probes (the only global requests we send).
            REQUEST_SUCCESS | REQUEST_FAILURE if self.authenticated && self.replies_due > 0 => {
                self.replies_due -= 1;
                Ok(None)
            }
            GLOBAL_REQUEST..=CHANNEL_FAILURE if self.authenticated => self.conn_message(p),
            _ if !self.authenticated => {
                Err(Error::proto("unexpected message before authentication"))
            }
            0..=49 | GLOBAL_REQUEST..=CHANNEL_FAILURE => Err(Error::proto("unexpected message")),
            _ => {
                // Unknown messages (101..=255) get UNIMPLEMENTED (RFC 4253 section 11.4).
                let mut m = vec![UNIMPLEMENTED];
                put_u32(&mut m, self.rx.seq().wrapping_sub(1));
                self.send_conn(&[&m])?;
                Ok(None)
            }
        }
    }

    fn on_kexinit(&mut self, p: &[u8], now: u64) -> Result<()> {
        let initial = self.session_id.is_none();
        let k = kex::parse_kexinit(p)?;
        let n = kex::negotiate_server(&k, initial)?;
        if initial {
            self.ext_info = n.ext_info;
        }
        if let Kex::Idle = self.kex {
            self.send_kexinit(now)?;
        }
        self.their_kexinit = p.to_vec();
        self.kex = Kex::WaitInit;
        Ok(())
    }

    /// The exchange step runs out of line, then its dead stack is scrubbed: the ephemeral
    /// private key and everything derived (written into the transport's slots by
    /// [`kex::agree`]) leave no copy behind (`kex` module docs).
    fn on_ecdh_init(&mut self, p: &[u8]) -> Result<()> {
        let r = self.ecdh_reply(p);
        kex::scrub_exchange();
        r
    }

    #[inline(never)]
    fn ecdh_reply(&mut self, p: &[u8]) -> Result<()> {
        let mut r = Reader::new(&p[1..]);
        let q_c = *r
            .fixed::<32>()
            .map_err(|_| Error::kex("bad ephemeral key"))?;
        r.finish()?;
        let eph = x25519::SecretKey::generate(&mut self.rng);
        let q_s = *eph.public_key().as_bytes();
        let k_s = self.host.public_blob();
        let v_c = self.v_c.as_deref().unwrap_or(&[]);
        let t = Transcript {
            v_c,
            v_s: SERVER_VERSION,
            i_c: &self.their_kexinit,
            i_s: &self.our_kexinit,
            k_s: &k_s,
            q_c: &q_c,
            q_s: &q_s,
        };
        let (tx, rx) = (&mut self.tx, &mut self.rx);
        let h = kex::agree(&eph, &q_c, &t, self.session_id.as_ref(), |c2s, s2c| {
            tx.stage_key(s2c);
            rx.stage_key(c2s);
        })?;
        drop(eph);
        let first = self.session_id.is_none();
        let sig = keys::signature_blob(&self.host.sign(&h));
        self.session_id.get_or_insert(h);
        self.last_h = Some(h);
        let mut m = Vec::with_capacity(16 + k_s.len() + 32 + sig.len());
        m.push(KEX_ECDH_REPLY);
        put_string(&mut m, &k_s);
        put_string(&mut m, &q_s);
        put_string(&mut m, &sig);
        self.tx.send(&[&m])?;
        self.tx.send(&[&[NEWKEYS]])?;
        self.tx.switch_key()?;
        if first && self.ext_info {
            // RFC 8308: the next packet after our first NEWKEYS.
            let mut e = vec![EXT_INFO];
            put_u32(&mut e, 1);
            put_string(&mut e, b"server-sig-algs");
            put_string(&mut e, HOST_KEY_ED25519.as_bytes());
            self.tx.send(&[&e])?;
        }
        self.kex = Kex::WaitNewKeys;
        self.flush_deferred()
    }

    fn on_newkeys(&mut self, p: &[u8], now: u64) -> Result<()> {
        if p.len() != 1 {
            return Err(Error::proto("bad NEWKEYS"));
        }
        let Kex::WaitNewKeys = core::mem::replace(&mut self.kex, Kex::Idle) else {
            unreachable!();
        };
        self.rx.switch_key()?;
        self.initial_done = true;
        self.their_kexinit = Vec::new();
        self.keys_ms = now;
        Ok(())
    }

    fn on_userauth(&mut self, p: &[u8]) -> Result<Option<Ev>> {
        let mut r = Reader::new(&p[1..]);
        let user = r.utf8(64)?;
        let service = r.string()?;
        let method = r.string()?;
        if self.authenticated {
            // RFC 4252 section 5.1: requests after success are ignored.
            return Ok(None);
        }
        if service != b"ssh-connection" {
            return Err(Error::Protocol {
                reason: reason::SERVICE_NOT_AVAILABLE,
                what: "authentication for an unknown service",
            });
        }
        self.user.clear();
        self.user.push_str(user);
        if method == b"none" {
            // The client asking what is allowed: not counted.
            self.auth_failure()?;
            return Ok(None);
        }
        if method != b"publickey" {
            self.auth_failures += 1;
            self.auth_failure()?;
            return Ok(None);
        }
        let has_sig = r.bool()?;
        let alg = r.string()?;
        let blob = r.string()?;
        let sig = if has_sig { Some(r.string()?) } else { None };
        r.finish()?;
        let key = (alg == HOST_KEY_ED25519.as_bytes())
            .then(|| keys::parse_public_blob(blob))
            .flatten();
        let authorized = key.is_some_and(|k| self.is_authorized(&k));
        match (authorized, sig) {
            (true, None) => {
                // The key would be accepted: the client may now sign (RFC 4252 section 7).
                let mut m = vec![USERAUTH_PK_OK];
                put_string(&mut m, alg);
                put_string(&mut m, blob);
                self.send_conn(&[&m])?;
                Ok(None)
            }
            (true, Some(sig)) => {
                let key = key.unwrap();
                let sid = self.session_id.expect("authentication after key exchange");
                // RFC 4252 section 7: what the client signed.
                let mut data = Vec::with_capacity(160 + user.len());
                put_string(&mut data, &sid);
                data.push(USERAUTH_REQUEST);
                put_string(&mut data, user.as_bytes());
                put_string(&mut data, service);
                put_string(&mut data, b"publickey");
                put_bool(&mut data, true);
                put_string(&mut data, alg);
                put_string(&mut data, blob);
                let ok =
                    keys::parse_signature_blob(sig).is_some_and(|s| keys::verify(&key, &data, &s));
                if ok {
                    self.authenticated = true;
                    self.rx.set_max_len(MAX_PACKET);
                    self.send_conn(&[&[USERAUTH_SUCCESS]])?;
                    return Ok(Some(Ev::Authenticated { key }));
                }
                self.auth_failures += 1;
                self.auth_failure()?;
                Ok(Some(Ev::AuthRejected { key: Some(key) }))
            }
            (false, _) => {
                self.auth_failures += 1;
                self.auth_failure()?;
                Ok(Some(Ev::AuthRejected { key }))
            }
        }
    }

    /// Whether `key` is authorized; the keys are loaded at the first call.
    fn is_authorized(&mut self, key: &[u8; 32]) -> bool {
        if let KeySource::Load(load) = &mut self.cfg.authorized_keys {
            let keys = load();
            self.cfg.authorized_keys = KeySource::Keys(keys);
        }
        match &self.cfg.authorized_keys {
            KeySource::Keys(k) => k.contains(key),
            KeySource::Load(_) => false,
        }
    }

    /// USERAUTH_FAILURE ("publickey" is the only method), or the end after too many.
    fn auth_failure(&mut self) -> Result<()> {
        if self.auth_failures >= self.cfg.limits.max_auth_failures {
            return Err(Error::Protocol {
                reason: reason::NO_MORE_AUTH_METHODS_AVAILABLE,
                what: "too many authentication failures",
            });
        }
        let mut m = vec![USERAUTH_FAILURE];
        put_string(&mut m, b"publickey");
        put_bool(&mut m, false);
        self.send_conn(&[&m])
    }

    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn last_exchange_hash(&self) -> Option<[u8; 32]> {
        self.last_h
    }

    #[cfg(test)]
    pub(crate) fn tx_set_seq_for_test(&mut self, seq: u32) {
        self.tx.set_seq(seq);
    }

    /// The client sent EOF on `channel` (also before the program started).
    pub fn channel_peer_eof(&self, channel: u32) -> bool {
        self.channels
            .get(channel as usize)
            .and_then(|c| c.as_ref())
            .is_some_and(|c| c.peer_eof())
    }
}
