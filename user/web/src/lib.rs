//! Fetching a web page to read it: the code path shared by `/bin/web` and the agent's `fetch`
//! tool. The rules themselves (URLs, refused addresses, content types, the extraction) are
//! the pure `vibe_html`; this is the I/O around them.
//!
//! * **One GET, nothing personal.** `Accept-Encoding: identity`, a fixed generic
//!   `User-Agent` ([`vibe_html::web::USER_AGENT`]), no cookies, no authentication, no
//!   `Referer`. A compressed answer anyway is [`Error::Compressed`].
//! * **Addresses checked where they are used.** The host is resolved once and each address
//!   is checked ([`Request::check`]) before it is connected to; a name that resolves to a
//!   refused address is refused ([`Error::Refused`]), whatever the name. Every redirect hop is
//!   a new request through the same check (a public page redirecting to 127.0.0.1 or
//!   10.0.2.2 is refused the same way). [`Request::deny`] lists addresses refused even when
//!   private ones are allowed (the agent's relay).
//! * **HTTPS** through `vibe_rt::tls` with the system trust store (image roots plus the
//!   user's `/data/etc/ssl/certs`), ALPN `http/1.1`, the certificate checked against the
//!   URL's host. This path never carries a credential and never touches the secret store.
//! * **Bounded**: the whole exchange ([`Limits::total`], every redirect included), the
//!   connection and TLS handshake ([`Limits::connect`]), redirects ([`Limits::redirects`]),
//!   the body ([`Limits::body`]: a longer one is cut, said in [`Fetched::cut`]; never
//!   buffered whole: it streams into the extractor).
//! * **Content**: HTML is rendered, text types are shown as they are, anything else is not
//!   read ([`Outcome::NotShown`] with its type and announced size).
//!
//! Compressed bodies: when an inflate library exists, `Accept-Encoding: gzip` and a decoder
//! between [`vibe_http::http::Response::read`] and `Extractor::push` in [`fetch`] (the
//! `body` loop) are all it takes; the limit then applies to the inflated size too.

#![no_std]

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use vibe_html::encoding;
use vibe_html::url::{self as hurl, Refusal, Scheme, Url};
use vibe_html::web::{self, Content};
use vibe_html::{Extractor, Kind, Options, Page};
use vibe_http::http::{self, Error as HErr, Request as HRequest};
use vibe_rt::Error as RtError;
use vibe_rt::net::{HttpNetError, Ipv4Addr, Resolver, SocketAddr, TcpStream};
use vibe_rt::time::{Duration, Instant};
use vibe_rt::tls::{self, HttpsConn, Problem, TlsStream};

pub use vibe_html;

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub total: Duration,
    pub connect: Duration,
    pub redirects: usize,
    pub body: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            total: Duration::from_secs(30),
            connect: Duration::from_secs(10),
            redirects: 5,
            body: 4 << 20,
        }
    }
}

/// Which private and local addresses may be connected to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Private {
    Refuse,
    All,
    /// These addresses (any port, or that port).
    Only(Vec<(Ipv4Addr, Option<u16>)>),
}

/// Which redirects are followed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Follow {
    All,
    /// Only to the same host name; another host ends the fetch with [`Outcome::Redirect`].
    SameHost,
}

/// What to do with the body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Show {
    /// Rendered text (HTML) or the text as it is.
    Text,
    /// The source as text (HTML not interpreted), paged like text.
    Source,
    /// The bytes as they are, to the sink given to [`fetch`].
    Bytes,
}

pub struct Request {
    pub url: Url,
    pub show: Show,
    /// Mode, window and base (the base is set to the final URL by [`fetch`]).
    pub options: Options,
    pub private: Private,
    /// Refused whatever `private` says, with the reason shown.
    pub deny: Vec<(Ipv4Addr, u16, &'static str)>,
    pub follow: Follow,
    pub limits: Limits,
    /// Set by another thread to stop the fetch early (checked between reads; the result is
    /// then whatever arrived, with [`Fetched::cut`] unset). The limits still bound a read
    /// in progress.
    pub cancel: Option<Arc<AtomicBool>>,
}

impl Request {
    pub fn new(url: Url) -> Request {
        Request {
            url,
            show: Show::Text,
            options: Options::default(),
            private: Private::Refuse,
            deny: Vec::new(),
            follow: Follow::All,
            limits: Limits::default(),
            cancel: None,
        }
    }

