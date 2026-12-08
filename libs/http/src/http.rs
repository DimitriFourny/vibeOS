//! An HTTP/1.1 client over any byte stream ([`Conn`]): request encoding, response head
//! parsing, body framing (`Content-Length`, chunked, until close), redirects.
//!
//! One request per connection (`Connection: close`). Every input from the server is bounded:
//! head size, header count, line length, chunk-size digits, trailers, redirect count; a
//! connection that ends early is an error ([`Error::Truncated`]), never a short success.

use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use crate::url::{Url, UrlError};

/// Largest response head (status line + headers).
pub const MAX_HEAD: usize = 64 * 1024;
pub const MAX_HEADERS: usize = 128;
/// Longest line in a head or chunk header.
pub const MAX_LINE: usize = 16 * 1024;
pub const DEFAULT_MAX_REDIRECTS: usize = 10;
const BUF: usize = 16 * 1024;

/// A byte stream to a server.
pub trait Conn {
    type Error;
    /// Reads at least one byte, or returns 0 at end of stream.
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error>;
    fn write_all(&mut self, data: &[u8]) -> Result<(), Self::Error>;
}

/// Opens connections (resolves the host, connects).
pub trait Connector {
    type Error;
    type Conn: Conn<Error = Self::Error>;
    fn connect(&mut self, url: &Url) -> Result<Self::Conn, Self::Error>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error<E> {
    /// Connecting, reading or writing failed.
    Io(E),
    Url(UrlError),
    /// The server's response breaks the protocol.
    BadResponse(&'static str),
    HeadTooLarge,
    /// The connection ended before the announced body did.
    Truncated,
    TooManyRedirects,
    RedirectLoop,
    /// A request header contains a line break or is otherwise malformed.
    BadRequestHeader,
}

impl<E: fmt::Debug> fmt::Display for Error<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e:?}"),
            Error::Url(e) => write!(f, "{e}"),
            Error::BadResponse(w) => write!(f, "invalid HTTP response: {w}"),
            Error::HeadTooLarge => f.write_str("response headers too large"),
            Error::Truncated => f.write_str("connection closed before the end of the body"),
            Error::TooManyRedirects => f.write_str("too many redirects"),
            Error::RedirectLoop => f.write_str("redirect loop"),
            Error::BadRequestHeader => f.write_str("invalid request header"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Request {
    pub method: String,
    pub url: Url,
    /// Extra headers; a name given here replaces the default of the same name.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn get(url: Url) -> Request {
        Request {
            method: String::from("GET"),
            url,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    /// A `POST` of `body` with its `Content-Type`.
    pub fn post(url: Url, content_type: &str, body: Vec<u8>) -> Request {
        Request {
            method: String::from("POST"),
            url,
            headers: vec![(String::from("Content-Type"), String::from(content_type))],
            body,
        }
    }

    fn has(&self, name: &str) -> bool {
        self.headers
            .iter()
            .any(|(n, _)| n.eq_ignore_ascii_case(name))
    }

    /// The request bytes (head + body).
    pub fn encode(&self, user_agent: &str) -> Result<Vec<u8>, Error<()>> {
        let ok = |s: &str| !s.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0);
        if !ok(&self.method)
            || self.method.is_empty()
            || self.method.contains(' ')
            || !ok(&self.url.path)
            || self.url.path.contains(' ')
            || (!self.has("host") && !ok(&self.url.host))
            || (!self.has("user-agent") && !ok(user_agent))
        {
            return Err(Error::BadRequestHeader);
        }
        let mut h = String::new();
        h.push_str(&self.method);
        h.push(' ');
        h.push_str(&self.url.path);
        h.push_str(" HTTP/1.1\r\n");
        let mut add = |n: &str, v: &str| {
            h.push_str(n);
            h.push_str(": ");
            h.push_str(v);
            h.push_str("\r\n");
        };
        if !self.has("host") {
            add("Host", &self.url.host_header());
        }
        if !self.has("user-agent") {
            add("User-Agent", user_agent);
        }
        if !self.has("accept") {
            add("Accept", "*/*");
        }
        add("Connection", "close");
        let needs_len = !self.body.is_empty() || matches!(self.method.as_str(), "POST" | "PUT");
        if needs_len && !self.has("content-length") {
            add("Content-Length", &self.body.len().to_string());
        }
        if !self.body.is_empty() && !self.has("content-type") {
            add("Content-Type", "application/x-www-form-urlencoded");
        }
        for (n, v) in &self.headers {
            if n.is_empty() || !ok(n) || !ok(v) || n.contains([':', ' ']) {
                return Err(Error::BadRequestHeader);
            }
            if n.eq_ignore_ascii_case("connection") {
                continue; // always close
            }
            add(n, v);
        }
        h.push_str("\r\n");
        let mut out = h.into_bytes();
        out.extend_from_slice(&self.body);
        Ok(out)
    }
}

/// Status line and headers of a response.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Head {
    /// `1` for HTTP/1.1, `0` for HTTP/1.0.
    pub minor: u8,
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
}

impl Head {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn is_redirect(&self) -> bool {
        matches!(self.status, 301 | 302 | 303 | 307 | 308)
    }

