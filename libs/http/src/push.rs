//! An HTTP/1.1 response decoder driven by the caller: bytes in as they arrive, the head and
//! decoded body bytes out. Unlike [`crate::http::Response`] it never reads by itself, so an
//! event loop can wait on the socket together with anything else (a keyboard, a timer) and
//! stream a long response (server-sent events) without blocking.
//!
//! Same bounds as the pull client: head size, header count, chunk-size line length,
//! trailers. A connection that ends before the announced body is [`PushError::Truncated`].

use alloc::string::String;
use alloc::vec::Vec;

use crate::http::{Head, MAX_HEAD, MAX_LINE, parse_head};

/// Why a response could not be decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushError {
    HeadTooLarge,
    BadResponse(&'static str),
    /// The connection ended before the response did.
    Truncated,
}

impl core::fmt::Display for PushError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            PushError::HeadTooLarge => f.write_str("response headers too large"),
            PushError::BadResponse(w) => write!(f, "invalid HTTP response: {w}"),
            PushError::Truncated => f.write_str("connection closed before the end of the response"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Head,
    Length(u64),
    Close,
    ChunkSize,
    Chunk(u64),
    ChunkEnd,
    Trailers,
    Done,
}

/// Decodes one response (the request was sent with `Connection: close`).
pub struct ResponseDecoder {
    state: State,
    /// Head bytes, then the current chunk-size / CRLF / trailer line.
    line: Vec<u8>,
    stray_bytes: usize,
    interims: u8,
    trailer_bytes: usize,
    head: Option<Head>,
    head_request: bool,
    /// Body bytes delivered so far.
    pub received: u64,
}

impl ResponseDecoder {
    /// `head_request`: the request was `HEAD` (no body follows whatever the headers say).
    pub fn new(head_request: bool) -> ResponseDecoder {
        ResponseDecoder {
            state: State::Head,
            line: Vec::new(),
            stray_bytes: 0,
            interims: 0,
            trailer_bytes: 0,
            head: None,
            head_request,
            received: 0,
        }
    }

    /// The status line and headers, once they are complete.
    pub fn head(&self) -> Option<&Head> {
        self.head.as_ref()
    }

    /// The whole body has been decoded (bytes after it are ignored).
    pub fn is_done(&self) -> bool {
        self.state == State::Done
    }

    /// Decodes `data`, appending body bytes to `body`.
    pub fn feed(&mut self, mut data: &[u8], body: &mut Vec<u8>) -> Result<(), PushError> {
        while !data.is_empty() {
            match self.state {
                State::Done => return Ok(()),
                State::Head => {
                    let used = self.feed_head(data)?;
                    data = &data[used..];
                }
                State::Length(rem) | State::Chunk(rem) => {
                    let n = (data.len() as u64).min(rem) as usize;
                    body.extend_from_slice(&data[..n]);
                    self.received += n as u64;
                    data = &data[n..];
                    let left = rem - n as u64;
                    self.state = match self.state {
                        State::Length(_) if left == 0 => State::Done,
                        State::Length(_) => State::Length(left),
                        _ if left == 0 => State::ChunkEnd,
                        _ => State::Chunk(left),
                    };
                }
                State::Close => {
                    body.extend_from_slice(data);
                    self.received += data.len() as u64;
                    return Ok(());
                }
                State::ChunkSize | State::ChunkEnd | State::Trailers => {
                    let Some(nl) = data.iter().position(|&b| b == b'\n') else {
                        self.line.extend_from_slice(data);
                        self.check_line(true)?;
                        return Ok(());
                    };
                    self.line.extend_from_slice(&data[..nl]);
                    data = &data[nl + 1..];
                    if self.line.last() == Some(&b'\r') {
                        self.line.pop();
                    }
                    self.check_line(false)?;
                    let line = core::mem::take(&mut self.line);
                    self.end_line(&line)?;
                }
            }
        }
        Ok(())
    }

    /// The connection ended: `Ok` if the response is complete.
    pub fn finish(&mut self) -> Result<(), PushError> {
        match self.state {
            State::Done => Ok(()),
            State::Close => {
                self.state = State::Done;
                Ok(())
            }
            _ => Err(PushError::Truncated),
        }
    }

    /// `partial`: the line's LF has not come yet, so a CR at its end may be the first half
    /// of the CRLF (it arrived in an earlier piece than its LF) and does not count.
    fn check_line(&self, partial: bool) -> Result<(), PushError> {
        let max = match self.state {
            State::ChunkSize => 1024,
            State::ChunkEnd => 0,
            _ => MAX_LINE,
        };
        let cr = partial && self.line.last() == Some(&b'\r');
        if self.line.len() - cr as usize > max {
            return Err(match self.state {
                State::ChunkEnd => PushError::BadResponse("chunk data longer than its size"),
                _ => PushError::BadResponse("line too long"),
            });
        }
        Ok(())
    }