    fn cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|c| c.load(Ordering::Relaxed))
    }

    /// Why `a:port` may not be connected to, or `None`.
    pub fn check(&self, a: Ipv4Addr, port: u16) -> Option<&'static str> {
        if let Some((_, _, why)) = self.deny.iter().find(|(d, p, _)| *d == a && *p == port) {
            return Some(why);
        }
        let why = web::refused_address(a.0)?;
        match &self.private {
            Private::Refuse => Some(why),
            Private::All => None,
            Private::Only(list) => {
                let ok = list
                    .iter()
                    .any(|(x, p)| *x == a && p.is_none_or(|p| p == port));
                (!ok).then_some(why)
            }
        }
    }
}

#[derive(Clone, Debug)]
pub enum Outcome {
    Page(Page),
    /// The bytes went to the sink.
    Bytes,
    /// A content type that is not shown (not read).
    NotShown,
    /// A redirect to another host, not followed ([`Follow::SameHost`]).
    Redirect(Url),
}

#[derive(Clone, Debug)]
pub struct Fetched {
    /// The URL that answered (after the redirects followed).
    pub url: Url,
    pub status: u16,
    /// Media type essence, `""` if none or malformed.
    pub media: String,
    /// `Content-Length`, if announced.
    pub length: Option<u64>,
    pub outcome: Outcome,
    /// The body was cut at this many bytes ([`Limits::body`]).
    pub cut: Option<u64>,
    /// The body ended with this error (what arrived before is in the outcome).
    pub partial: Option<Error>,
    pub peer: Option<SocketAddr>,
}

/// Network failures, with the address refusals of this module.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetError {
    Http(HttpNetError),
    Refused { addr: Ipv4Addr, why: &'static str },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The URL (or a redirect's `Location`) is refused.
    Url(Refusal),
    /// A redirect to a URL that is refused.
    Redirect(Refusal),
    /// The address is not connected to (private, loopback..., or denied).
    Refused {
        host: String,
        addr: Ipv4Addr,
        why: &'static str,
    },
    Http(HErr<HttpNetError>),
    /// The server compressed the body anyway (`Content-Encoding`).
    Compressed(String),
}

/// A connection, with errors in this module's type.
pub struct Conn(HttpsConn);

impl http::Conn for Conn {
    type Error = NetError;
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, NetError> {
        http::Conn::read(&mut self.0, buf).map_err(NetError::Http)
    }
    fn write_all(&mut self, data: &[u8]) -> Result<(), NetError> {
        http::Conn::write_all(&mut self.0, data).map_err(NetError::Http)
    }
}

/// Opens connections after checking every address against the request's rules.
struct Guard<'a> {
    req: &'a Request,
    deadline: Instant,
    peer: Option<SocketAddr>,
}

impl http::Connector for Guard<'_> {
    type Error = NetError;
    type Conn = Conn;

    fn connect(&mut self, url: &Url) -> Result<Conn, NetError> {
        let https = url.scheme == Scheme::Https;
        if https && !vibe_rt::random::available() {
            return Err(NetError::Http(HttpNetError::NoEntropy));
        }
        if https && vibe_rt::time::wall_clock_ns().is_err() {
            return Err(NetError::Http(HttpNetError::NoTime));
        }
        let addrs = Resolver::system()
            .resolve(&url.host)
            .map_err(|e| NetError::Http(HttpNetError::Resolve(e)))?;
        let mut refused = None;
        let mut last = None;
        for a in addrs {
            if let Some(why) = self.req.check(a, url.port) {
                refused.get_or_insert(NetError::Refused { addr: a, why });
                continue;
            }
            let limit = Instant::after(self.req.limits.connect).min(self.deadline);
            let sa = SocketAddr::v4(a, url.port);
            match TcpStream::connect_deadline(sa, Some(limit)) {
                Ok(mut s) => {
                    self.peer = Some(sa);
                    if !https {
                        s.set_deadline(Some(self.deadline));
                        return Ok(Conn(HttpsConn::Plain(s)));
                    }
                    s.set_deadline(Some(limit));
                    let mut t = TlsStream::handshake(s, &url.host, tls::config(&[b"http/1.1"]))
                        .map_err(|e| NetError::Http(tls_error(e)))?;
                    t.set_deadline(Some(self.deadline));
                    return Ok(Conn(HttpsConn::Tls(alloc::boxed::Box::new(t))));
                }
                Err(e) => last = Some(e),
            }
        }
        match (last, refused) {
            (Some(e), _) => Err(NetError::Http(HttpNetError::Connect(e))),
            (None, Some(r)) => Err(r),
            (None, None) => Err(NetError::Http(HttpNetError::Resolve(RtError::NOT_FOUND))),
        }
    }
}

fn tls_error(e: tls::TlsError) -> HttpNetError {
    match e {
        tls::TlsError::Io(e) => HttpNetError::Io(e),
        tls::TlsError::Tls(e) => HttpNetError::Tls(e),
        tls::TlsError::NoEntropy => HttpNetError::NoEntropy,
        tls::TlsError::NoTime => HttpNetError::NoTime,
    }
}