    /// `Content-Length`, if present and valid (several equal values allowed).
    pub fn content_length(&self) -> Result<Option<u64>, &'static str> {
        let mut len = None;
        for (n, v) in &self.headers {
            if !n.eq_ignore_ascii_case("content-length") {
                continue;
            }
            for part in v.split(',') {
                let p = part.trim();
                if p.is_empty() || p.len() > 19 || !p.bytes().all(|b| b.is_ascii_digit()) {
                    return Err("bad Content-Length");
                }
                let x: u64 = p.parse().map_err(|_| "bad Content-Length")?;
                if len.is_some_and(|l| l != x) {
                    return Err("conflicting Content-Length");
                }
                len = Some(x);
            }
        }
        Ok(len)
    }

    pub fn chunked(&self) -> bool {
        self.headers
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case("transfer-encoding"))
            .flat_map(|(_, v)| v.split(','))
            .last()
            .is_some_and(|t| t.trim().eq_ignore_ascii_case("chunked"))
    }

    /// The head as text (for `curl -i` / `-v`).
    pub fn to_text(&self) -> String {
        let mut s = alloc::format!("HTTP/1.{} {} {}\r\n", self.minor, self.status, self.reason);
        for (n, v) in &self.headers {
            s.push_str(n);
            s.push_str(": ");
            s.push_str(v);
            s.push_str("\r\n");
        }
        s.push_str("\r\n");
        s
    }
}

