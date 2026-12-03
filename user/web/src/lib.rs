//! Fetching a web page to read it: the code path shared by `/bin/web` and the agent's `fetch`
//! tool. The rules themselves (URLs, refused addresses, content types, the extraction, the
//! frame) are the pure `vibe_html`; this is the I/O around them.
//!
//! * **One GET, nothing personal.** `Accept-Encoding: gzip`, a fixed generic `User-Agent`
//!   ([`vibe_html::web::USER_AGENT`]), no cookies, no authentication, no `Referer`.
//! * **Addresses checked where they are used.** The host is resolved and each address is
//!   checked ([`Request::check`]) before it is connected to; a name that resolves to a refused
//!   address is refused ([`Error::Refused`]), whatever the name. Every redirect hop is a new
//!   connection through the same check (a public page redirecting to 127.0.0.1 or 10.0.2.2 is
//!   refused the same way). The machine's own addresses count as refused ones.
//!   [`Request::deny`] lists address and port pairs refused even when private addresses are
//!   allowed (the agent's relay).
//! * **HTTPS** through `vibe_rt::tls` with the system trust store (image roots plus the
//!   user's `/data/etc/ssl/certs`), ALPN `http/1.1`, the certificate checked against the
//!   URL's host. This path never carries a credential and never touches the secret store.
//! * **Bounded**: the whole exchange ([`Limits::total`]: name resolution, connections and
//!   every redirect included; [`dns_budget`]), each connection and TLS handshake
//!   ([`Limits::connect`]), redirects ([`Limits::redirects`]), the body ([`Limits::body`],
//!   applied both to the bytes received and to the bytes after decompression: a longer one
//!   is cut, said in [`Fetched::cut`]; never buffered whole: it streams into the extractor
//!   with fixed buffers). [`Request::cancel`] stops it between steps (resolution, each
//!   connection, each hop, each read).
//! * **Compression**: `Content-Encoding: gzip` (or `x-gzip`) is decoded as it streams
//!   (`vibe_flate`, fixed memory); a damaged, truncated or not-gzip body is
//!   [`Error::Gzip`] (in [`Fetched::partial`] when some text came first), never a silently
//!   short page. Any other encoding is [`Error::Compressed`].
//! * **Content**: HTML is rendered, text types are shown as they are, anything else is not
//!   read ([`Outcome::NotShown`] with its type and announced size).
//!
//! The network is reached through [`Net`] ([`System`] in the OS), so the redirect and address
//! rules are tested on the host with a scripted network (`tests/fetch.rs`).

#![no_std]

extern crate alloc;

use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use vibe_flate::gzip;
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
    /// Only to the same origin (scheme, host and port); another one ends the fetch with
    /// [`Outcome::Redirect`].
    SameOrigin,
}

/// What to do with the body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Show {
    /// Rendered text (HTML) or the text as it is.
    Text,
    /// The source as text (HTML not interpreted), paged like text.
    Source,
    /// The bytes as they are (after decompression), to the sink given to [`fetch`].
    Bytes,
}

pub struct Request {
    pub url: Url,
    pub show: Show,
    /// Mode, window and base (the base is set to the final URL by [`fetch`]).
    pub options: Options,
    pub private: Private,
    /// Address and port pairs refused whatever `private` says.
    pub deny: Vec<(Ipv4Addr, u16)>,
    pub follow: Follow,
    pub limits: Limits,
    /// Set by another thread to stop the fetch: checked before resolving, before each
    /// connection, at each redirect hop and between reads (the limits bound a step in
    /// progress).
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

