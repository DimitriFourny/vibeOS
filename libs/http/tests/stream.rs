//! The push response decoder and the server-sent events parser, fed at every split.

use vibe_http::http::{Request, parse_head};
use vibe_http::push::{PushError, ResponseDecoder};
use vibe_http::sse::{Event, Parser, SseError};
use vibe_http::url::Url;

/// Feeds `wire` in pieces cut at `cuts`, returns (status, body, finish result).
fn decode(wire: &[u8], cuts: &[usize]) -> Result<(u16, Vec<u8>), PushError> {
    let mut d = ResponseDecoder::new(false);
    let mut body = Vec::new();
    let mut last = 0;
    for &c in cuts.iter().chain(std::iter::once(&wire.len())) {
        let c = c.clamp(last, wire.len());
        d.feed(&wire[last..c], &mut body)?;
        last = c;
    }
    d.finish()?;
    Ok((d.head().map_or(0, |h| h.status), body))
}

fn every_split(wire: &[u8], want: Result<(u16, Vec<u8>), PushError>) {
    for i in 0..=wire.len() {
        assert_eq!(decode(wire, &[i]), want, "split at {i}");
    }
    for i in 0..=wire.len() {
        for j in (i..=wire.len()).step_by(7) {
            assert_eq!(decode(wire, &[i, j]), want, "splits at {i},{j}");
        }
    }
    let ones: Vec<usize> = (0..wire.len()).collect();
    assert_eq!(decode(wire, &ones), want, "byte by byte");
}

#[test]
fn content_length_body() {
    every_split(
        b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhelloEXTRA",
        Ok((200, b"hello".to_vec())),
    );
}

#[test]
fn chunked_body_with_extensions_and_trailers() {
    every_split(
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3;x=y\r\nabc\r\n1\r\nd\r\n0\r\nX-T: 1\r\n\r\n",
        Ok((200, b"abcd".to_vec())),
    );
    // A chunk-size line of exactly the longest length, its CR and LF in separate pieces.
    let ext = "e".repeat(1022);
    every_split(
        format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2;{ext}\r\nhi\r\n0\r\n\r\n")
            .as_bytes(),
        Ok((200, b"hi".to_vec())),
    );
    // Bare LF line endings are tolerated.
    every_split(
        b"HTTP/1.1 200 OK\nTransfer-Encoding: chunked\n\n2\nhi\n0\n\n",
        Ok((200, b"hi".to_vec())),
    );
}

#[test]
fn until_close_body_and_interim_heads() {
    every_split(
        b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 429 Too Many\r\nRetry-After: 7\r\n\r\nslow down",
        Ok((429, b"slow down".to_vec())),
    );
    let mut d = ResponseDecoder::new(false);
    d.feed(
        b"HTTP/1.1 429 X\r\nretry-after: 12\r\nContent-Length: 0\r\n\r\n",
        &mut Vec::new(),
    )
    .unwrap();
    assert!(d.is_done());
    assert_eq!(d.head().unwrap().retry_after_secs(), Some(12));
}

#[test]
fn truncation_and_bad_framing() {
    every_split(
        b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nshort",
        Err(PushError::Truncated),
    );
    every_split(
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nabc",
        Err(PushError::Truncated),
    );
    every_split(b"HTTP/1.1 200 OK\r\nContent-", Err(PushError::Truncated));
    every_split(
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n",
        Err(PushError::BadResponse("bad chunk size")),
    );
    every_split(
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nabc\r\n0\r\n\r\n",
        Err(PushError::BadResponse("chunk data longer than its size")),
    );
    every_split(
        b"SMTP ready\r\n\r\n",
        Err(PushError::BadResponse("not an HTTP/1.x status line")),
    );
    let mut big = b"HTTP/1.1 200 OK\r\n".to_vec();
    big.extend(std::iter::repeat_n(b'a', 70_000));
    assert_eq!(decode(&big, &[]), Err(PushError::HeadTooLarge));
    let mut d = ResponseDecoder::new(false);
    let mut long_size = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
    long_size.extend(std::iter::repeat_n(b'0', 5000));
    assert_eq!(
        d.feed(&long_size, &mut Vec::new()),
        Err(PushError::BadResponse("line too long"))
    );
}