    fn end_line(&mut self, line: &[u8]) -> Result<(), PushError> {
        match self.state {
            State::ChunkSize => {
                let text = core::str::from_utf8(line)
                    .map_err(|_| PushError::BadResponse("bad chunk size"))?;
                let hex = text.split(';').next().unwrap_or("").trim();
                if hex.is_empty() || hex.len() > 15 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(PushError::BadResponse("bad chunk size"));
                }
                let size = u64::from_str_radix(hex, 16)
                    .map_err(|_| PushError::BadResponse("bad chunk size"))?;
                self.state = if size == 0 {
                    State::Trailers
                } else {
                    State::Chunk(size)
                };
            }
            State::ChunkEnd => {
                if !line.is_empty() {
                    return Err(PushError::BadResponse("chunk data longer than its size"));
                }
                self.state = State::ChunkSize;
            }
            State::Trailers => {
                self.trailer_bytes += line.len() + 2;
                if self.trailer_bytes > MAX_HEAD {
                    return Err(PushError::HeadTooLarge);
                }
                if line.is_empty() {
                    self.state = State::Done;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Accumulates the head; returns how many bytes of `data` it took.
    fn feed_head(&mut self, data: &[u8]) -> Result<usize, PushError> {
        let mut used = 0;
        for &b in data {
            used += 1;
            // Stray line breaks before the status line are tolerated, up to a small bound.
            if self.line.is_empty() && (b == b'\r' || b == b'\n') {
                self.stray_bytes += 1;
                if self.stray_bytes > 16 {
                    return Err(PushError::BadResponse("too many empty lines before status"));
                }
                continue;
            }
            self.line.push(b);
            if self.line.len() > MAX_HEAD {
                return Err(PushError::HeadTooLarge);
            }
            if b == b'\n'
                && (self.line.ends_with(b"\r\n\r\n")
                    || self.line.ends_with(b"\n\n")
                    || self.line.ends_with(b"\n\r\n"))
            {
                let raw = core::mem::take(&mut self.line);
                let head = parse_head(&normalize(&raw)).map_err(PushError::BadResponse)?;
                if (100..200).contains(&head.status) && head.status != 101 {
                    self.interims += 1;
                    if self.interims >= 8 {
                        return Err(PushError::BadResponse("too many interim responses"));
                    }
                    continue; // an interim response: the real one follows
                }
                self.start_body(head)?;
                return Ok(used);
            }
        }
        Ok(used)
    }

    fn start_body(&mut self, head: Head) -> Result<(), PushError> {
        self.state = if self.head_request || matches!(head.status, 204 | 304) || head.status < 200 {
            State::Done
        } else if head.chunked() {
            State::ChunkSize
        } else {
            match head.content_length().map_err(PushError::BadResponse)? {
                Some(0) => State::Done,
                Some(n) => State::Length(n),
                None => State::Close,
            }
        };
        self.head = Some(head);
        Ok(())
    }
}

/// Lines ending in bare LF become CRLF (what [`parse_head`] expects).
fn normalize(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + 8);
    for (i, &b) in raw.iter().enumerate() {
        if b == b'\n' && (i == 0 || raw[i - 1] != b'\r') {
            out.push(b'\r');
        }
        out.push(b);
    }
    out
}

impl Head {
    /// `Retry-After` as a number of seconds (the HTTP-date form is not understood: `None`).
    pub fn retry_after_secs(&self) -> Option<u64> {
        let v = self.header("retry-after")?.trim();
        if v.is_empty() || v.len() > 10 || !v.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        v.parse().ok()
    }
}

/// Body text for messages (lossy UTF-8, at most `max` bytes).
pub fn text_snippet(body: &[u8], max: usize) -> String {
    let b = &body[..body.len().min(max)];
    String::from_utf8_lossy(b).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::Request;
    use crate::url::Url;

    #[test]
    fn encode_rejects_crlf_in_user_agent_and_host() {
        let url = Url::parse("http://example.com/").unwrap();
        let req = Request::get(url.clone());
        assert!(req.encode("ok/1.0").is_ok());
        assert!(req.encode("bad/1.0\r\nX-Injected: 1").is_err());
        let mut bad_url = url;
        bad_url.host.push_str("\r\nX-Injected: 1");
        assert!(Request::get(bad_url).encode("ok/1.0").is_err());
    }

    #[test]
    fn push_decoder_bounds_stray_crlf_and_interims() {
        let mut dec = ResponseDecoder::new(false);
        let mut body = Vec::new();
        assert!(dec.feed(&[b'\r', b'\n'].repeat(10), &mut body).is_err());

        let mut dec = ResponseDecoder::new(false);
        let mut interims = Vec::new();
        for _ in 0..8 {
            interims.extend_from_slice(b"HTTP/1.1 100 Continue\r\n\r\n");
        }
        assert!(dec.feed(&interims, &mut body).is_err());
    }
}
