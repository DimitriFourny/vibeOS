//! The TLS 1.3 client state machine (RFC 8446): bytes, the time (for certificate validity)
//! and randomness in; bytes and application data out. No I/O: [`Client`] is driven by the
//! glue (`vibe_rt::tls`) or by tests.
//!
//! ```text
//!   start ──ClientHello──▶ WaitServerHello ──(HelloRetryRequest: ClientHello 2, once)──┐
//!                               │ ServerHello                                       ◀──┘
//!                               ▼
//!                       WaitEncryptedExtensions ─▶ WaitCertificate (CertificateRequest
//!                       allowed first) ─▶ WaitCertificateVerify ─▶ WaitFinished ─▶ Connected
//! ```
//!
//! Every transition is the only one allowed: any other message, at any point, is fatal
//! (`unexpected_message`), and so is every malformed field. The server is authenticated only
//! by a CertificateVerify over the transcript with the key of a certificate chain that
//! validated against the trust anchors for the requested name, followed by a Finished that
//! verifies (constant-time comparison); this client never offers PSKs or 0-RTT, so no path
//! reaches `Connected` without both.

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use vibe_crypto::ct;
use vibe_crypto::rand::CryptoRng;
use vibe_crypto::x25519::{PublicKey, SecretKey};
use vibe_crypto::zeroize::Zeroize;

use crate::codec::{Reader, begin, end, put_u16, put_u24};
use crate::error::{Error, Result, alert};
use crate::record::{
    ALERT, APPLICATION_DATA, CHANGE_CIPHER_SPEC, HANDSHAKE, MAX_PLAINTEXT, RecordIn, RecordOut,
};
use crate::suite::{
    CipherSuite, Opener, Sealer, Secret, Transcript, derive_secret, extract, finished_value,
    handshake_salt, master_secret, next_traffic_secret,
};
use crate::x509::{self, ServerKey, ServerName, TrustAnchors, scheme};

// Handshake message types (section 4).
const CLIENT_HELLO: u8 = 1;
const SERVER_HELLO: u8 = 2;
const NEW_SESSION_TICKET: u8 = 4;
const ENCRYPTED_EXTENSIONS: u8 = 8;
const CERTIFICATE: u8 = 11;
const CERTIFICATE_REQUEST: u8 = 13;
const CERTIFICATE_VERIFY: u8 = 15;
const FINISHED: u8 = 20;
const KEY_UPDATE: u8 = 24;

// Extension types (section 4.2).
const EXT_SERVER_NAME: u16 = 0;
const EXT_SUPPORTED_GROUPS: u16 = 10;
const EXT_SIGNATURE_ALGORITHMS: u16 = 13;
const EXT_ALPN: u16 = 16;
const EXT_SUPPORTED_VERSIONS: u16 = 43;
const EXT_COOKIE: u16 = 44;
const EXT_KEY_SHARE: u16 = 51;

const TLS13: u16 = 0x0304;
const X25519: u16 = 0x001d;
/// At most this many extensions in one block (no legitimate message comes close).
const MAX_EXTENSIONS: usize = 64;

/// `ServerHello.random` of a HelloRetryRequest: SHA-256("HelloRetryRequest") (4.1.3).
pub(crate) const HRR_RANDOM: [u8; 32] = [
    0xcf, 0x21, 0xad, 0x74, 0xe5, 0x9a, 0x61, 0x11, 0xbe, 0x1d, 0x8c, 0x02, 0x1e, 0x65, 0xb8, 0x91,
    0xc2, 0xa2, 0x11, 0x16, 0x7a, 0xbb, 0x8c, 0x5e, 0x07, 0x9e, 0x09, 0xe2, 0xc8, 0xa8, 0x33, 0x9c,
];
/// Downgrade sentinels in the last 8 bytes of `ServerHello.random` (4.1.3).
const DOWNGRADE_TLS12: [u8; 8] = *b"DOWNGRD\x01";
const DOWNGRADE_TLS11: [u8; 8] = *b"DOWNGRD\x00";

/// Bounds and knobs. The defaults are what production uses; tests shrink them.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Largest handshake message accepted (the Certificate message is the big one).
    pub max_handshake_message: usize,
    /// [`Client::write`] accepts nothing more while this many output bytes wait.
    pub output_limit: usize,
    /// Records under one key before it is replaced with a KeyUpdate (`None`: the suite's
    /// limit, see `CipherSuite::record_limit`). Tests set small values.
    pub key_update_after: Option<u64>,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_handshake_message: 64 * 1024,
            output_limit: 64 * 1024,
            key_update_after: None,
        }
    }
}

/// What a connection is configured with (shared between connections).
pub struct Config {
    /// Trust anchors (the root store).
    pub roots: Arc<dyn TrustAnchors + Send + Sync>,
    /// ALPN protocols to offer, in preference order (empty: no ALPN). Each 1..=255 bytes.
    pub alpn: Vec<Vec<u8>>,
    /// Cipher suites to offer, in preference order (default: all three, ChaCha20 first).
    pub suites: Vec<CipherSuite>,
    pub limits: Limits,
    /// Test only (feature `testing`): send an empty `key_share` list (legal, RFC 8446 4.2.8)
    /// so that the server must answer with a HelloRetryRequest selecting x25519. This is how
    /// the HelloRetryRequest path meets an independent peer in the tests.
    #[cfg(any(test, feature = "testing"))]
    pub probe_hello_retry: bool,
}

