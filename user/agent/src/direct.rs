//! The direct path: the stored key, sent over HTTPS to the origin it is bound to (no relay).
//!
//! * The key is read from the secret store at each request (never kept between requests),
//!   parsed in place (`vibe_agent::keystore`), checked against the origin chosen at start,
//!   and copied exactly once, into a pre-sized buffer holding the request ([`SecretBuf`],
//!   erased when dropped, right after sending). The record's buffer lives until the response
//!   is handled, so that a server echoing the key is redacted from every message.
//! * The destination is the record's origin and nothing else: `agent.conf`, the command line
//!   and the environment are not consulted. Certificates are checked against the system trust
//!   store only (`/etc/ssl/roots.bin`: never `/data/etc/ssl/certs`, which any program can
//!   write). No redirect is followed: a 3xx is a failure (`vibe_agent::Agent`).
//! * Like the relay path, everything waits on the socket together with the terminal: Ctrl-C
//!   cancels at any moment, during the handshake too; nothing polls.

use alloc::format;
use alloc::string::String;
use alloc::vec;

use vibe_agent::direct::{self as d, TlsFailure};
use vibe_agent::keystore::{self, Origin};
use vibe_agent::{Agent, ProviderId, Step, Transport, provider};
use vibe_http::http::Request;
use vibe_http::url::Url;
use vibe_rt::abi::signals;
use vibe_rt::handle::wait_item;
use vibe_rt::net::{self, SocketAddr, TcpStream};
use vibe_rt::secret::{self, SecretBuf, SecretKeeper};
use vibe_rt::time::{Duration, Instant};
use vibe_rt::tls::{self, Problem, TlsError, TlsStream};
use vibe_rt::{Error, random, time};

use crate::term::{In, Wake};
use crate::ui::Ui;

const USER_AGENT: &str = "vibeos-agent/0.1";
const IDLE_TIMEOUT: Duration = Duration::from_secs(600);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// The provider and the origin its stored key is bound to, with access to the store.
pub struct Direct {
    pub provider: ProviderId,
    pub origin: Origin,
    keeper: SecretKeeper,
}

impl Direct {
    pub fn new(provider: ProviderId, origin: Origin, keeper: SecretKeeper) -> Direct {
        Direct {
            provider,
            origin,
            keeper,
        }
    }

    /// The store again (for `/key` while running).
    pub fn keeper(&self) -> &SecretKeeper {
        &self.keeper
    }
}

fn fatal(agent: &mut Agent, ui: &mut Ui, msg: String) {
    agent.transport(Transport::Fatal(msg), &mut |e| ui.event(e));
}

/// What a TLS error means for a person.
fn tls_failure(e: &TlsError) -> TlsFailure {
    match e {
        TlsError::NoEntropy => TlsFailure::NoEntropy,
        TlsError::NoTime => TlsFailure::NoTime,
        TlsError::Io(_) => TlsFailure::Io,
        TlsError::Tls(p) => match tls::problem(p) {
            Problem::Untrusted => TlsFailure::Untrusted,
            Problem::HostMismatch => TlsFailure::HostMismatch,
            Problem::Expired => TlsFailure::Expired,
            Problem::NotYetValid => TlsFailure::NotYetValid,
            Problem::BadCertificate => TlsFailure::BadCertificate,
            Problem::NoTls13 => TlsFailure::NoTls13,
            Problem::Truncated => TlsFailure::Truncated,
            Problem::NoEntropy => TlsFailure::NoEntropy,
            Problem::NoTime => TlsFailure::NoTime,
            Problem::Protocol | Problem::Io => match p {
                tls::ProtocolError::UnsupportedGroup(_) => TlsFailure::Group,
                tls::ProtocolError::Truncated { .. } => TlsFailure::Truncated,
                _ => TlsFailure::Protocol,
            },
        },
    }
}

