//! TLS 1.3 client connections over TCP: [`TlsStream`], the `vibe-tls` state machine driven
//! by a [`TcpStream`], with the system trust store, the kernel CSPRNG and the wall clock.
//!
//! ```ignore
//! use vibe_rt::tls::TlsStream;
//! let mut s = TlsStream::connect("example.org", 443, None)?;
//! s.write_all(b"GET / HTTP/1.1\r\nHost: example.org\r\nConnection: close\r\n\r\n")?;
//! let mut page = alloc::vec::Vec::new();
//! s.read_to_end(&mut page)?; // Err(Tls(Truncated)) if the server never said close_notify
//! ```
//!
//! * **Trust store** ([`system_roots`]): `/etc/ssl/roots.bin` from the system image (built by
//!   xtask from the build host's CA bundle; mapped zero-copy, indexed by subject, certificates
//!   parsed only when a chain needs them) plus every certificate in `/data/etc/ssl/certs/*.pem`
//!   (the user's own roots). Loaded once per process, on first use. No store at all means
//!   every server is untrusted: HTTPS fails closed.
//! * **Randomness**: a fresh 32-byte seed from the kernel CSPRNG per connection; no entropy
//!   source is [`TlsError::NoEntropy`] before anything is sent.
//! * **Time**: the wall clock (`time::wall_clock_ns`); none is [`TlsError::NoTime`].
//!
//! Blocking calls honour the stream's deadline ([`TlsStream::set_deadline`]). For event loops
//! the stream is also usable without blocking: wait on [`AsHandle::as_handle`] (`READABLE`,
//! and `WRITABLE` while [`TlsStream::wants_write`]), then [`TlsStream::try_read`] /
//! [`TlsStream::try_flush`] / [`TlsStream::try_write`]; the handshake too
//! ([`TlsStream::start`], then [`TlsStream::try_handshake`] until it says done). Both ways run
//! the same protocol with the same checks.
//!
//! * **Image roots only** ([`config_system_only`], [`image_roots`]): `/etc/ssl/roots.bin`
//!   without the user's certificates, which any program can write — for connections that
//!   carry a credential (the agent's stored API key).

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;

use vibe_crypto::rand::Csprng;
use vibe_crypto::zeroize::Zeroize;
use vibe_tls::roots::RootStore;
use vibe_tls::{Client, Config};

use crate::error::Error;
use crate::handle::{AsHandle, Handle};
use crate::net::{HttpNetError, Resolver, SocketAddr, TcpStream};
use crate::sync::Once;
use crate::time::{Duration, Instant};

pub use vibe_tls::Error as ProtocolError;
pub use vibe_tls::x509::CertError;

/// The system trust store file (in the read-only image).
pub const ROOTS_FILE: &str = "/etc/ssl/roots.bin";
/// The user's extra trust anchors (PEM files).
pub const USER_ROOTS_DIR: &str = "/data/etc/ssl/certs";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TlsError {
    /// The transport failed (connect, read, write, timeout).
    Io(Error),
    /// The TLS protocol or the server's certificate failed.
    Tls(ProtocolError),
    /// No entropy source: no key can be made (fails closed).
    NoEntropy,
    /// No wall clock: certificate validity cannot be checked (fails closed).
    NoTime,
}

impl TlsError {
    /// The certificate error, if that is what failed.
    pub fn certificate(&self) -> Option<CertError> {
        match self {
            TlsError::Tls(ProtocolError::Certificate(c)) => Some(*c),
            _ => None,
        }
    }
}

impl From<Error> for TlsError {
    fn from(e: Error) -> Self {
        TlsError::Io(e)
    }
}

impl From<ProtocolError> for TlsError {
    fn from(e: ProtocolError) -> Self {
        TlsError::Tls(e)
    }
}

impl fmt::Display for TlsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TlsError::Io(e) => write!(f, "{}", crate::net::error_text(*e)),
            TlsError::Tls(e) => write!(f, "{e}"),
            TlsError::NoEntropy => f.write_str("no entropy source: TLS cannot make keys"),
            TlsError::NoTime => {
                f.write_str("no wall clock: certificate validity cannot be checked")
            }
        }
    }
}

pub type Result<T> = core::result::Result<T, TlsError>;