fn convert(e: HErr<NetError>, host: &str) -> Error {
    let net = |n: HttpNetError| Error::Http(HErr::Io(n));
    match e {
        HErr::Io(NetError::Refused { addr, why }) => Error::Refused {
            host: String::from(host),
            addr,
            why,
        },
        HErr::Io(NetError::Http(n)) => net(n),
        HErr::Url(_) => Error::Url(Refusal::BadHost),
        HErr::BadResponse(w) => Error::Http(HErr::BadResponse(w)),
        HErr::HeadTooLarge => Error::Http(HErr::HeadTooLarge),
        HErr::Truncated => Error::Http(HErr::Truncated),
        HErr::TooManyRedirects => Error::Http(HErr::TooManyRedirects),
        HErr::RedirectLoop => Error::Http(HErr::RedirectLoop),
        HErr::BadRequestHeader => Error::Http(HErr::BadRequestHeader),
    }
}

/// Where [`Show::Bytes`] sends the body.
pub type Sink<'a> = &'a mut dyn FnMut(&[u8]);

/// Fetches `req.url`. With [`Show::Bytes`] the body goes to `sink` as it arrives.
pub fn fetch(req: &Request, mut sink: Option<Sink>) -> Result<Fetched, Error> {
    let deadline = Instant::after(req.limits.total);
    let mut guard = Guard {
        req,
        deadline,
        peer: None,
    };
    let mut url = req.url.clone();
    let mut seen: Vec<String> = Vec::new();
    loop {
        let mut r = HRequest::get(url.clone());
        r.headers = vec![
            (
                String::from("Accept"),
                String::from("text/html,application/xhtml+xml,text/plain;q=0.9,*/*;q=0.5"),
            ),
            (String::from("Accept-Encoding"), String::from("identity")),
        ];
        let opts = http::Options {
            follow_redirects: false,
            max_redirects: 0,
        };
        let mut resp = http::fetch(&mut guard, r, &opts, web::USER_AGENT, &mut |_| {})
            .map_err(|e| convert(e, &url.host))?;
        let status = resp.head.status;
        if resp.head.is_redirect()
            && let Some(loc) = resp.head.header("location")
        {
            let next = hurl::redirect(&url, loc).map_err(Error::Redirect)?;
            seen.push(url.to_string());
            if seen.len() > req.limits.redirects {
                return Err(Error::Http(HErr::TooManyRedirects));
            }
            if seen.contains(&next.to_string()) {
                return Err(Error::Http(HErr::RedirectLoop));
            }
            if req.follow == Follow::SameHost && next.host != url.host {
                return Ok(Fetched {
                    url,
                    status,
                    media: String::new(),
                    length: None,
                    outcome: Outcome::Redirect(next),
                    cut: None,
                    partial: None,
                    peer: guard.peer,
                });
            }
            url = next;
            continue;
        }
        if let Some(ce) = resp.head.header("content-encoding")
            && !ce.trim().is_empty()
            && !ce.trim().eq_ignore_ascii_case("identity")
        {
            let shown: String = ce
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | ',' | ' '))
                .take(32)
                .collect();
            return Err(Error::Compressed(shown));
        }
        let mt = encoding::media_type(resp.head.header("content-type").unwrap_or(""));
        let length = resp.content_length();
        let mut f = Fetched {
            url: url.clone(),
            status,
            media: mt.essence.clone(),
            length,
            outcome: Outcome::NotShown,
            cut: None,
            partial: None,
            peer: guard.peer,
        };
        // The first bytes (to sniff a body without a type).
        let mut buf = vec![0u8; 16 * 1024];
        let mut first = Vec::new();
        let mut ended = false;
        while first.len() < 512 && !ended {
            match resp.read(&mut buf) {
                Ok(0) => ended = true,
                Ok(n) => first.extend_from_slice(&buf[..n]),
                Err(e) => {
                    f.partial = Some(convert(e, &url.host));
                    ended = true;
                }
            }
        }
        let content = web::content(&mt.essence, &first);
        if content == Content::Refused {
            return Ok(f);
        }
        let mut x = match req.show {
            Show::Bytes => None,
            show => {
                let kind = match (show, content) {
                    (Show::Text, Content::Html) => Kind::Html,
                    (Show::Source, Content::Html) => Kind::Source,
                    _ => Kind::Text,
                };
                let o = Options {
                    base: Some(url.clone()),
                    ..req.options.clone()
                };
                Some(Extractor::new(kind, o, mt.charset.as_deref()))
            }
        };
        let mut total: u64 = 0;
        let limit = req.limits.body as u64;
        let mut take = |b: &[u8], x: &mut Option<Extractor>, f: &mut Fetched| -> bool {
            let room = limit - total;
            let n = (b.len() as u64).min(room) as usize;
            match x {
                Some(x) => x.push(&b[..n]),
                None => {
                    if let Some(s) = sink.as_mut() {
                        s(&b[..n]);
                    }
                }
            }
            total += n as u64;
            if n < b.len() {
                f.cut = Some(total);
                return false;
            }
            true
        };
        let mut more = take(&first, &mut x, &mut f);
        while more && !ended && !req.cancelled() {
            match resp.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => more = take(&buf[..n], &mut x, &mut f),
                Err(e) => {
                    f.partial = Some(convert(e, &url.host));
                    break;
                }
            }
        }
        if !more && total >= limit && f.cut.is_none() {
            f.cut = Some(total);
        }
        f.outcome = match x {
            Some(x) => Outcome::Page(x.finish()),
            None => Outcome::Bytes,
        };
        return Ok(f);
    }
}