/// Parses a complete head (`text` ends with the blank line).
pub fn parse_head(text: &[u8]) -> Result<Head, &'static str> {
    let text = core::str::from_utf8(text).map_err(|_| "head is not UTF-8")?;
    let mut lines = text.split("\r\n");
    let status = lines.next().ok_or("empty head")?;
    let rest = status
        .strip_prefix("HTTP/1.")
        .ok_or("not an HTTP/1.x status line")?;
    let mut parts = rest.splitn(3, ' ');
    let minor = match parts.next() {
        Some("0") => 0,
        Some("1") => 1,
        _ => return Err("unsupported HTTP version"),
    };
    let code = parts.next().ok_or("no status code")?;
    if code.len() != 3 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return Err("bad status code");
    }
    let status: u16 = code.parse().map_err(|_| "bad status code")?;
    if !(100..=599).contains(&status) {
        return Err("bad status code");
    }
    let reason = parts.next().unwrap_or("").to_string();
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if line.starts_with([' ', '\t']) {
            return Err("obsolete header folding");
        }
        let (n, v) = line.split_once(':').ok_or("header without ':'")?;
        if n.is_empty() || n.contains([' ', '\t']) {
            return Err("bad header name");
        }
        if headers.len() >= MAX_HEADERS {
            return Err("too many headers");
        }
        headers.push((n.to_string(), v.trim().to_string()));
    }
    Ok(Head {
        minor,
        status,
        reason,
        headers,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Body {
    None,
    Length(u64),
    Close,
    /// Bytes left in the current chunk; `ChunkSize` before the next one.
    Chunk(u64),
    ChunkSize,
    /// After a chunk's data: its CRLF.
    ChunkEnd,
    Trailers,
    Done,
}

/// A response whose body is read with [`Response::read`].
pub struct Response<C: Conn> {
    pub head: Head,
    /// The URL that produced it (after redirects).
    pub url: Url,
    conn: C,
    buf: Vec<u8>,
    pos: usize,
    len: usize,
    eof: bool,
    body: Body,
    /// Body bytes delivered so far.
    pub received: u64,
}

impl<C: Conn> Response<C> {
    fn fill(&mut self) -> Result<usize, Error<C::Error>> {
        if self.pos == self.len {
            self.pos = 0;
            self.len = 0;
        } else if self.pos > 0 && self.len == self.buf.len() {
            self.buf.copy_within(self.pos..self.len, 0);
            self.len -= self.pos;
            self.pos = 0;
        }
        if self.len == self.buf.len() || self.eof {
            return Ok(0);
        }
        let n = self
            .conn
            .read(&mut self.buf[self.len..])
            .map_err(Error::Io)?;
        if n == 0 {
            self.eof = true;
        }
        self.len += n;
        Ok(n)
    }

    /// A line (without CRLF; a bare LF is tolerated), at most `max` bytes.
    fn line(&mut self, max: usize) -> Result<String, Error<C::Error>> {
        let mut out = Vec::new();
        loop {
            if let Some(i) = self.buf[self.pos..self.len]
                .iter()
                .position(|&b| b == b'\n')
            {
                out.extend_from_slice(&self.buf[self.pos..self.pos + i]);
                self.pos += i + 1;
                if out.last() == Some(&b'\r') {
                    out.pop();
                }
                if out.len() > max {
                    return Err(Error::BadResponse("line too long"));
                }
                return String::from_utf8(out).map_err(|_| Error::BadResponse("not UTF-8"));
            }
            out.extend_from_slice(&self.buf[self.pos..self.len]);
            self.pos = self.len;
            // A CR at the end may be the first half of the CRLF, its LF in the next read
            // (`max` 0: the CRLF after a chunk's data).
            let cr = out.last() == Some(&b'\r');
            if out.len() - cr as usize > max {
                return Err(Error::BadResponse("line too long"));
            }
            if self.fill()? == 0 {
                return Err(Error::Truncated);
            }
        }
    }

    /// Reads the head (skipping interim 1xx responses).
    fn read_head(&mut self) -> Result<Head, Error<C::Error>> {
        let mut stray = 0usize;
        for _ in 0..8 {
            let mut raw = Vec::new();
            loop {
                let l = self.line(MAX_LINE)?;
                if raw.is_empty() && l.is_empty() {
                    stray += 1;
                    if stray > 8 {
                        return Err(Error::BadResponse("too many empty lines before status"));
                    }
                    continue; // tolerate stray CRLFs before the status line
                }
                raw.extend_from_slice(l.as_bytes());
                raw.extend_from_slice(b"\r\n");
                if raw.len() > MAX_HEAD {
                    return Err(Error::HeadTooLarge);
                }
                if l.is_empty() {
                    break;
                }
            }
            let h = parse_head(&raw).map_err(Error::BadResponse)?;
            if (100..200).contains(&h.status) && h.status != 101 {
                continue;
            }
            return Ok(h);
        }
        Err(Error::BadResponse("too many interim responses"))
    }

    /// Reads body bytes into `out`; `Ok(0)` at the end of the body.
    pub fn read(&mut self, out: &mut [u8]) -> Result<usize, Error<C::Error>> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            match self.body {
                Body::None | Body::Done => return Ok(0),
                Body::Length(0) => {
                    self.body = Body::Done;
                    return Ok(0);
                }
                Body::Length(rem) | Body::Chunk(rem) => {
                    let want = (out.len() as u64).min(rem) as usize;
                    let n = self.take(&mut out[..want])?;
                    if n == 0 {
                        return Err(Error::Truncated);
                    }
                    let left = rem - n as u64;
                    self.body = match self.body {
                        Body::Length(_) => Body::Length(left),
                        _ if left == 0 => Body::ChunkEnd,
                        _ => Body::Chunk(left),
                    };
                    self.received += n as u64;
                    return Ok(n);
                }
                Body::Close => {
                    let n = self.take(out)?;
                    if n == 0 {
                        self.body = Body::Done;
                    }
                    self.received += n as u64;
                    return Ok(n);
                }
                Body::ChunkSize => {
                    let l = self.line(1024)?;
                    let hex = l.split(';').next().unwrap_or("").trim();
                    if hex.is_empty()
                        || hex.len() > 15
                        || !hex.bytes().all(|b| b.is_ascii_hexdigit())
                    {
                        return Err(Error::BadResponse("bad chunk size"));
                    }
                    let size = u64::from_str_radix(hex, 16)
                        .map_err(|_| Error::BadResponse("bad chunk size"))?;
                    self.body = if size == 0 {
                        Body::Trailers
                    } else {
                        Body::Chunk(size)
                    };
                }
                Body::ChunkEnd => {
                    if !self.line(0)?.is_empty() {
                        return Err(Error::BadResponse("chunk data longer than its size"));
                    }
                    self.body = Body::ChunkSize;
                }
                Body::Trailers => {
                    let mut total = 0;
                    loop {
                        let l = self.line(MAX_LINE)?;
                        total += l.len() + 2;
                        if total > MAX_HEAD {
                            return Err(Error::HeadTooLarge);
                        }
                        if l.is_empty() {
                            break;
                        }
                    }
                    self.body = Body::Done;
                }
            }
        }
    }

    /// Buffered bytes first, then straight from the connection.
    fn take(&mut self, out: &mut [u8]) -> Result<usize, Error<C::Error>> {
        if self.pos < self.len {
            let n = out.len().min(self.len - self.pos);
            out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
            self.pos += n;
            return Ok(n);
        }
        if self.eof {
            return Ok(0);
        }
        let n = self.conn.read(out).map_err(Error::Io)?;
        if n == 0 {
            self.eof = true;
        }
        Ok(n)
    }

    /// The whole body, refusing more than `limit` bytes.
    pub fn read_to_end(&mut self, limit: usize) -> Result<Vec<u8>, Error<C::Error>> {
        let mut v = Vec::new();
        let mut b = vec![0u8; 8192];
        loop {
            let n = self.read(&mut b)?;
            if n == 0 {
                return Ok(v);
            }
            if v.len() + n > limit {
                return Err(Error::BadResponse("body too large"));
            }
            v.extend_from_slice(&b[..n]);
        }
    }

    /// Total body length if the server announced it.
    pub fn content_length(&self) -> Option<u64> {
        self.head.content_length().ok().flatten()
    }

    pub fn into_conn(self) -> C {
        self.conn
    }

    /// The connection the response is read from (e.g. to report its TLS parameters).
    pub fn conn(&self) -> &C {
        &self.conn
    }
}