/// What kind of failure a TLS error is, for tools that report them (exit codes, wording).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Problem {
    /// The chain does not lead to a trusted root (or the store is empty).
    Untrusted,
    /// The certificate is not valid for the requested host name or address.
    HostMismatch,
    Expired,
    NotYetValid,
    /// Any other certificate problem (weak key or algorithm, bad signature, usage...).
    BadCertificate,
    /// The server does not speak TLS 1.3 (or a downgrade was detected).
    NoTls13,
    /// The handshake or the protocol failed otherwise (alerts, malformed messages).
    Protocol,
    /// The connection ended without close_notify.
    Truncated,
    NoEntropy,
    NoTime,
    /// The transport failed.
    Io,
}

/// Classifies a protocol error.
pub fn problem(e: &ProtocolError) -> Problem {
    use vibe_tls::error::alert;
    match e {
        ProtocolError::Certificate(c) => match c {
            CertError::UnknownIssuer => Problem::Untrusted,
            CertError::HostnameMismatch | CertError::BadServerName => Problem::HostMismatch,
            CertError::Expired => Problem::Expired,
            CertError::NotYetValid => Problem::NotYetValid,
            _ => Problem::BadCertificate,
        },
        ProtocolError::ProtocolVersion
        | ProtocolError::Downgrade
        | ProtocolError::AlertReceived(alert::PROTOCOL_VERSION) => Problem::NoTls13,
        ProtocolError::Truncated {
            in_handshake: false,
        } => Problem::Truncated,
        _ => Problem::Protocol,
    }
}

impl TlsError {
    pub fn problem(&self) -> Problem {
        match self {
            TlsError::Io(_) => Problem::Io,
            TlsError::Tls(e) => problem(e),
            TlsError::NoEntropy => Problem::NoEntropy,
            TlsError::NoTime => Problem::NoTime,
        }
    }
}

static ROOTS: Once<Arc<RootStore>> = Once::new();
static IMAGE_ROOTS: Once<Arc<RootStore>> = Once::new();

/// The system trust store (loaded on first use; see the module docs).
pub fn system_roots() -> Arc<RootStore> {
    ROOTS.get_or_init(|| Arc::new(load_roots())).clone()
}

/// The image's trust anchors only (`/etc/ssl/roots.bin`), without the user's certificates in
/// `/data/etc/ssl/certs` (any program can write those): for connections that carry a
/// credential.
pub fn image_roots() -> Arc<RootStore> {
    IMAGE_ROOTS
        .get_or_init(|| Arc::new(load_image_roots()))
        .clone()
}

fn load_image_roots() -> RootStore {
    match crate::fs::map_static(ROOTS_FILE) {
        Ok(b) => match RootStore::from_static(b) {
            Ok(s) => s,
            Err(e) => {
                log(&alloc::format!(
                    "tls: {ROOTS_FILE} is unusable ({e}): no system trust anchors"
                ));
                RootStore::new()
            }
        },
        Err(Error::NOT_FOUND) => RootStore::new(),
        Err(e) => {
            log(&alloc::format!(
                "tls: {ROOTS_FILE} cannot be read ({}): no system trust anchors",
                e.name()
            ));
            RootStore::new()
        }
    }
}