/// One model request over HTTPS with the stored key; the response is fed to the agent as it
/// arrives (as on the relay path).
pub fn exchange(agent: &mut Agent, dir: &Direct, input: &mut In, ui: &mut Ui) {
    let out = agent.request();
    let pid = dir.provider;
    let host = dir.origin.host.as_str();
    // Fail closed before anything leaves: no keys without entropy, no certificate checks
    // without a clock.
    if !random::available() {
        return fatal(agent, ui, d::tls_message(TlsFailure::NoEntropy, host));
    }
    if time::wall_clock_ns().is_err() {
        return fatal(agent, ui, d::tls_message(TlsFailure::NoTime, host));
    }
    let Some(path) = provider::direct_path(pid, out.path) else {
        return fatal(agent, ui, format!("no direct route for {}", out.path));
    };
    // The key, read now, checked against the origin chosen at start.
    let name = keystore::record_name(pid);
    let rec_buf = match dir.keeper.read(name) {
        Ok(b) => b,
        Err(e) => {
            return fatal(
                agent,
                ui,
                format!(
                    "cannot read the stored {} key: {} (store it again with /key set {})",
                    pid.name(),
                    secret::error_text(e),
                    pid.name()
                ),
            );
        }
    };
    let rec = match keystore::parse(rec_buf.as_slice(), name) {
        Ok(r) => r,
        Err(e) => {
            return fatal(
                agent,
                ui,
                format!(
                    "the stored {} key record is damaged ({e}): store it again with /key set {}",
                    pid.name(),
                    pid.name()
                ),
            );
        }
    };
    if rec.origin != dir.origin {
        return fatal(
            agent,
            ui,
            format!(
                "the stored {} key is now bound to {}, not {}: restart the agent",
                pid.name(),
                rec.origin,
                dir.origin
            ),
        );
    }
    let Ok(url) = Url::parse(&format!("{}{path}", dir.origin)) else {
        return fatal(agent, ui, String::from("bad origin"));
    };
    // The request without the key, then one copy with it, in a buffer that is not
    // reallocated.
    let mut req = Request::post(url, "application/json", out.body);
    for (k, v) in out.headers {
        if !k.eq_ignore_ascii_case("content-type") {
            req.headers.push((String::from(k), v));
        }
    }
    for &(k, v) in provider::direct_headers(pid) {
        req.headers.push((String::from(k), String::from(v)));
    }
    let plain = match req.encode(USER_AGENT) {
        Ok(b) => b,
        Err(_) => return fatal(agent, ui, String::from("bad request header")),
    };
    drop(req);
    let Some(split) = plain
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 2)
    else {
        return fatal(agent, ui, String::from("bad request"));
    };
    let (auth_name, auth_prefix) = provider::auth_header(pid);
    let mut wire = SecretBuf::with_capacity(
        plain.len() + auth_name.len() + 2 + auth_prefix.len() + rec.key.len() + 2,
    );
    let built = wire.push(&plain[..split])
        && wire.push(auth_name.as_bytes())
        && wire.push(b": ")
        && wire.push(auth_prefix.as_bytes())
        && wire.push(rec.key)
        && wire.push(b"\r\n")
        && wire.push(&plain[split..]);
    drop(plain);
    if !built {
        return fatal(agent, ui, String::from("request buffer"));
    }
    ui.flush();

    let mut s = match connect(agent, ui, dir, input) {
        Some(s) => s,
        None => return,
    };
    // Send: the head (with the key) in records of its own, then the body. The TLS layer
    // copies plaintext into its output buffer and seals it there; a small first write keeps
    // that buffer from being reallocated with the key in it (it grows by doubling).
    let head_len = split + auth_name.len() + 2 + auth_prefix.len() + rec.key.len() + 4;
    for part in [0..head_len, head_len..wire.len()] {
        let mut sent = part.start;
        while sent < part.end {
            match s.try_write(&wire.as_slice()[sent..part.end]) {
                Ok(n) => sent += n,
                Err(e) => {
                    drop(wire);
                    return io_failure(agent, ui, &e, host);
                }
            }
            if sent < part.end || s.wants_write() {
                let sig = signals::WRITABLE | signals::PEER_CLOSED;
                match input.wait(&[wait_item(&s, sig)], Some(Instant::after(IDLE_TIMEOUT))) {
                    Wake::Interrupt | Wake::Hangup => {
                        drop(wire);
                        return agent.cancel(&mut |e| ui.event(e));
                    }
                    Wake::Timeout => {
                        drop(wire);
                        return agent.transport(
                            Transport::Other(String::from("timed out sending the request")),
                            &mut |e| ui.event(e),
                        );
                    }
                    Wake::Ready => {
                        if let Err(e) = s.try_flush() {
                            drop(wire);
                            return io_failure(agent, ui, &e, host);
                        }
                    }
                }
            }
        }
    }
    // The request (with the key) is in TLS records now: erase our copy.
    drop(wire);
    // Receive; every message the agent makes from this response is redacted below.
    let key = rec.key;
    let mut sink = |e: vibe_agent::Event| match e {
        vibe_agent::Event::Retrying {
            attempt,
            delay_ms,
            reason,
        } => {
            let r = keystore::redact(reason, key);
            ui.event(vibe_agent::Event::Retrying {
                attempt,
                delay_ms,
                reason: &r,
            })
        }
        e => ui.event(e),
    };
    let mut buf = vec![0u8; 16 * 1024];
    while agent.step() == Step::Receive {
        match s.try_read(&mut buf) {
            // close_notify: the agent decides whether the response was complete (a stream
            // that has not reached its end event is a failure).
            Ok(0) => agent.eof(&mut sink),
            Ok(n) => agent.feed(&buf[..n], &mut sink),
            Err(TlsError::Io(Error::SHOULD_WAIT)) => {
                let mut sig = signals::READABLE | signals::PEER_CLOSED;
                if s.wants_write() {
                    sig |= signals::WRITABLE;
                }
                match input.wait(&[wait_item(&s, sig)], Some(Instant::after(IDLE_TIMEOUT))) {
                    Wake::Interrupt | Wake::Hangup => agent.cancel(&mut sink),
                    Wake::Timeout => agent.transport(
                        Transport::Other(String::from("no data from the server for 10 minutes")),
                        &mut sink,
                    ),
                    Wake::Ready => {
                        if let Err(e) = s.try_flush() {
                            agent.transport(
                                Transport::Other(d::tls_message(tls_failure(&e), host)),
                                &mut sink,
                            );
                        }
                    }
                }
            }
            // The connection ended without close_notify: never a clean end.
            Err(e) => {
                let f = tls_failure(&e);
                let msg = d::tls_message(f, host);
                let t = if d::retryable(f) {
                    Transport::Other(msg)
                } else {
                    Transport::Fatal(msg)
                };
                agent.transport(t, &mut sink);
            }
        }
    }
    agent.map_failure(&|m| keystore::redact(m, key));
    // Dropping the stream closes the connection; `rec_buf` erases the record.
}