/// A curl-like exit code and a message for a failure.
///
/// 1 scheme not supported, 3 malformed URL, 6 host not resolved, 7 no connection, 8 weird
/// server reply, 9 address refused by the rules (private, loopback..., the relay), 18 body
/// ended early, 28 timeout, 35 TLS handshake (no TLS 1.3, no entropy, no clock, protocol), 47
/// redirects, 56 receive failure, 60 certificate refused, 61 compressed body.
pub fn describe(e: &Error) -> (i32, String) {
    match e {
        Error::Url(Refusal::Scheme) => (1, format!("URL refused: {}", Refusal::Scheme)),
        Error::Url(r) => (3, format!("URL refused: {r}")),
        Error::Redirect(r) => (3, format!("redirect refused: {r}")),
        Error::Refused { host, addr, why } => {
            let name = if host == &addr.to_string() {
                String::new()
            } else {
                format!("{host} is ")
            };
            // A [`Request::deny`] reason names what it is ("the agent's relay ...").
            let msg = if why.starts_with("the ") {
                format!("refused: {name}{addr}, {why}: never fetched")
            } else {
                format!(
                    "refused: {name}{addr}, a {why} address (local and private addresses are not fetched)"
                )
            };
            (9, msg)
        }
        Error::Compressed(enc) => (
            61,
            format!(
                "the server sent compressed content ({enc}): compressed content is not supported yet"
            ),
        ),
        Error::Http(h) => match h {
            HErr::Url(u) => (3, format!("URL refused: {u}")),
            HErr::Io(HttpNetError::TlsUnsupported) => (1, String::from("protocol not supported")),
            HErr::Io(HttpNetError::NoEntropy) => (
                35,
                String::from("TLS: no entropy source (cannot make keys)"),
            ),
            HErr::Io(HttpNetError::NoTime) => (
                35,
                String::from("TLS: no wall clock (cannot check certificates)"),
            ),
            HErr::Io(HttpNetError::Tls(t)) => match tls::problem(t) {
                Problem::Untrusted
                | Problem::HostMismatch
                | Problem::Expired
                | Problem::NotYetValid
                | Problem::BadCertificate => (60, format!("certificate refused: {t}")),
                Problem::Truncated => (56, format!("receive failure: {t}")),
                _ => (35, format!("TLS error: {t}")),
            },
            HErr::Io(HttpNetError::Resolve(_)) => (6, String::from("could not resolve the host")),
            HErr::Io(HttpNetError::Connect(RtError::TIMED_OUT))
            | HErr::Io(HttpNetError::Io(RtError::TIMED_OUT)) => (28, String::from("timed out")),
            HErr::Io(HttpNetError::Connect(e)) => (
                7,
                format!("failed to connect: {}", vibe_rt::net::error_text(*e)),
            ),
            HErr::Io(HttpNetError::Io(e)) => (
                56,
                format!("receive failure: {}", vibe_rt::net::error_text(*e)),
            ),
            HErr::Truncated => (
                18,
                String::from("the connection closed before the end of the body"),
            ),
            HErr::TooManyRedirects => (47, String::from("too many redirects")),
            HErr::RedirectLoop => (47, String::from("redirect loop")),
            HErr::BadRequestHeader => (3, String::from("bad request")),
            HErr::BadResponse(w) => (8, format!("invalid server reply: {w}")),
            HErr::HeadTooLarge => (8, String::from("invalid server reply: headers too large")),
        },
    }
}

/// `n` bytes, readably.
pub fn size(n: u64) -> String {
    if n >= 10 << 20 {
        format!("{} MiB", n >> 20)
    } else if n >= 10 << 10 {
        format!("{} KiB", n >> 10)
    } else {
        format!("{n} bytes")
    }
}