    /// Why `a:port` may not be connected to, or `None`. `own`: the address is this machine's.
    pub fn check(&self, a: Ipv4Addr, port: u16, own: bool) -> Option<&'static str> {
        if self.deny.iter().any(|(d, p)| *d == a && *p == port) {
            return Some(DENIED);
        }
        let why = if own {
            "this machine's own"
        } else {
            web::refused_address(a.0)?
        };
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

/// The reason given for a [`Request::deny`] address: nothing more (it must not tell a page
/// what is there).
const DENIED: &str = "not allowed";

#[derive(Clone, Debug)]
pub enum Outcome {
    Page(Page),
    /// The bytes went to the sink.
    Bytes,
    /// A content type that is not shown (not read).
    NotShown,
    /// A redirect to another origin, not followed ([`Follow::SameOrigin`]).
    Redirect(Url),
}

#[derive(Clone, Debug)]
pub struct Fetched {
    /// The URL that answered (after the redirects followed).
    pub url: Url,
    pub status: u16,
    /// Media type essence, `""` if none or malformed.
    pub media: String,
    /// `Content-Length`, if announced (the compressed size for a gzip body).
    pub length: Option<u64>,
    pub outcome: Outcome,
    /// The body was cut at this many bytes ([`Limits::body`], decoded or received).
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
    Cancelled,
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
    /// An encoding other than gzip (`Content-Encoding`, as sent: at most 32 token
    /// characters).
    Compressed(String),
    /// A gzip body that is damaged, truncated, or not gzip at all.
    Gzip(vibe_flate::Error),
    /// [`Request::cancel`] was set.
    Cancelled,
}

/// The network, as [`fetch_with`] uses it.
pub trait Net {
    type Conn: http::Conn<Error = NetError>;
    /// The monotonic clock, for deadlines.
    fn now(&self) -> Instant;
    /// The addresses of `host`, answered by `deadline`.
    fn resolve(&mut self, host: &str, deadline: Instant) -> Result<Vec<Ipv4Addr>, NetError>;
    /// A connection to `addr` for `url` (TLS for `https`), established by `connect_by`, its
    /// reads and writes bounded by `deadline`.
    fn connect(
        &mut self,
        url: &Url,
        addr: Ipv4Addr,
        connect_by: Instant,
        deadline: Instant,
    ) -> Result<Self::Conn, NetError>;
    /// Whether `a` is one of this machine's addresses.
    fn is_own(&self, a: Ipv4Addr) -> bool;
}

/// The OS network: the system resolver, TCP and `vibe_rt::tls`.
pub struct System {
    own: Vec<Ipv4Addr>,
}

impl System {
    pub fn new() -> System {
        let own = vibe_rt::net::interface()
            .ok()
            .and_then(|i| i.addr)
            .map(|(a, _)| vec![a])
            .unwrap_or_default();
        System { own }
    }
}

impl Default for System {
    fn default() -> Self {
        Self::new()
    }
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

/// Per-query timeout and rounds for the system resolver so that its worst case — every
/// server waited for in every round (the wait doubling), for the name and each CNAME hop —
/// ends within `left`. `None`: not enough time left for one short try.
pub fn dns_budget(left: Duration, servers: usize) -> Option<(Duration, u32)> {
    let per_query = left / (vibe_http::dns::MAX_CNAME_HOPS as u32 + 1);
    let servers = servers.max(1) as u32;
    for rounds in (1..=3u32).rev() {
        let t = per_query / (servers * ((1 << rounds) - 1));
        if t >= Duration::from_millis(250) {
            return Some((t.min(Duration::from_secs(1)), rounds));
        }
    }
    let t = per_query / servers;
    (t >= Duration::from_millis(20)).then_some((t, 1))
}

impl Net for System {
    type Conn = Conn;

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn resolve(&mut self, host: &str, deadline: Instant) -> Result<Vec<Ipv4Addr>, NetError> {
        let mut r = Resolver::system();
        let left = deadline - Instant::now();
        let timeout = NetError::Http(HttpNetError::Resolve(RtError::TIMED_OUT));
        let (t, rounds) = dns_budget(left, r.servers.len()).ok_or(timeout)?;
        r.timeout = t;
        r.attempts = rounds;
        r.resolve(host)
            .map_err(|e| NetError::Http(HttpNetError::Resolve(e)))
    }

    fn connect(
        &mut self,
        url: &Url,
        addr: Ipv4Addr,
        connect_by: Instant,
        deadline: Instant,
    ) -> Result<Conn, NetError> {
        let https = url.scheme == Scheme::Https;
        if https && !vibe_rt::random::available() {
            return Err(NetError::Http(HttpNetError::NoEntropy));
        }
        if https && vibe_rt::time::wall_clock_ns().is_err() {
            return Err(NetError::Http(HttpNetError::NoTime));
        }
        let sa = SocketAddr::v4(addr, url.port);
        let mut s = TcpStream::connect_deadline(sa, Some(connect_by))
            .map_err(|e| NetError::Http(HttpNetError::Connect(e)))?;
        if !https {
            s.set_deadline(Some(deadline));
            return Ok(Conn(HttpsConn::Plain(s)));
        }
        s.set_deadline(Some(connect_by));
        let mut t = TlsStream::handshake(s, &url.host, tls::config(&[b"http/1.1"]))
            .map_err(|e| NetError::Http(tls_error(e)))?;
        t.set_deadline(Some(deadline));
        Ok(Conn(HttpsConn::Tls(Box::new(t))))
    }