/// What [`fetch`] reports along the way (for `curl -v`).
pub enum Trace<'a> {
    Connecting(&'a Url),
    RequestSent(&'a [u8]),
    Head(&'a Head),
    Redirect(&'a Url),
}

#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub follow_redirects: bool,
    pub max_redirects: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            follow_redirects: true,
            max_redirects: DEFAULT_MAX_REDIRECTS,
        }
    }
}

/// Request headers that carry credentials: dropped by a redirect to another origin.
pub const CREDENTIAL_HEADERS: [&str; 4] = [
    "authorization",
    "proxy-authorization",
    "cookie",
    "x-api-key",
];

/// Whether `name` is one of [`CREDENTIAL_HEADERS`] (ASCII case-insensitive).
pub fn is_credential(name: &str) -> bool {
    CREDENTIAL_HEADERS
        .iter()
        .any(|c| name.eq_ignore_ascii_case(c))
}

/// Same scheme, host and port (the URLs' ports are explicit: a default port equals its
/// explicit spelling).
pub fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme == b.scheme && a.host == b.host && a.port == b.port
}

/// Sends `req` and reads the response head, following redirects if asked. The body is
/// then read from the returned [`Response`].
pub fn fetch<K: Connector>(
    k: &mut K,
    mut req: Request,
    opts: &Options,
    user_agent: &str,
    trace: &mut dyn FnMut(Trace),
) -> Result<Response<K::Conn>, Error<K::Error>> {
    let mut seen: Vec<String> = Vec::new();
    loop {
        // The connector handles both schemes (or refuses https itself).
        trace(Trace::Connecting(&req.url));
        let mut conn = k.connect(&req.url).map_err(Error::Io)?;
        let bytes = req
            .encode(user_agent)
            .map_err(|_| Error::BadRequestHeader)?;
        trace(Trace::RequestSent(&bytes));
        conn.write_all(&bytes).map_err(Error::Io)?;
        let mut r = Response {
            head: Head::default(),
            url: req.url.clone(),
            conn,
            buf: vec![0u8; BUF],
            pos: 0,
            len: 0,
            eof: false,
            body: Body::None,
            received: 0,
        };
        r.head = r.read_head()?;
        trace(Trace::Head(&r.head));
        let head_req = req.method.eq_ignore_ascii_case("HEAD");
        r.body = if head_req || matches!(r.head.status, 204 | 304) || r.head.status < 200 {
            Body::None
        } else if r.head.chunked() {
            Body::ChunkSize
        } else {
            match r.head.content_length().map_err(Error::BadResponse)? {
                Some(n) => Body::Length(n),
                None => Body::Close,
            }
        };
        if !(opts.follow_redirects && r.head.is_redirect()) {
            return Ok(r);
        }
        let Some(loc) = r.head.header("location") else {
            return Ok(r); // nowhere to go: hand the 3xx to the caller
        };
        let next = req.url.join(loc).map_err(Error::Url)?;
        seen.push(req.url.to_string());
        if seen.len() > opts.max_redirects {
            return Err(Error::TooManyRedirects);
        }
        let target = next.to_string();
        if seen.contains(&target) {
            return Err(Error::RedirectLoop);
        }
        trace(Trace::Redirect(&next));
        let status = r.head.status;
        // 303 always, and 301/302 after a POST, continue as GET without a body (what
        // browsers and curl do); 307/308 repeat the request as is.
        if status == 303 || (matches!(status, 301 | 302) && req.method.eq_ignore_ascii_case("POST"))
        {
            if !head_req {
                req.method = String::from("GET");
            }
            req.body.clear();
            req.headers
                .retain(|(n, _)| !n.eq_ignore_ascii_case("content-length"));
        }
        // Credentials-like headers follow only to the same origin (scheme, host and port):
        // never to another host or port, never from https to http.
        if !same_origin(&req.url, &next) {
            req.headers.retain(|(n, _)| !is_credential(n));
        }
        req.url = next;
    }
}