fn load_roots() -> RootStore {
    let mut store = load_image_roots();
    // The user's own certificates: a CA (cA=TRUE, keyCertSign if keyUsage, serverAuth or
    // anyExtendedKeyUsage if extKeyUsage) may issue; anything else is pinned (accepted only as
    // the exact certificate a server presents). Whoever can write this directory controls
    // HTTPS trust: every certificate is logged, file names and subjects escaped (no terminal
    // control, bidi or zero-width characters), at most PER_FILE lines per file and TOTAL in
    // all, then a summary line with every count.
    const PER_FILE: usize = 16;
    const TOTAL: usize = 64;
    const NAME_MAX: usize = 120;
    let (mut ca, mut pinned, mut refused, mut shown, mut hidden) = (0, 0, 0, 0usize, 0usize);
    let mut line = |shown_here: &mut usize, text: alloc::string::String| {
        if *shown_here < PER_FILE && shown < TOTAL {
            *shown_here += 1;
            shown += 1;
            log(&text);
        } else {
            hidden += 1;
        }
    };
    if let Ok(dir) = crate::fs::read_dir(USER_ROOTS_DIR) {
        for e in dir.flatten() {
            if !e.name.ends_with(".pem") {
                continue;
            }
            let path = alloc::format!("{USER_ROOTS_DIR}/{}", e.name);
            let shown_path = alloc::format!(
                "{USER_ROOTS_DIR}/{}",
                vibe_tls::x509::name::escape_for_log(e.name.as_bytes(), NAME_MAX)
            );
            let mut here = 0;
            let Ok(text) = crate::fs::read(&path) else {
                line(
                    &mut here,
                    alloc::format!("tls: {shown_path}: unreadable, ignored"),
                );
                continue;
            };
            let added = store.add_pem(&text);
            if added.is_empty() {
                line(
                    &mut here,
                    alloc::format!("tls: {shown_path}: no certificate in it, ignored"),
                );
            }
            for a in added {
                let subject = vibe_tls::x509::cert::subject_of(&a.der)
                    .map(vibe_tls::x509::name::describe)
                    .unwrap_or_else(|| alloc::string::String::from("<unreadable subject>"));
                let fp = fingerprint(&a.der);
                let text = match a.outcome {
                    Ok(vibe_tls::roots::UserCert::Ca) => {
                        ca += 1;
                        alloc::format!("tls: {shown_path}: trusting CA {subject} (SHA-256 {fp})")
                    }
                    Ok(vibe_tls::roots::UserCert::Pinned) => {
                        pinned += 1;
                        alloc::format!(
                            "tls: {shown_path}: trusting pinned server certificate {subject} \
                             (SHA-256 {fp}; not a CA: {})",
                            a.why.unwrap_or("-")
                        )
                    }
                    Err(err) => {
                        refused += 1;
                        alloc::format!("tls: {shown_path}: refused {subject} (SHA-256 {fp}): {err}")
                    }
                };
                line(&mut here, text);
            }
        }
    }
    if ca + pinned + refused > 0 || hidden > 0 {
        log(&alloc::format!(
            "tls: user certificates: {ca} CA, {pinned} pinned, {refused} refused{}",
            if hidden > 0 {
                alloc::format!(" ({hidden} more lines not shown)")
            } else {
                alloc::string::String::new()
            }
        ));
    }
    store
}

/// A line in the system log (the console), not in the program's output.
fn log(line: &str) {
    let mut b = alloc::vec::Vec::with_capacity(line.len() + 1);
    b.extend_from_slice(line.as_bytes());
    b.push(b'\n');
    let _ = crate::sys::debug_write(&b);
}

/// `ab:cd:...` SHA-256 of a certificate.
fn fingerprint(der: &[u8]) -> alloc::string::String {
    use core::fmt::Write;
    use vibe_crypto::hash::{Hash, Sha256};
    let mut s = alloc::string::String::new();
    for (i, b) in Sha256::digest(der).iter().enumerate() {
        let _ = write!(s, "{}{b:02x}", if i > 0 { ":" } else { "" });
    }
    s
}

/// A client configuration with the system roots and these ALPN protocols.
pub fn config(alpn: &[&[u8]]) -> Arc<Config> {
    let mut c = Config::new(system_roots());
    c.alpn = alpn.iter().map(|p| p.to_vec()).collect();
    Arc::new(c)
}

/// A client configuration trusting the image's roots only ([`image_roots`]), for
/// connections that carry a credential.
pub fn config_system_only(alpn: &[&[u8]]) -> Arc<Config> {
    let mut c = Config::new(image_roots());
    c.alpn = alpn.iter().map(|p| p.to_vec()).collect();
    Arc::new(c)
}

fn now_unix() -> Result<u64> {
    crate::time::wall_clock_ns()
        .map(|ns| ns / 1_000_000_000)
        .map_err(|_| TlsError::NoTime)
}

/// A TLS connection over TCP.
pub struct TlsStream {
    tcp: TcpStream,
    tls: Client,
    /// The transport reached end of stream (after which reads only drain).
    eof: bool,
}

impl TlsStream {
    /// Resolves `host`, connects to `port` and completes the handshake (certificate valid
    /// for `host`, a DNS name or dotted IPv4 address), all before `deadline`. ALPN
    /// `http/1.1` is not offered: use [`TlsStream::handshake`] with [`config`] for that.
    pub fn connect(host: &str, port: u16, deadline: Option<Instant>) -> Result<TlsStream> {
        let addrs = Resolver::system().resolve(host)?;
        let mut last = Error::UNREACHABLE;
        for a in addrs {
            match TcpStream::connect_deadline(SocketAddr::v4(a, port), deadline) {
                Ok(mut tcp) => {
                    tcp.set_deadline(deadline);
                    return TlsStream::handshake(tcp, host, config(&[]));
                }
                Err(e) => last = e,
            }
        }
        Err(TlsError::Io(last))
    }