#[test]
fn post_request_encoding() {
    let r = Request::post(
        Url::parse("http://10.0.2.2:8787/v1/messages").unwrap(),
        "application/json",
        b"{}".to_vec(),
    );
    let bytes = r.encode("agent").unwrap();
    let text = String::from_utf8(bytes).unwrap();
    assert!(text.starts_with("POST /v1/messages HTTP/1.1\r\n"), "{text}");
    assert!(text.contains("Content-Type: application/json\r\n"));
    assert!(text.contains("Content-Length: 2\r\n"));
    assert!(text.ends_with("\r\n\r\n{}"));
    let h = parse_head(b"HTTP/1.1 200 OK\r\nRetry-After: soon\r\n\r\n").unwrap();
    assert_eq!(h.retry_after_secs(), None);
}

// ---- SSE ---------------------------------------------------------------------------------

fn events(wire: &[u8], cuts: &[usize]) -> Result<Vec<Event>, SseError> {
    let mut p = Parser::new(1 << 16);
    let mut out = Vec::new();
    let mut last = 0;
    for &c in cuts.iter().chain(std::iter::once(&wire.len())) {
        let c = c.clamp(last, wire.len());
        p.feed(&wire[last..c], &mut |e| out.push(e))?;
        last = c;
    }
    Ok(out)
}

fn ev(event: &str, data: &str) -> Event {
    Event {
        event: event.into(),
        data: data.into(),
        id: None,
    }
}

fn sse_every_split(wire: &[u8], want: &[Event]) {
    for i in 0..=wire.len() {
        for j in (i..=wire.len()).step_by(3) {
            assert_eq!(events(wire, &[i, j]).unwrap(), want, "splits at {i},{j}");
        }
    }
}

#[test]
fn sse_basic_named_and_data_only() {
    sse_every_split(
        b"event: message_start\ndata: {\"a\":1}\n\nevent: ping\ndata: {}\n\n",
        &[ev("message_start", "{\"a\":1}"), ev("ping", "{}")],
    );
    sse_every_split(
        b": keep-alive\n\ndata: {\"x\":\"\xc3\xa9\"}\n\ndata: [DONE]\n\n",
        &[ev("message", "{\"x\":\"\u{e9}\"}"), ev("message", "[DONE]")],
    );
}

#[test]
fn sse_line_endings_multiline_and_fields() {
    // CRLF, CR and LF; multi-line data; no space after the colon; a field without a colon.
    sse_every_split(
        b"\xef\xbb\xbfdata:a\r\ndata: b\rdata\n\r\nevent:e\nid: 7\nretry: 10\nfoo: bar\ndata: x\n\n",
        &[
            ev("message", "a\nb\n"),
            Event {
                event: "e".into(),
                data: "x".into(),
                id: Some("7".into()),
            },
        ],
    );
    // A block without data dispatches nothing; its event name does not leak into the next.
    sse_every_split(b"event: lost\n\ndata: 1\n\n", &[ev("message", "1")]);
}

#[test]
fn sse_unterminated_event_is_reported_by_finish() {
    let mut p = Parser::new(1024);
    let mut n = 0;
    p.feed(b"data: complete\n\ndata: cut", &mut |_| n += 1)
        .unwrap();
    assert_eq!(n, 1);
    assert!(p.finish());
    let mut p = Parser::new(1024);
    p.feed(b"data: x\n\n", &mut |_| {}).unwrap();
    assert!(!p.finish());
}

#[test]
fn sse_limits_and_utf8() {
    let mut p = Parser::new(16);
    assert_eq!(p.feed(&[b'a'; 17], &mut |_| {}), Err(SseError::TooLarge));
    let mut p = Parser::new(16);
    assert_eq!(
        p.feed(b"data: 0123456789\ndata: 0123456789\n", &mut |_| {}),
        Err(SseError::TooLarge)
    );
    assert_eq!(events(b"data: \xff\n\n", &[]), Err(SseError::InvalidUtf8));
}