    fn is_own(&self, a: Ipv4Addr) -> bool {
        self.own.contains(&a)
    }
}

/// Opens connections after checking every address against the request's rules.
struct Guard<'a, N: Net> {
    req: &'a Request,
    net: &'a mut N,
    deadline: Instant,
    peer: Option<SocketAddr>,
}

impl<N: Net> http::Connector for Guard<'_, N> {
    type Error = NetError;
    type Conn = N::Conn;

    fn connect(&mut self, url: &Url) -> Result<N::Conn, NetError> {
        let timed_out = NetError::Http(HttpNetError::Connect(RtError::TIMED_OUT));
        if self.req.cancelled() {
            return Err(NetError::Cancelled);
        }
        if self.net.now() >= self.deadline {
            return Err(timed_out);
        }
        let addrs = self.net.resolve(&url.host, self.deadline)?;
        let mut refused = None;
        let mut last = None;
        for a in addrs {
            if let Some(why) = self.req.check(a, url.port, self.net.is_own(a)) {
                refused.get_or_insert(NetError::Refused { addr: a, why });
                continue;
            }
            if self.req.cancelled() {
                return Err(NetError::Cancelled);
            }
            let now = self.net.now();
            if now >= self.deadline {
                return Err(timed_out);
            }
            let by = (now + self.req.limits.connect).min(self.deadline);
            match self.net.connect(url, a, by, self.deadline) {
                Ok(c) => {
                    // Stopped while connecting: nothing is sent.
                    if self.req.cancelled() {
                        return Err(NetError::Cancelled);
                    }
                    self.peer = Some(SocketAddr::v4(a, url.port));
                    return Ok(c);
                }
                Err(e @ NetError::Http(HttpNetError::Connect(_))) => last = Some(e),
                Err(e) => return Err(e),
            }
        }
        match (last, refused) {
            (Some(e), _) => Err(e),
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
        HErr::Io(NetError::Cancelled) => Error::Cancelled,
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

/// Fetches `req.url` through the OS network. With [`Show::Bytes`] the body goes to `sink` as
/// it arrives.
pub fn fetch(req: &Request, sink: Option<Sink>) -> Result<Fetched, Error> {
    fetch_with(req, &mut System::new(), sink)
}

/// Why the body stopped early.
enum Stop {
    /// The limit: wire bytes or decoded bytes.
    Cut,
    Failed(Error),
}

/// The body as it arrives, decompressed when it is gzip; both the bytes received and the
/// bytes produced are bounded by `limit`.
struct Body<'r, C: http::Conn<Error = NetError>> {
    resp: &'r mut http::Response<C>,
    host: &'r str,
    gz: Option<Box<gzip::Decoder>>,
    input: Vec<u8>,
    at: usize,
    len: usize,
    wire: u64,
    limit: u64,
    ended: bool,
}

impl<C: http::Conn<Error = NetError>> Body<'_, C> {
    /// The next decoded bytes into `out`: `Ok(0)` at the (verified) end.
    fn read(&mut self, out: &mut [u8]) -> Result<usize, Stop> {
        let Some(gz) = self.gz.as_mut() else {
            let n = self
                .resp
                .read(out)
                .map_err(|e| Stop::Failed(convert(e, self.host)))?;
            return Ok(n);
        };
        loop {
            if self.at == self.len {
                if self.ended {
                    // No body at all is an empty one, not a damaged one.
                    if self.wire == 0 {
                        return Ok(0);
                    }
                    return gz
                        .finish()
                        .map(|_| 0)
                        .map_err(|e| Stop::Failed(Error::Gzip(e)));
                }
                let n = self
                    .resp
                    .read(&mut self.input)
                    .map_err(|e| Stop::Failed(convert(e, self.host)))?;
                if n == 0 {
                    self.ended = true;
                    continue;
                }
                self.wire += n as u64;
                if self.wire > self.limit {
                    return Err(Stop::Cut);
                }
                self.at = 0;
                self.len = n;
            }
            let p = gz
                .decode(&self.input[self.at..self.len], out)
                .map_err(|e| Stop::Failed(Error::Gzip(e)))?;
            self.at += p.consumed;
            if p.produced > 0 {
                return Ok(p.produced);
            }
            if p.consumed == 0 {
                // Nothing taken, nothing made: the decoder wants more than this input holds.
                self.at = self.len;
            }
        }
    }
}

/// [`fetch`] over any [`Net`].
pub fn fetch_with<N: Net>(
    req: &Request,
    net: &mut N,
    mut sink: Option<Sink>,
) -> Result<Fetched, Error> {
    let deadline = net.now() + req.limits.total;
    let mut guard = Guard {
        req,
        net,
        deadline,
        peer: None,
    };
    let mut url = req.url.clone();
    let mut seen: Vec<String> = Vec::new();
    loop {
        if req.cancelled() {
            return Err(Error::Cancelled);
        }
        let mut r = HRequest::get(url.clone());
        r.headers = vec![
            (
                String::from("Accept"),
                String::from("text/html,application/xhtml+xml,text/plain;q=0.9,*/*;q=0.5"),
            ),
            (String::from("Accept-Encoding"), String::from("gzip")),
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
            let same = next.scheme == url.scheme && next.host == url.host && next.port == url.port;
            if req.follow == Follow::SameOrigin && !same {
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
        let gzip = match resp.head.header("content-encoding").map(str::trim) {
            None | Some("") => false,
            Some(ce) if ce.eq_ignore_ascii_case("identity") => false,
            Some(ce) if ce.eq_ignore_ascii_case("gzip") || ce.eq_ignore_ascii_case("x-gzip") => {
                true
            }
            Some(ce) => {
                let shown: String = ce
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | ',' | ' '))
                    .take(32)
                    .collect();
                return Err(Error::Compressed(shown));
            }
        };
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
        let limit = req.limits.body as u64;
        let host = url.host.clone();
        let mut body = Body {
            resp: &mut resp,
            host: &host,
            gz: gzip.then(|| Box::new(gzip::Decoder::new())),
            input: if gzip {
                vec![0u8; 16 * 1024]
            } else {
                Vec::new()
            },
            at: 0,
            len: 0,
            wire: 0,
            limit,
            ended: false,
        };
        // The first bytes (to sniff a body without a type).
        let mut buf = vec![0u8; 16 * 1024];
        let mut first = Vec::new();
        let mut ended = false;
        let mut stop = None;
        while first.len() < 512 && !ended {
            match body.read(&mut buf) {
                Ok(0) => ended = true,
                Ok(n) => first.extend_from_slice(&buf[..n]),
                Err(s) => {
                    stop = Some(s);
                    ended = true;
                }
            }
        }
        if first.is_empty()
            && let Some(Stop::Failed(e @ Error::Gzip(_))) = stop
        {
            // Nothing decoded: the whole answer is unusable.
            return Err(e);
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
        while more && !ended {
            if req.cancelled() {
                stop = Some(Stop::Failed(Error::Cancelled));
                break;
            }
            match body.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => more = take(&buf[..n], &mut x, &mut f),
                Err(s) => {
                    stop = Some(s);
                    break;
                }
            }
        }
        match stop {
            Some(Stop::Cut) => f.cut = Some(total),
            Some(Stop::Failed(e)) => f.partial = Some(e),
            None => {}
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

/// A curl-like exit code and a message for a failure. The messages are fixed text, numbers
/// and the host of the URL requested; only [`Error::Compressed`] quotes the server (a
/// filtered token): [`describe_fixed`] leaves it out.
///
/// 1 scheme not supported, 3 malformed URL, 6 host not resolved, 7 no connection, 8 weird
/// server reply, 9 address refused by the rules (private, loopback..., denied), 18 body
/// ended early, 28 timeout, 35 TLS handshake (no TLS 1.3, no entropy, no clock, protocol), 42
/// cancelled, 47 redirects, 56 receive failure, 60 certificate refused, 61 content encoding
/// (not gzip, or a damaged gzip body).
pub fn describe(e: &Error) -> (i32, String) {
    match e {
        Error::Compressed(enc) => (
            61,
            format!("the server sent content encoded as {enc}: only gzip is supported"),
        ),
        e => describe_fixed(e),
    }
}

/// [`describe`] without anything the server chose.
pub fn describe_fixed(e: &Error) -> (i32, String) {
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
            let msg = if *why == DENIED {
                format!("refused: {name}{addr}: this address is not allowed")
            } else {
                format!(
                    "refused: {name}{addr}, a {why} address (local and private addresses are not fetched)"
                )
            };
            (9, msg)
        }
        Error::Compressed(_) => (
            61,
            String::from("the server sent content in an encoding other than gzip"),
        ),
        Error::Gzip(g) => (61, format!("the gzip body is damaged: {g}")),
        Error::Cancelled => (42, String::from("stopped")),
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
            HErr::Io(HttpNetError::Resolve(RtError::TIMED_OUT)) => {
                (28, String::from("timed out resolving the host"))
            }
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