    /// The protocol state for `host`, with the ClientHello queued (nothing sent yet).
    fn new_client(tcp: TcpStream, host: &str, config: Arc<Config>) -> Result<TlsStream> {
        let now = now_unix()?;
        let mut seed = [0u8; 32];
        if crate::random::fill(&mut seed).is_err() {
            return Err(TlsError::NoEntropy);
        }
        let mut rng = Csprng::new(&seed);
        seed.zeroize();
        let tls = Client::new(config, host, now, &mut rng)?;
        drop(rng);
        Ok(TlsStream {
            tcp,
            tls,
            eof: false,
        })
    }

    /// Runs the handshake for `host` over an open TCP connection (its deadline applies).
    pub fn handshake(tcp: TcpStream, host: &str, config: Arc<Config>) -> Result<TlsStream> {
        let mut s = TlsStream::new_client(tcp, host, config)?;
        while s.tls.is_handshaking() {
            s.flush()?;
            if !s.fill()? {
                break;
            }
        }
        s.flush()?;
        if s.tls.is_handshaking() {
            return Err(TlsError::Tls(ProtocolError::Truncated {
                in_handshake: true,
            }));
        }
        Ok(s)
    }

    /// The protocol state (suite, ALPN, server key).
    pub fn session(&self) -> &Client {
        &self.tls
    }

