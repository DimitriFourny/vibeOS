//! Talking to the relay: one HTTP/1.1 request per model call, the response streamed into the
//! agent as it arrives, Ctrl-C able to cut it at any moment. The socket is waited on
//! together with the terminal, never polled.

use alloc::format;
use alloc::string::String;
use alloc::vec;

use vibe_agent::config::RelayStatus;
use vibe_agent::{Agent, Step, Transport};
use vibe_http::http::{self, Options, Request};
use vibe_http::url::{Scheme, Url};
use vibe_rt::abi::signals;
use vibe_rt::handle::wait_item;
use vibe_rt::net::{self, HttpConnector, SocketAddr, TcpStream};
use vibe_rt::time::{Duration, Instant};
use vibe_rt::{AsHandle, Error, sys};

use crate::term::{In, Wake};
use crate::ui::Ui;

const USER_AGENT: &str = "vibeos-agent/0.1";
/// No byte from the server for this long: the transfer is considered dead.
const IDLE_TIMEOUT: Duration = Duration::from_secs(600);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The relay's address.
pub struct Endpoint {
    /// `http://host:port` (any path prefix kept, no trailing slash).
    pub base: String,
    host: String,
    port: u16,
}

impl Endpoint {
    pub fn parse(s: &str) -> Result<Endpoint, String> {
        let u = Url::parse(s).map_err(|e| format!("endpoint {s}: {e}"))?;
        if u.scheme == Scheme::Https {
            return Err(format!(
                "endpoint {s}: https is not supported (no TLS): use the relay over http"
            ));
        }
        Ok(Endpoint {
            base: String::from(s.trim_end_matches('/')),
            host: u.host.clone(),
            port: u.port,
        })
    }

    fn url(&self, path: &str) -> Result<Url, String> {
        Url::parse(&format!("{}{path}", self.base)).map_err(|e| format!("{e}"))
    }

    fn connect(&self) -> Result<TcpStream, Transport> {
        let addrs = net::resolve(&self.host).map_err(|e| {
            Transport::Other(format!(
                "cannot resolve {}: {}",
                self.host,
                net::error_text(e)
            ))
        })?;
        let mut last = Transport::Refused;
        for a in addrs {
            match TcpStream::connect_deadline(
                SocketAddr::v4(a, self.port),
                Some(Instant::after(CONNECT_TIMEOUT)),
            ) {
                Ok(s) => return Ok(s),
                Err(Error::CONN_REFUSED) => last = Transport::Refused,
                Err(e) => last = Transport::Other(String::from(net::error_text(e))),
            }
        }
        Err(last)
    }
}

/// One model request: sends what the agent asks for and feeds it the response until it no
/// longer wants bytes (complete, failed, or cancelled with Ctrl-C).
pub fn exchange(agent: &mut Agent, ep: &Endpoint, input: &mut In, ui: &mut Ui) {
    let out = agent.request();
    let url = match ep.url(out.path) {
        Ok(u) => u,
        Err(e) => return agent.transport(Transport::Other(e), &mut |e| ui.event(e)),
    };
    let mut req = Request::post(url, "application/json", out.body);
    for (k, v) in out.headers {
        if !k.eq_ignore_ascii_case("content-type") {
            req.headers.push((String::from(k), v));
        }
    }
    let bytes = match req.encode(USER_AGENT) {
        Ok(b) => b,
        Err(_) => {
            return agent.transport(
                Transport::Other(String::from("bad request header")),
                &mut |e| ui.event(e),
            );
        }
    };
    ui.flush();
    let mut s = match ep.connect() {
        Ok(s) => s,
        Err(t) => return agent.transport(t, &mut |e| ui.event(e)),
    };
    // Send (the socket queue may be smaller than the request: wait for room).
    let mut sent = 0;
    while sent < bytes.len() {
        match sys::socket_send(s.raw(), &bytes[sent..], 0) {
            Ok(n) => sent += n,
            Err(Error::SHOULD_WAIT) => {
                match input.wait(
                    &[wait_item(&s, signals::WRITABLE | signals::PEER_CLOSED)],
                    Some(Instant::after(IDLE_TIMEOUT)),
                ) {
                    Wake::Interrupt | Wake::Hangup => return agent.cancel(&mut |e| ui.event(e)),
                    Wake::Timeout => {
                        return agent.transport(
                            Transport::Other(String::from("timed out sending the request")),
                            &mut |e| ui.event(e),
                        );
                    }
                    Wake::Ready => {}
                }
            }
            Err(e) => {
                return agent.transport(
                    Transport::Other(String::from(net::error_text(e))),
                    &mut |e| ui.event(e),
                );
            }
        }
    }
    let mut buf = vec![0u8; 16 * 1024];
    while agent.step() == Step::Receive {
        match s.try_read(&mut buf) {
            Ok(0) => agent.eof(&mut |e| ui.event(e)),
            Ok(n) => {
                agent.feed(&buf[..n], &mut |e| ui.event(e));
                ui.flush();
            }
            Err(Error::SHOULD_WAIT) => {
                ui.flush();
                match input.wait(
                    &[wait_item(&s, signals::READABLE | signals::PEER_CLOSED)],
                    Some(Instant::after(IDLE_TIMEOUT)),
                ) {
                    Wake::Interrupt | Wake::Hangup => agent.cancel(&mut |e| ui.event(e)),
                    Wake::Timeout => agent.transport(
                        Transport::Other(String::from("no data from the server for 10 minutes")),
                        &mut |e| ui.event(e),
                    ),
                    Wake::Ready => {}
                }
            }
            Err(Error::PEER_CLOSED) => agent.eof(&mut |e| ui.event(e)),
            Err(e) => agent.transport(
                Transport::Other(String::from(net::error_text(e))),
                &mut |e| ui.event(e),
            ),
        }
    }
    // Dropping the socket closes it (the response may not be over: a cancel, an error).
}

/// The relay's `/status` (which providers it can serve). `Err(true)`: nothing listens there.
pub fn status(ep: &Endpoint) -> Result<RelayStatus, bool> {
    let url = ep.url("/status").map_err(|_| false)?;
    let mut k = HttpConnector::new(Some(Instant::after(Duration::from_secs(5))));
    k.connect_timeout = CONNECT_TIMEOUT;
    let opts = Options {
        follow_redirects: false,
        ..Options::default()
    };
    let mut r = match http::fetch(&mut k, Request::get(url), &opts, USER_AGENT, &mut |_| {}) {
        Ok(r) => r,
        Err(http::Error::Io(net::HttpNetError::Connect(Error::CONN_REFUSED))) => return Err(true),
        Err(_) => return Err(false),
    };
    if r.head.status != 200 {
        return Err(false);
    }
    let body = r.read_to_end(4096).map_err(|_| false)?;
    RelayStatus::parse(&body).ok_or(false)
}