fn io_failure(agent: &mut Agent, ui: &mut Ui, e: &TlsError, host: &str) {
    let f = tls_failure(e);
    let msg = d::tls_message(f, host);
    let t = if d::retryable(f) {
        Transport::Other(msg)
    } else {
        Transport::Fatal(msg)
    };
    agent.transport(t, &mut |e| ui.event(e));
}

/// Resolves, connects (10 s) and runs the TLS handshake without blocking past Ctrl-C.
fn connect(agent: &mut Agent, ui: &mut Ui, dir: &Direct, input: &mut In) -> Option<TlsStream> {
    let host = dir.origin.host.as_str();
    let addrs = match net::Resolver::system().resolve(host) {
        Ok(a) => a,
        Err(e) => {
            agent.transport(
                Transport::Other(format!("cannot resolve {host}: {}", net::error_text(e))),
                &mut |e| ui.event(e),
            );
            return None;
        }
    };
    let mut last = Transport::Refused;
    let mut tcp = None;
    for a in addrs {
        match TcpStream::connect_deadline(
            SocketAddr::v4(a, dir.origin.port),
            Some(Instant::after(CONNECT_TIMEOUT)),
        ) {
            Ok(s) => {
                tcp = Some(s);
                break;
            }
            Err(Error::CONN_REFUSED) => last = Transport::Refused,
            Err(e) => last = Transport::Other(String::from(net::error_text(e))),
        }
    }
    let Some(tcp) = tcp else {
        agent.transport(last, &mut |e| ui.event(e));
        return None;
    };
    let mut s = match TlsStream::start(tcp, host, tls::config_system_only(&[b"http/1.1"])) {
        Ok(s) => s,
        Err(e) => {
            io_failure(agent, ui, &e, host);
            return None;
        }
    };
    let deadline = Instant::after(HANDSHAKE_TIMEOUT);
    loop {
        match s.try_handshake() {
            Ok(true) => return Some(s),
            Ok(false) => {}
            Err(e) => {
                io_failure(agent, ui, &e, host);
                return None;
            }
        }
        let mut sig = signals::READABLE | signals::PEER_CLOSED;
        if s.wants_write() {
            sig |= signals::WRITABLE;
        }
        match input.wait(&[wait_item(&s, sig)], Some(deadline)) {
            Wake::Interrupt | Wake::Hangup => {
                agent.cancel(&mut |e| ui.event(e));
                return None;
            }
            Wake::Timeout => {
                agent.transport(
                    Transport::Other(format!("TLS handshake with {host} timed out")),
                    &mut |e| ui.event(e),
                );
                return None;
            }
            Wake::Ready => {}
        }
    }
}