    /// No read or write blocks past `deadline`.
    pub fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.tcp.set_deadline(deadline);
    }

    pub fn set_read_timeout(&mut self, t: Option<Duration>) {
        self.tcp.set_read_timeout(t);
    }

    /// Sends what the TLS layer queued (blocking).
    pub fn flush(&mut self) -> Result<()> {
        while !self.tls.output().is_empty() {
            let n = self.tcp.write(self.tls.output())?;
            self.tls.consume_output(n);
        }
        Ok(())
    }

    /// One blocking read from the socket into the TLS layer. `Ok(false)` at end of stream
    /// (after the server's close_notify; otherwise the TLS error says truncation).
    fn fill(&mut self) -> Result<bool> {
        if self.eof {
            return Ok(false);
        }
        if self.tls.input_space().is_empty() {
            // An error, or the server's close_notify; nothing else leaves the buffer full
            // (a full buffer holds a complete record, which `input_filled` handled).
            if let Some(e) = self.tls.error() {
                return Err(e.into());
            }
            if self.tls.peer_closed() {
                return Ok(false);
            }
            return Err(TlsError::Tls(ProtocolError::Internal(
                "receive buffer full",
            )));
        }
        match self.tcp.read(self.tls.input_space()) {
            Ok(0) | Err(Error::CONN_RESET) | Err(Error::PEER_CLOSED) => {
                self.eof = true;
                self.tls.input_eof()?;
                Ok(false)
            }
            Ok(n) => {
                let r = self.tls.input_filled(n);
                // A fatal alert we queued goes out before the error is reported.
                let _ = self.flush();
                r?;
                Ok(true)
            }
            Err(e) => Err(TlsError::Io(e)),
        }
    }

    /// Reads application data (blocking). `Ok(0)`: the server closed the connection
    /// properly (close_notify). An end without close_notify is
    /// `Err(Tls(Truncated { .. }))`.
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let n = self.tls.read(buf)?;
            // Key updates the server asked for are answered right away.
            self.flush()?;
            if n > 0 {
                return Ok(n);
            }
            if self.tls.peer_closed() || !self.fill()? {
                return Ok(0);
            }
        }
    }

    /// Reads until the end of the stream (close_notify).
    pub fn read_to_end(&mut self, out: &mut Vec<u8>) -> Result<usize> {
        let mut buf = alloc::vec![0u8; 16 * 1024];
        let start = out.len();
        loop {
            let n = self.read(&mut buf)?;
            if n == 0 {
                return Ok(out.len() - start);
            }
            out.extend_from_slice(&buf[..n]);
        }
    }

    /// Writes all of `data` (blocking).
    pub fn write_all(&mut self, mut data: &[u8]) -> Result<()> {
        while !data.is_empty() {
            let n = self.tls.write(data)?;
            data = &data[n..];
            self.flush()?;
        }
        Ok(())
    }

    /// Sends close_notify and closes the TCP write side. Reading may continue.
    pub fn shutdown(&mut self) -> Result<()> {
        self.tls.close();
        self.flush()?;
        let _ = self.tcp.shutdown(crate::net::Shutdown::Write);
        Ok(())
    }

    // ---- without blocking -------------------------------------------------------------------

    /// Starts the handshake for `host` without blocking: sends what fits of the ClientHello
    /// and returns. Drive it with [`try_handshake`](Self::try_handshake) until it is done.
    pub fn start(tcp: TcpStream, host: &str, config: Arc<Config>) -> Result<TlsStream> {
        let mut s = TlsStream::new_client(tcp, host, config)?;
        s.try_flush()?;
        Ok(s)
    }

    pub fn is_handshaking(&self) -> bool {
        self.tls.is_handshaking()
    }

    /// Advances the handshake with what has arrived, without blocking. `Ok(true)`: done (the
    /// certificate checked); `Ok(false)`: wait for `READABLE` (and `WRITABLE` while
    /// [`wants_write`](Self::wants_write)), then call again. The end of the connection
    /// before the handshake completes is `Truncated { in_handshake: true }`.
    pub fn try_handshake(&mut self) -> Result<bool> {
        loop {
            self.try_flush()?;
            if !self.tls.is_handshaking() {
                return Ok(true);
            }
            if let Some(e) = self.tls.error() {
                return Err(e.into());
            }
            if self.eof {
                return Err(TlsError::Tls(ProtocolError::Truncated {
                    in_handshake: true,
                }));
            }
            let space = self.tls.input_space();
            if space.is_empty() {
                return Err(TlsError::Tls(ProtocolError::Internal(
                    "receive buffer full",
                )));
            }
            match self.tcp.try_read(space) {
                Ok(0) | Err(Error::CONN_RESET) | Err(Error::PEER_CLOSED) => {
                    self.eof = true;
                    self.tls.input_eof()?;
                    return Err(TlsError::Tls(ProtocolError::Truncated {
                        in_handshake: true,
                    }));
                }
                Ok(n) => {
                    let r = self.tls.input_filled(n);
                    // A fatal alert we queued goes out before the error is reported.
                    let _ = self.try_flush();
                    r?;
                }
                Err(Error::SHOULD_WAIT) | Err(Error::TIMED_OUT) => return Ok(false),
                Err(e) => return Err(TlsError::Io(e)),
            }
        }
    }

    /// Hands `data` to the TLS layer as far as it takes it now (nothing during the handshake
    /// or while its output queue is full) and sends what fits; returns how many bytes were
    /// taken. Wait for `WRITABLE` while [`wants_write`](Self::wants_write).
    pub fn try_write(&mut self, data: &[u8]) -> Result<usize> {
        self.try_flush()?;
        let n = self.tls.write(data)?;
        self.try_flush()?;
        Ok(n)
    }

    /// Whether TLS records wait to be sent (wait for `WRITABLE`, then [`try_flush`]).
    ///
    /// [`try_flush`]: Self::try_flush
    pub fn wants_write(&self) -> bool {
        !self.tls.output().is_empty()
    }

    /// Sends what fits now.
    pub fn try_flush(&mut self) -> Result<()> {
        while !self.tls.output().is_empty() {
            match crate::sys::socket_send(self.tcp.as_handle().raw(), self.tls.output(), 0) {
                Ok(n) => self.tls.consume_output(n),
                Err(Error::SHOULD_WAIT) | Err(Error::TIMED_OUT) => return Ok(()),
                Err(e) => return Err(TlsError::Io(e)),
            }
        }
        Ok(())
    }

    /// Non-blocking read: `Err(Io(SHOULD_WAIT))` when nothing is available; `Ok(0)` at the
    /// end of the stream (close_notify).
    pub fn try_read(&mut self, buf: &mut [u8]) -> Result<usize> {
        loop {
            let n = self.tls.read(buf)?;
            self.try_flush()?;
            if n > 0 || self.tls.peer_closed() || buf.is_empty() {
                return Ok(n);
            }
            if self.eof {
                return Ok(0);
            }
            let space = self.tls.input_space();
            if space.is_empty() {
                return Err(TlsError::Io(Error::SHOULD_WAIT));
            }
            match self.tcp.try_read(space) {
                Ok(0) | Err(Error::CONN_RESET) | Err(Error::PEER_CLOSED) => {
                    self.eof = true;
                    self.tls.input_eof()?;
                    return Ok(0);
                }
                Ok(n) => {
                    let r = self.tls.input_filled(n);
                    let _ = self.try_flush();
                    r?;
                }
                Err(e) => return Err(TlsError::Io(e)),
            }
        }
    }
}

impl AsHandle for TlsStream {
    fn as_handle(&self) -> &Handle {
        self.tcp.as_handle()
    }
}

impl fmt::Debug for TlsStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsStream")
            .field("tls", &self.tls)
            .finish_non_exhaustive()
    }
}