impl Config {
    pub fn new(roots: Arc<dyn TrustAnchors + Send + Sync>) -> Config {
        Config {
            roots,
            alpn: Vec::new(),
            suites: CipherSuite::ALL.to_vec(),
            limits: Limits::default(),
            #[cfg(any(test, feature = "testing"))]
            probe_hello_retry: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    WaitServerHello,
    WaitEncryptedExtensions,
    /// A CertificateRequest may come first; then only a Certificate.
    WaitCertificate {
        requested: bool,
    },
    WaitCertificateVerify,
    WaitFinished,
    Connected,
}

/// Handshake-only state, dropped (and its secrets erased) once connected.
struct Hs {
    key: SecretKey,
    random: [u8; 32],
    session_id: [u8; 32],
    /// The first ClientHello (the transcript hash is unknown until the suite is).
    client_hello1: Vec<u8>,
    transcript: Option<Transcript>,
    hrr_suite: Option<CipherSuite>,
    /// Our ClientHello carries an x25519 share (always, except for the test-only probe before
    /// a HelloRetryRequest).
    share_sent: bool,
    cookie: Option<Vec<u8>>,
    ccs_sent: bool,
    c_hs: Option<Secret>,
    s_hs: Option<Secret>,
    hs_secret: Option<Secret>,
    server_key: Option<ServerKey>,
    cert_requested: bool,
}

/// A TLS 1.3 client connection.
pub struct Client {
    config: Arc<Config>,
    name: ServerName,
    now: u64,
    state: State,
    err: Option<Error>,
    hs: Option<Box<Hs>>,
    rx: RecordIn,
    tx: RecordOut,
    out_pos: usize,
    /// Handshake bytes received and not yet consumed (messages span records).
    hs_buf: Vec<u8>,
    /// The application data being read: `rx` holds the record, this is what is left of it.
    reading: Option<(usize, usize)>,
    suite: Option<CipherSuite>,
    c_ap: Option<Secret>,
    s_ap: Option<Secret>,
    alpn: Option<Vec<u8>>,
    server_key_desc: Option<(&'static str, usize)>,
    peer_closed: bool,
    write_closed: bool,
    /// We asked the peer for a KeyUpdate under its current key (reset when it changes).
    update_requested: bool,
    /// The peer asked for a KeyUpdate: ours goes out before our next application data
    /// (4.6.3). One flag, however many requests: a peer cannot make us queue output.
    update_owed: bool,
    /// A HelloRetryRequest was followed in this handshake.
    saw_hrr: bool,
    /// KeyUpdates received / sent (for tests and logs).
    pub key_updates_received: u64,
    pub key_updates_sent: u64,
}

impl Client {
    /// Starts a handshake with `server_name` (a DNS name or a dotted IPv4 address: the
    /// certificate must be valid for it; DNS names are also sent as SNI). `now_unix` is
    /// the current time in seconds since the Unix epoch (certificate validity); `rng` must
    /// be a cryptographic generator (32 bytes of random, 32 of session id, the x25519 key).
    /// The ClientHello is in [`output`](Self::output) when this returns.
    pub fn new(
        config: Arc<Config>,
        server_name: &str,
        now_unix: u64,
        rng: &mut dyn CryptoRng,
    ) -> Result<Client> {
        let name = ServerName::parse(server_name).map_err(Error::Certificate)?;
        let alpn_ok = config.alpn.iter().all(|p| !p.is_empty() && p.len() <= 255)
            && config.alpn.iter().map(|p| p.len() + 1).sum::<usize>() < 0xff00;
        if !alpn_ok || config.suites.is_empty() {
            return Err(Error::Internal("bad configuration (ALPN list or suites)"));
        }
        let mut k = [0u8; 32];
        rng.fill_bytes(&mut k);
        let key = SecretKey::from_bytes(&k);
        k.zeroize();
        let mut random = [0u8; 32];
        rng.fill_bytes(&mut random);
        let mut session_id = [0u8; 32];
        rng.fill_bytes(&mut session_id);
        let hs = Box::new(Hs {
            key,
            random,
            session_id,
            client_hello1: Vec::new(),
            transcript: None,
            hrr_suite: None,
            share_sent: true,
            cookie: None,
            ccs_sent: false,
            c_hs: None,
            s_hs: None,
            hs_secret: None,
            server_key: None,
            cert_requested: false,
        });
        let mut c = Client {
            config,
            name,
            now: now_unix,
            state: State::WaitServerHello,
            err: None,
            hs: Some(hs),
            rx: RecordIn::new(),
            tx: RecordOut::new(),
            out_pos: 0,
            hs_buf: Vec::new(),
            reading: None,
            suite: None,
            c_ap: None,
            s_ap: None,
            alpn: None,
            server_key_desc: None,
            peer_closed: false,
            write_closed: false,
            update_requested: false,
            update_owed: false,
            saw_hrr: false,
            key_updates_received: 0,
            key_updates_sent: 0,
        };
        #[cfg(any(test, feature = "testing"))]
        if c.config.probe_hello_retry
            && let Some(hs) = c.hs.as_mut()
        {
            hs.share_sent = false;
        }
        let ch = c.client_hello()?;
        c.tx.push(HANDSHAKE, &ch)?;
        c.tx.plain_version = 0x0303;
        if let Some(hs) = c.hs.as_mut() {
            hs.client_hello1 = ch;
        }
        Ok(c)
    }

    // ---- the glue's side -------------------------------------------------------------------

    /// Bytes to send to the server (drain with [`consume_output`](Self::consume_output)).
    pub fn output(&self) -> &[u8] {
        &self.tx.out[self.out_pos..]
    }

    pub fn consume_output(&mut self, n: usize) {
        self.out_pos = (self.out_pos + n).min(self.tx.out.len());
        if self.out_pos == self.tx.out.len() {
            self.tx.out.clear();
            self.out_pos = 0;
        } else if self.out_pos > 64 * 1024 {
            self.tx.out.drain(..self.out_pos);
            self.out_pos = 0;
        }
    }

    /// Where the next bytes from the server go. Empty when nothing more can be taken now
    /// (read the application data first), after an error, or after `close_notify`.
    pub fn input_space(&mut self) -> &mut [u8] {
        if self.err.is_some() || self.peer_closed {
            return &mut [];
        }
        self.rx.space()
    }

    /// `n` bytes were written at the start of [`input_space`](Self::input_space): process
    /// them (handshake messages are handled now; application data waits for `read`).
    pub fn input_filled(&mut self, n: usize) -> Result<()> {
        self.check()?;
        self.rx.filled(n);
        self.process()
    }

    /// The transport reached end of stream. `Ok` only after the server's `close_notify`;
    /// otherwise the data may have been truncated: an error ([`Error::Truncated`]).
    pub fn input_eof(&mut self) -> Result<()> {
        self.check()?;
        if self.peer_closed {
            return Ok(());
        }
        let e = Error::Truncated {
            in_handshake: self.state != State::Connected,
        };
        self.err = Some(e);
        Err(e)
    }

    /// Reads decrypted application data. `Ok(0)`: none available now (see
    /// [`peer_closed`](Self::peer_closed) for the end of the stream).
    pub fn read(&mut self, out: &mut [u8]) -> Result<usize> {
        self.check()?;
        if self.reading.is_none() {
            self.process()?;
        }
        let Some((s, e)) = self.reading else {
            return Ok(0);
        };
        let n = out.len().min(e - s);
        out[..n].copy_from_slice(self.rx.buffer_range(s, s + n));
        if s + n == e {
            self.reading = None;
            self.rx.release_held();
            // More may be decryptable already.
            self.process()?;
        } else {
            self.reading = Some((s + n, e));
        }
        Ok(n)
    }

    /// Application data decrypted and not yet read.
    pub fn readable(&self) -> usize {
        self.reading.map_or(0, |(s, e)| e - s)
    }

    /// Encrypts application data. Returns how much was taken: 0 while the handshake runs or
    /// while [`Limits::output_limit`] bytes wait to be sent.
    pub fn write(&mut self, data: &[u8]) -> Result<usize> {
        self.check()?;
        if self.write_closed {
            return Err(Error::Closed);
        }
        if self.state != State::Connected {
            return Ok(0);
        }
        let waiting = self.tx.out.len() - self.out_pos;
        let limit = self.config.limits.output_limit;
        if waiting >= limit || data.is_empty() {
            return Ok(0);
        }
        let n = data.len().min((limit - waiting).max(MAX_PLAINTEXT));
        let mut taken = 0;
        while taken < n {
            let k = (n - taken).min(MAX_PLAINTEXT);
            if self.update_owed || self.send_limit_reached() {
                self.guard(|c| c.send_key_update(false))?;
            }
            let r = self.tx.push(APPLICATION_DATA, &data[taken..taken + k]);
            self.guard(|_| r)?;
            taken += k;
        }
        Ok(taken)
    }

    /// Sends `close_notify`: no more writes. Reading continues until the server's own.
    pub fn close(&mut self) {
        if self.err.is_some() || self.write_closed {
            return;
        }
        self.write_closed = true;
        let _ = self.tx.push(ALERT, &[1, alert::CLOSE_NOTIFY]);
    }

    /// Replaces our sending key now (`request_peer`: and ask the server to replace its).
    /// Only once connected; normally automatic before the AEAD limits.
    pub fn key_update(&mut self, request_peer: bool) -> Result<()> {
        self.check()?;
        if self.state != State::Connected || self.write_closed {
            return Err(Error::Internal("key update outside an open connection"));
        }
        self.guard(|c| c.send_key_update(request_peer))
    }

    pub fn is_handshaking(&self) -> bool {
        self.state != State::Connected
    }

    /// The server sent `close_notify`: no more data will come.
    pub fn peer_closed(&self) -> bool {
        self.peer_closed
    }

    pub fn error(&self) -> Option<Error> {
        self.err
    }

    pub fn cipher_suite(&self) -> Option<CipherSuite> {
        self.suite
    }

    /// The protocol the server chose by ALPN.
    pub fn alpn_protocol(&self) -> Option<&[u8]> {
        self.alpn.as_deref()
    }

    /// Whether this handshake followed a HelloRetryRequest.
    pub fn saw_hello_retry_request(&self) -> bool {
        self.saw_hrr
    }

    /// The peer asked for a KeyUpdate that goes out with our next write.
    pub fn key_update_owed(&self) -> bool {
        self.update_owed
    }

    /// The type and size of the server's key (`("P-256", 256)`), once validated.
    pub fn server_key(&self) -> Option<(&'static str, usize)> {
        self.server_key_desc
    }

    /// Bytes held for handshake reassembly and output (tests check they stay bounded).
    #[cfg(test)]
    pub(crate) fn buffered(&self) -> (usize, usize) {
        (self.hs_buf.len(), self.tx.out.len())
    }

    // ---- internals ---------------------------------------------------------------------------

    fn check(&self) -> Result<()> {
        match self.err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Runs `f`; an error is latched and its alert queued.
    fn guard<T>(&mut self, f: impl FnOnce(&mut Client) -> Result<T>) -> Result<T> {
        match f(self) {
            Ok(v) => Ok(v),
            Err(e) => Err(self.fail(e)),
        }
    }

    fn fail(&mut self, e: Error) -> Error {
        if self.err.is_some() {
            return e;
        }
        self.err = Some(e);
        // Nothing more is sent but the alert; output already queued stays (it is complete
        // records).
        if let Some(a) = e.alert_to_send()
            && !self.write_closed
        {
            let _ = self.tx.push(ALERT, &[2, a]);
        }
        self.write_closed = true;
        self.reading = None;
        self.hs = None;
        e
    }

    fn limit(&self) -> u64 {
        match (self.config.limits.key_update_after, self.suite) {
            (Some(l), _) => l,
            (None, Some(s)) => s.record_limit(),
            (None, None) => u64::MAX,
        }
    }

    fn send_limit_reached(&self) -> bool {
        self.tx
            .key
            .as_ref()
            .is_some_and(|k| k.sequence() >= self.limit())
    }

    /// Handles complete records until application data is waiting to be read or more bytes
    /// are needed.
    fn process(&mut self) -> Result<()> {
        self.check()?;
        while self.reading.is_none() && !self.peer_closed {
            let r = self.rx.next();
            let (rec, _) = match r {
                Ok(Some(r)) => r,
                Ok(None) => break,
                Err(e) => return Err(self.fail(e)),
            };
            let r = self.handle_record(rec.typ, rec.start, rec.end, rec.protected);
            self.guard(|_| r)?;
        }
        Ok(())
    }

    fn handle_record(&mut self, typ: u8, start: usize, end: usize, protected: bool) -> Result<()> {
        let keyed = self.rx.key.is_some();
        if keyed && !protected && typ != CHANGE_CIPHER_SPEC {
            return Err(Error::unexpected(
                "unprotected record after the keys changed",
            ));
        }
        if typ != HANDSHAKE && !self.hs_buf.is_empty() {
            return Err(Error::unexpected(
                "record interleaved with a handshake message",
            ));
        }
        match typ {
            CHANGE_CIPHER_SPEC => {
                // Middlebox compatibility (5): one byte 0x01, unprotected, between our first
                // ClientHello and the server's Finished; dropped.
                let body = self.rx.buffer_range(start, end);
                if protected || body != [1] || self.state == State::Connected {
                    return Err(Error::unexpected("change_cipher_spec"));
                }
                Ok(())
            }
            ALERT => {
                let body = self.rx.buffer_range(start, end);
                if body.len() != 2 {
                    return Err(Error::decode("alert length"));
                }
                match body[1] {
                    // A close before the handshake completed: it never will.
                    alert::CLOSE_NOTIFY if self.state != State::Connected => {
                        Err(Error::Truncated { in_handshake: true })
                    }
                    alert::CLOSE_NOTIFY => {
                        // Anything after it is ignored (6.1).
                        self.peer_closed = true;
                        Ok(())
                    }
                    alert::USER_CANCELED => Ok(()),
                    d => Err(Error::AlertReceived(d)),
                }
            }
            HANDSHAKE => {
                if end == start {
                    return Err(Error::unexpected("empty handshake record"));
                }
                if self.hs_buf.len() + (end - start) > self.config.limits.max_handshake_message + 4
                {
                    return Err(Error::decode("handshake message too large"));
                }
                let mut buf = core::mem::take(&mut self.hs_buf);
                buf.extend_from_slice(self.rx.buffer_range(start, end));
                let r = self.handshake_messages(&mut buf);
                self.hs_buf = buf;
                r
            }
            APPLICATION_DATA => {
                if !protected || self.state != State::Connected {
                    return Err(Error::unexpected("application data before the handshake"));
                }
                self.after_protected_record()?;
                if end > start {
                    self.rx.hold();
                    self.reading = Some((start, end));
                }
                Ok(())
            }
            _ => Err(Error::unexpected("record type")),
        }
    }

    /// Ask the peer to replace its key before it reaches the AEAD limit (its job, but
    /// cheap insurance).
    fn after_protected_record(&mut self) -> Result<()> {
        let over = self
            .rx
            .key
            .as_ref()
            .is_some_and(|k| k.sequence() >= self.limit());
        if over && !self.update_requested && !self.write_closed {
            self.update_requested = true;
            self.send_key_update(true)?;
        }
        Ok(())
    }

    /// Consumes every complete handshake message in `buf`.
    fn handshake_messages(&mut self, buf: &mut Vec<u8>) -> Result<()> {
        let mut at = 0;
        let r = loop {
            let rest = &buf[at..];
            if rest.len() < 4 {
                break Ok(());
            }
            let len = (rest[1] as usize) << 16 | (rest[2] as usize) << 8 | rest[3] as usize;
            if len > self.config.limits.max_handshake_message {
                break Err(Error::decode("handshake message too large"));
            }
            if rest.len() < 4 + len {
                break Ok(());
            }
            let typ = rest[0];
            // Handshake messages must not span a key change (5.1): the messages after which
            // the server's key changes must end their record. Checked before handling them,
            // so nothing is committed.
            if matches!(typ, SERVER_HELLO | FINISHED | KEY_UPDATE) && rest.len() != 4 + len {
                break Err(Error::unexpected("handshake data spans a key change"));
            }
            let msg = &buf[at..at + 4 + len];
            at += 4 + len;
            if let Err(e) = self.handshake_message(typ, msg) {
                break Err(e);
            }
        };
        buf.drain(..at.min(buf.len()));
        r
    }

    /// One handshake message (`msg` includes its 4-byte header).
    fn handshake_message(&mut self, typ: u8, msg: &[u8]) -> Result<()> {
        let body = &msg[4..];
        match (self.state, typ) {
            (State::WaitServerHello, SERVER_HELLO) => self.server_hello(body, msg),
            (State::WaitEncryptedExtensions, ENCRYPTED_EXTENSIONS) => {
                self.encrypted_extensions(body, msg)
            }
            (State::WaitCertificate { requested: false }, CERTIFICATE_REQUEST) => {
                self.certificate_request(body, msg)
            }
            (State::WaitCertificate { .. }, CERTIFICATE) => self.certificate(body, msg),
            (State::WaitCertificateVerify, CERTIFICATE_VERIFY) => {
                self.certificate_verify(body, msg)
            }
            (State::WaitFinished, FINISHED) => self.server_finished(body, msg),
            (State::Connected, NEW_SESSION_TICKET) => new_session_ticket(body),
            (State::Connected, KEY_UPDATE) => self.received_key_update(body),
            _ => Err(Error::unexpected("handshake message out of order")),
        }
    }

    fn hs(&mut self) -> Result<&mut Hs> {
        self.hs
            .as_deref_mut()
            .ok_or(Error::Internal("handshake state gone"))
    }

    fn client_hello(&self) -> Result<Vec<u8>> {
        let hs = self.hs.as_deref().expect("handshake state");
        let mut m = vec![CLIENT_HELLO];
        let body = begin(&mut m, 3);
        put_u16(&mut m, 0x0303);
        m.extend_from_slice(&hs.random);
        m.push(32);
        m.extend_from_slice(&hs.session_id);
        let s = begin(&mut m, 2);
        for suite in &self.config.suites {
            put_u16(&mut m, suite.code());
        }
        end(&mut m, s, 2);
        m.extend_from_slice(&[1, 0]); // legacy_compression_methods: null
        let exts = begin(&mut m, 2);
        if let ServerName::Dns(name) = &self.name {
            put_u16(&mut m, EXT_SERVER_NAME);
            let e = begin(&mut m, 2);
            let l = begin(&mut m, 2);
            m.push(0); // host_name
            let n = begin(&mut m, 2);
            m.extend_from_slice(name.as_bytes());
            end(&mut m, n, 2);
            end(&mut m, l, 2);
            end(&mut m, e, 2);
        }
        put_u16(&mut m, EXT_SUPPORTED_VERSIONS);
        m.extend_from_slice(&[0, 3, 2, 0x03, 0x04]);
        put_u16(&mut m, EXT_SUPPORTED_GROUPS);
        m.extend_from_slice(&[0, 4, 0, 2, 0x00, 0x1d]);
        put_u16(&mut m, EXT_SIGNATURE_ALGORITHMS);
        let e = begin(&mut m, 2);
        let l = begin(&mut m, 2);
        for s in scheme::SIGNATURE_ALGORITHMS {
            put_u16(&mut m, *s);
        }
        end(&mut m, l, 2);
        end(&mut m, e, 2);
        put_u16(&mut m, EXT_KEY_SHARE);
        if hs.share_sent {
            m.extend_from_slice(&[0, 38, 0, 36, 0x00, 0x1d, 0, 32]);
            m.extend_from_slice(hs.key.public_key().as_bytes());
        } else {
            // An empty client_shares list (the test-only probe).
            m.extend_from_slice(&[0, 2, 0, 0]);
        }
        if !self.config.alpn.is_empty() {
            put_u16(&mut m, EXT_ALPN);
            let e = begin(&mut m, 2);
            let l = begin(&mut m, 2);
            for p in &self.config.alpn {
                m.push(p.len() as u8);
                m.extend_from_slice(p);
            }
            end(&mut m, l, 2);
            end(&mut m, e, 2);
        }
        if let Some(c) = &hs.cookie {
            if c.len() > u16::MAX as usize - 2 {
                return Err(Error::decode("HelloRetryRequest cookie too large"));
            }
            put_u16(&mut m, EXT_COOKIE);
            let e = begin(&mut m, 2);
            let l = begin(&mut m, 2);
            m.extend_from_slice(c);
            end(&mut m, l, 2);
            end(&mut m, e, 2);
        }
        if m.len() - exts > u16::MAX as usize {
            return Err(Error::decode("ClientHello extensions exceed 65535 bytes"));
        }
        end(&mut m, exts, 2);
        end(&mut m, body, 3);
        Ok(m)
    }

    /// Did our ClientHello carry this extension?
    fn sent_extension(&self, t: u16) -> bool {
        match t {
            EXT_SERVER_NAME => matches!(self.name, ServerName::Dns(_)),
            EXT_ALPN => !self.config.alpn.is_empty(),
            EXT_COOKIE => self.hs.as_ref().is_some_and(|h| h.cookie.is_some()),
            EXT_SUPPORTED_VERSIONS
            | EXT_SUPPORTED_GROUPS
            | EXT_SIGNATURE_ALGORITHMS
            | EXT_KEY_SHARE => true,
            _ => false,
        }
    }

    /// An extension that may not appear in this message: `unsupported_extension` if we never
    /// offered it, else `illegal_parameter` (4.2).
    fn misplaced(&self, t: u16) -> Error {
        if self.sent_extension(t) {
            Error::illegal("extension not allowed in this message")
        } else {
            Error::proto(alert::UNSUPPORTED_EXTENSION, "unsolicited extension")
        }
    }

    fn server_hello(&mut self, body: &[u8], msg: &[u8]) -> Result<()> {
        let mut r = Reader::new(body);
        let legacy_version = r.u16()?;
        let random: [u8; 32] = r
            .take(32)?
            .try_into()
            .map_err(|_| Error::decode("random"))?;
        let sid = r.vec8()?;
        let suite_code = r.u16()?;
        let compression = r.u8()?;
        // A TLS 1.2 (or older) ServerHello may end here (no extensions at all).
        let exts = if r.is_empty() { &[][..] } else { r.vec16()? };
        r.finish()?;
        let exts = parse_extensions(exts)?;
        let version = match find(&exts, EXT_SUPPORTED_VERSIONS) {
            Some(v) => {
                let mut vr = Reader::new(v);
                let v = vr.u16()?;
                vr.finish()?;
                Some(v)
            }
            None => None,
        };
        if version.is_none() {
            // The server picked TLS 1.2 or older. A TLS 1.3 server doing so because someone
            // removed our offer says so in the random (4.1.3).
            let tail: [u8; 8] = random[24..].try_into().unwrap_or([0; 8]);
            if tail == DOWNGRADE_TLS12 || tail == DOWNGRADE_TLS11 {
                return Err(Error::Downgrade);
            }
            return Err(Error::ProtocolVersion);
        }
        if version != Some(TLS13) {
            return Err(Error::illegal("server selected a version we did not offer"));
        }
        if legacy_version != 0x0303 {
            return Err(Error::illegal("legacy_version"));
        }
        let hs = self.hs()?;
        if sid != hs.session_id {
            return Err(Error::illegal("legacy_session_id_echo"));
        }
        if compression != 0 {
            return Err(Error::illegal("compression method"));
        }
        let suite = CipherSuite::from_code(suite_code)
            .filter(|s| self.config.suites.contains(s))
            .ok_or(Error::illegal("cipher suite not offered"))?;
        if random == HRR_RANDOM {
            return self.hello_retry_request(suite, &exts, msg);
        }
        let hs = self.hs()?;
        if hs.hrr_suite.is_some_and(|s| s != suite) {
            return Err(Error::illegal(
                "cipher suite differs from the HelloRetryRequest",
            ));
        }
        let mut share = None;
        for &(t, v) in &exts {
            match t {
                EXT_SUPPORTED_VERSIONS => {}
                EXT_KEY_SHARE => share = Some(v),
                t => return Err(self.misplaced(t)),
            }
        }
        let share = share.ok_or(Error::proto(alert::MISSING_EXTENSION, "no key_share"))?;
        let mut kr = Reader::new(share);
        let group = kr.u16()?;
        let peer = kr.vec16()?;
        kr.finish()?;
        if group != X25519 || !self.hs()?.share_sent {
            return Err(Error::illegal("key_share group not offered"));
        }
        let peer: [u8; 32] = peer
            .try_into()
            .map_err(|_| Error::illegal("x25519 key share length"))?;
        let alg = suite.hash();
        let hs = self.hs()?;
        let mut transcript = match hs.transcript.take() {
            Some(t) => t,
            None => {
                let mut t = Transcript::new(alg);
                t.update(&hs.client_hello1);
                t
            }
        };
        if transcript.alg() != alg {
            return Err(Error::Internal("transcript hash"));
        }
        transcript.update(msg);
        let salt = handshake_salt(alg);
        let hs_secret = hs
            .key
            .agree(&PublicKey(peer), |shared| {
                extract(alg, salt.as_bytes(), shared)
            })
            .map_err(|_| Error::illegal("x25519 shared secret is zero"))?;
        let th = transcript.current();
        let c_hs = derive_secret(alg, &hs_secret, b"c hs traffic", th.as_bytes());
        let s_hs = derive_secret(alg, &hs_secret, b"s hs traffic", th.as_bytes());
        let need_ccs = !hs.ccs_sent;
        hs.ccs_sent = true;
        self.rx.key = Some(Opener::new(suite, &s_hs));
        // Our next records are protected; the middlebox-compatibility ChangeCipherSpec goes
        // first, unprotected (appendix D.4), unless a HelloRetryRequest already sent it.
        if need_ccs {
            self.tx.push(CHANGE_CIPHER_SPEC, &[1])?;
        }
        self.tx.key = Some(Sealer::new(suite, &c_hs));
        let hs = self.hs()?;
        hs.transcript = Some(transcript);
        hs.c_hs = Some(c_hs);
        hs.s_hs = Some(s_hs);
        hs.hs_secret = Some(hs_secret);
        hs.client_hello1 = Vec::new();
        self.suite = Some(suite);
        self.state = State::WaitEncryptedExtensions;
        Ok(())
    }

    fn hello_retry_request(
        &mut self,
        suite: CipherSuite,
        exts: &[(u16, &[u8])],
        msg: &[u8],
    ) -> Result<()> {
        if self.hs()?.hrr_suite.is_some() {
            return Err(Error::unexpected("second HelloRetryRequest"));
        }
        let mut cookie = None;
        let mut group = None;
        for &(t, v) in exts {
            match t {
                EXT_SUPPORTED_VERSIONS => {}
                EXT_COOKIE => {
                    let mut r = Reader::new(v);
                    let c = r.vec16()?;
                    r.finish()?;
                    if c.is_empty() {
                        return Err(Error::decode("empty cookie"));
                    }
                    cookie = Some(c.to_vec());
                }
                EXT_KEY_SHARE => {
                    let mut r = Reader::new(v);
                    group = Some(r.u16()?);
                    r.finish()?;
                }
                t => return Err(self.misplaced(t)),
            }
        }
        let share_sent = self.hs()?.share_sent;
        match group {
            // A group we already sent a share for, or one we do not have, cannot succeed
            // (4.1.4). x25519 is our only group: legitimate only when no share went out.
            Some(X25519) if !share_sent => {}
            Some(X25519) => {
                return Err(Error::illegal(
                    "HelloRetryRequest for the group already offered",
                ));
            }
            Some(g) => return Err(Error::UnsupportedGroup(g)),
            None if !share_sent => {
                return Err(Error::illegal("HelloRetryRequest without a group"));
            }
            None => {}
        }
        if group.is_none() && cookie.is_none() {
            return Err(Error::illegal("HelloRetryRequest that changes nothing"));
        }
        let alg = suite.hash();
        let hs = self.hs()?;
        let mut t = Transcript::restart_with_message_hash(alg, &hs.client_hello1);
        t.update(msg);
        hs.cookie = cookie;
        hs.hrr_suite = Some(suite);
        hs.share_sent = true;
        self.saw_hrr = true;
        let ch2 = self.client_hello()?;
        let hs = self.hs()?;
        t.update(&ch2);
        hs.transcript = Some(t);
        hs.ccs_sent = true;
        self.tx.push(CHANGE_CIPHER_SPEC, &[1])?;
        self.tx.push(HANDSHAKE, &ch2)?;
        Ok(())
    }

    fn transcript(&mut self) -> Result<&mut Transcript> {
        self.hs()?
            .transcript
            .as_mut()
            .ok_or(Error::Internal("no transcript"))
    }

    fn encrypted_extensions(&mut self, body: &[u8], msg: &[u8]) -> Result<()> {
        let mut r = Reader::new(body);
        let exts = parse_extensions(r.vec16()?)?;
        r.finish()?;
        for &(t, v) in &exts {
            if !self.sent_extension(t) {
                return Err(Error::proto(
                    alert::UNSUPPORTED_EXTENSION,
                    "unsolicited extension",
                ));
            }
            match t {
                EXT_SERVER_NAME if v.is_empty() => {}
                EXT_SERVER_NAME => return Err(Error::decode("server_name response")),
                EXT_SUPPORTED_GROUPS => {}
                EXT_ALPN => {
                    let mut ar = Reader::new(v);
                    let mut list = Reader::new(ar.vec16()?);
                    ar.finish()?;
                    let p = list.vec8()?;
                    list.finish()?;
                    if !self.config.alpn.iter().any(|o| o.as_slice() == p) {
                        return Err(Error::illegal("ALPN protocol not offered"));
                    }
                    self.alpn = Some(p.to_vec());
                }
                t => return Err(self.misplaced(t)),
            }
        }
        self.transcript()?.update(msg);
        self.state = State::WaitCertificate { requested: false };
        Ok(())
    }

    fn certificate_request(&mut self, body: &[u8], msg: &[u8]) -> Result<()> {
        let mut r = Reader::new(body);
        let context = r.vec8()?;
        let exts = parse_extensions(r.vec16()?)?;
        r.finish()?;
        if !context.is_empty() {
            return Err(Error::illegal("certificate_request_context"));
        }
        if find(&exts, EXT_SIGNATURE_ALGORITHMS).is_none() {
            return Err(Error::proto(
                alert::MISSING_EXTENSION,
                "certificate request without signature_algorithms",
            ));
        }
        // Other extensions of a CertificateRequest are ignored (4.3.2). We have no client
        // certificate: an empty Certificate answers (4.4.2).
        self.hs()?.cert_requested = true;
        self.transcript()?.update(msg);
        self.state = State::WaitCertificate { requested: true };
        Ok(())
    }

    fn certificate(&mut self, body: &[u8], msg: &[u8]) -> Result<()> {
        let mut r = Reader::new(body);
        let context = r.vec8()?;
        let mut list = Reader::new(r.vec24()?);
        r.finish()?;
        if !context.is_empty() {
            return Err(Error::illegal("certificate_request_context"));
        }
        let mut chain: Vec<&[u8]> = Vec::new();
        while !list.is_empty() {
            let cert = list.vec24()?;
            let exts = list.vec16()?;
            if cert.is_empty() {
                return Err(Error::decode("empty certificate"));
            }
            // We requested no OCSP stapling or SCTs: any entry extension is unsolicited.
            if !parse_extensions(exts)?.is_empty() {
                return Err(Error::proto(
                    alert::UNSUPPORTED_EXTENSION,
                    "certificate entry extension",
                ));
            }
            if chain.len() > 16 {
                return Err(Error::Certificate(x509::CertError::ChainTooLong));
            }
            chain.push(cert);
        }
        if chain.is_empty() {
            return Err(Error::decode("empty certificate list"));
        }
        let key = x509::verify_server_chain(&chain, &self.name, self.now, &*self.config.roots)
            .map_err(Error::Certificate)?;
        self.server_key_desc = Some(key.describe());
        self.hs()?.server_key = Some(key);
        self.transcript()?.update(msg);
        self.state = State::WaitCertificateVerify;
        Ok(())
    }

    fn certificate_verify(&mut self, body: &[u8], msg: &[u8]) -> Result<()> {
        let mut r = Reader::new(body);
        let sig_scheme = r.u16()?;
        let sig = r.vec16()?;
        r.finish()?;
        let th = self.transcript()?.current();
        // 4.4.3: 64 spaces, the context string, a zero byte, the transcript hash.
        let mut content = Vec::with_capacity(64 + 34 + 48);
        content.extend_from_slice(&[0x20; 64]);
        content.extend_from_slice(b"TLS 1.3, server CertificateVerify\0");
        content.extend_from_slice(th.as_bytes());
        let key = self
            .hs()?
            .server_key
            .as_ref()
            .ok_or(Error::Internal("no server key"))?;
        key.verify_tls13(sig_scheme, &content, sig)
            .map_err(Error::Certificate)?;
        self.transcript()?.update(msg);
        self.state = State::WaitFinished;
        Ok(())
    }

    fn server_finished(&mut self, body: &[u8], msg: &[u8]) -> Result<()> {
        let suite = self.suite.ok_or(Error::Internal("no suite"))?;
        let alg = suite.hash();
        let th = self.transcript()?.current();
        let hs = self.hs()?;
        let s_hs = hs.s_hs.as_ref().ok_or(Error::Internal("no secret"))?;
        let expected = finished_value(alg, s_hs, th.as_bytes());
        if !ct::eq_bytes(expected.as_bytes(), body).into_bool() {
            return Err(Error::proto(
                alert::DECRYPT_ERROR,
                "server Finished does not verify",
            ));
        }
        // Application secrets: the transcript through the server Finished (7.1).
        let t = hs
            .transcript
            .as_mut()
            .ok_or(Error::Internal("no transcript"))?;
        t.update(msg);
        let th = t.current();
        let hs_secret = hs.hs_secret.as_ref().ok_or(Error::Internal("no secret"))?;
        let master = master_secret(alg, hs_secret);
        let c_ap = derive_secret(alg, &master, b"c ap traffic", th.as_bytes());
        let s_ap = derive_secret(alg, &master, b"s ap traffic", th.as_bytes());
        self.rx.key = Some(Opener::new(suite, &s_ap));
        // Our second flight, under the client handshake key: [empty Certificate] Finished.
        let hs = self.hs()?;
        if hs.cert_requested {
            let m = [CERTIFICATE, 0, 0, 4, 0, 0, 0, 0];
            hs.transcript
                .as_mut()
                .ok_or(Error::Internal("no transcript"))?
                .update(&m);
            self.tx.push(HANDSHAKE, &m)?;
        }
        let hs = self.hs()?;
        let th = hs
            .transcript
            .as_ref()
            .ok_or(Error::Internal("no transcript"))?
            .current();
        let c_hs = hs.c_hs.as_ref().ok_or(Error::Internal("no secret"))?;
        let fin = finished_value(alg, c_hs, th.as_bytes());
        let mut m = vec![FINISHED];
        put_u24(&mut m, alg.output_len());
        m.extend_from_slice(fin.as_bytes());
        self.tx.push(HANDSHAKE, &m)?;
        self.tx.key = Some(Sealer::new(suite, &c_ap));
        self.c_ap = Some(c_ap);
        self.s_ap = Some(s_ap);
        self.hs = None;
        self.state = State::Connected;
        Ok(())
    }

    fn received_key_update(&mut self, body: &[u8]) -> Result<()> {
        let request = match body {
            [0] => false,
            [1] => true,
            [_] => return Err(Error::illegal("KeyUpdate request_update")),
            _ => return Err(Error::decode("KeyUpdate length")),
        };
        let suite = self.suite.ok_or(Error::Internal("no suite"))?;
        let s = self.s_ap.as_ref().ok_or(Error::Internal("no secret"))?;
        let next = next_traffic_secret(suite.hash(), s);
        self.rx.key = Some(Opener::new(suite, &next));
        self.s_ap = Some(next);
        self.update_requested = false;
        self.key_updates_received += 1;
        // 4.6.3: answered before our next application data (in `write`). After our
        // close_notify we send nothing (the peer will not read it anyway).
        if request && !self.write_closed {
            self.update_owed = true;
        }
        Ok(())
    }

    fn send_key_update(&mut self, request_peer: bool) -> Result<()> {
        let suite = self.suite.ok_or(Error::Internal("no suite"))?;
        self.tx
            .push(HANDSHAKE, &[KEY_UPDATE, 0, 0, 1, request_peer as u8])?;
        let c = self.c_ap.as_ref().ok_or(Error::Internal("no secret"))?;
        let next = next_traffic_secret(suite.hash(), c);
        self.tx.key = Some(Sealer::new(suite, &next));
        self.c_ap = Some(next);
        self.key_updates_sent += 1;
        // Any KeyUpdate of ours answers a pending request.
        self.update_owed = false;
        Ok(())
    }
}

/// NewSessionTicket (4.6.1): checked for well-formedness, then dropped (no resumption).
fn new_session_ticket(body: &[u8]) -> Result<()> {
    let mut r = Reader::new(body);
    r.u32()?; // ticket_lifetime
    r.u32()?; // ticket_age_add
    r.vec8()?; // ticket_nonce
    if r.vec16()?.is_empty() {
        return Err(Error::decode("empty ticket"));
    }
    parse_extensions(r.vec16()?)?;
    r.finish()
}

/// An extension block: (type, body) pairs, no type twice (4.2).
fn parse_extensions(b: &[u8]) -> Result<Vec<(u16, &[u8])>> {
    let mut r = Reader::new(b);
    let mut v: Vec<(u16, &[u8])> = Vec::new();
    while !r.is_empty() {
        let t = r.u16()?;
        let body = r.vec16()?;
        if v.iter().any(|&(u, _)| u == t) {
            return Err(Error::illegal("duplicate extension"));
        }
        if v.len() == MAX_EXTENSIONS {
            return Err(Error::decode("too many extensions"));
        }
        v.push((t, body));
    }
    Ok(v)
}

fn find<'a>(exts: &[(u16, &'a [u8])], t: u16) -> Option<&'a [u8]> {
    exts.iter().find(|&&(u, _)| u == t).map(|&(_, b)| b)
}

impl core::fmt::Debug for Client {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Client")
            .field("state", &self.state)
            .field("suite", &self.suite)
            .field("err", &self.err)
            .finish_non_exhaustive()
    }
}