// ---- HTTP glue (`vibe_http` over TCP or TLS) -------------------------------------------------

/// A connection to an HTTP server: plain TCP for `http://`, TLS for `https://`.
pub enum HttpsConn {
    Plain(TcpStream),
    Tls(alloc::boxed::Box<TlsStream>),
}

impl HttpsConn {
    /// The TLS session, for `https://` connections.
    pub fn tls(&self) -> Option<&Client> {
        match self {
            HttpsConn::Tls(s) => Some(s.session()),
            HttpsConn::Plain(_) => None,
        }
    }
}

fn http_error(e: TlsError) -> HttpNetError {
    match e {
        TlsError::Io(e) => HttpNetError::Io(e),
        TlsError::Tls(e) => HttpNetError::Tls(e),
        TlsError::NoEntropy => HttpNetError::NoEntropy,
        TlsError::NoTime => HttpNetError::NoTime,
    }
}

impl vibe_http::http::Conn for HttpsConn {
    type Error = HttpNetError;
    fn read(&mut self, buf: &mut [u8]) -> core::result::Result<usize, HttpNetError> {
        match self {
            HttpsConn::Plain(s) => s.read(buf).map_err(HttpNetError::Io),
            HttpsConn::Tls(s) => s.read(buf).map_err(http_error),
        }
    }
    fn write_all(&mut self, data: &[u8]) -> core::result::Result<(), HttpNetError> {
        match self {
            HttpsConn::Plain(s) => s.write_all(data).map_err(HttpNetError::Io),
            HttpsConn::Tls(s) => s.write_all(data).map_err(http_error),
        }
    }
}

/// Opens `http://` and `https://` connections: resolves, connects and (for https) runs the
/// TLS handshake within `connect_timeout` and `deadline`, then applies `deadline` to every
/// read and write. HTTPS offers ALPN `http/1.1` and checks the certificate against the URL's
/// host.
pub struct HttpsConnector {
    pub deadline: Option<Instant>,
    pub connect_timeout: Duration,
    pub resolver: Resolver,
    /// The address of the last connection (for `curl -v`).
    pub last_peer: Option<SocketAddr>,
    /// Each read waits at most this long after the connection is up (an idle timeout, e.g.
    /// `wget -T`); `None` = only `deadline` bounds it.
    pub read_timeout: Option<Duration>,
    config: Option<Arc<Config>>,
}

impl HttpsConnector {
    pub fn new(deadline: Option<Instant>) -> HttpsConnector {
        HttpsConnector {
            deadline,
            connect_timeout: Duration::from_secs(60),
            resolver: Resolver::system(),
            last_peer: None,
            read_timeout: None,
            config: None,
        }
    }
}

impl vibe_http::http::Connector for HttpsConnector {
    type Error = HttpNetError;
    type Conn = HttpsConn;
    fn connect(
        &mut self,
        url: &vibe_http::url::Url,
    ) -> core::result::Result<HttpsConn, HttpNetError> {
        let https = url.scheme == vibe_http::url::Scheme::Https;
        // Fail closed before any traffic: no keys without entropy, no validity without time.
        if https {
            if !crate::random::available() {
                return Err(HttpNetError::NoEntropy);
            }
            now_unix().map_err(http_error)?;
        }
        let addrs = self
            .resolver
            .resolve(&url.host)
            .map_err(HttpNetError::Resolve)?;
        let limit = Instant::after(self.connect_timeout);
        let d = self.deadline.map_or(limit, |d| d.min(limit));
        let mut last = Error::UNREACHABLE;
        for a in addrs {
            let sa = SocketAddr::v4(a, url.port);
            match TcpStream::connect_deadline(sa, Some(d)) {
                Ok(mut s) => {
                    self.last_peer = Some(sa);
                    if !https {
                        s.set_deadline(self.deadline);
                        s.set_read_timeout(self.read_timeout);
                        return Ok(HttpsConn::Plain(s));
                    }
                    s.set_deadline(Some(d));
                    let cfg = self
                        .config
                        .get_or_insert_with(|| config(&[b"http/1.1"]))
                        .clone();
                    let mut t = TlsStream::handshake(s, &url.host, cfg).map_err(http_error)?;
                    t.set_deadline(self.deadline);
                    t.set_read_timeout(self.read_timeout);
                    return Ok(HttpsConn::Tls(alloc::boxed::Box::new(t)));
                }
                Err(e) => last = e,
            }
        }
        Err(HttpNetError::Connect(last))
    }
}
