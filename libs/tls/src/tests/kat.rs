//! Known answers.
//!
//! * RFC 8448: see `rfc8448.rs` (the full traces, extracted from the RFC's text).
//! * A recorded session with `openssl s_server` (`tests/data/kat/openssl_session.bin`, made
//!   by `tests/interop.rs::record_openssl_session`): this client, with fixed randomness and
//!   time, must produce byte for byte the records it sent then, and accept the server's.

use alloc::vec::Vec;

use super::*;

/// A recorded session (`VTLSREC2`, written by `tests/interop.rs::record_openssl_sessions`):
/// what the client was configured with, everything it sent and received, and the actions the
/// application took (each at an offset of the server's byte stream), so a replay is exact.
pub struct Recording {
    pub now: u64,
    pub seed: u8,
    pub probe_hello_retry: bool,
    pub suites: Vec<CipherSuite>,
    pub host: Vec<u8>,
    pub anchor: Vec<u8>,
    pub alpn: Vec<u8>,
    pub client: Vec<u8>,
    pub server: Vec<u8>,
    pub response: Vec<u8>,
    pub events: Vec<(usize, Event)>,
    pub key_updates_received: u64,
    pub key_updates_sent: u64,
    pub closed: bool,
    pub saw_hrr: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Write(Vec<u8>),
    KeyUpdate(bool),
}

pub const BASIC: &[u8] = include_bytes!("../../tests/data/kat/basic.bin");
pub const HRR: &[u8] = include_bytes!("../../tests/data/kat/hrr.bin");
pub const KEY_UPDATE: &[u8] = include_bytes!("../../tests/data/kat/keyupdate.bin");

/// The basic session (P-256 server, `GET` over `-WWW`, close_notify at the end).
pub fn recording() -> Recording {
    parse_recording(BASIC)
}

pub fn parse_recording(b: &[u8]) -> Recording {
    let mut r = Reader::new(b);
    assert_eq!(r.take(8).unwrap(), b"VTLSREC2");
    let now = u64::from_be_bytes(r.take(8).unwrap().try_into().unwrap());
    let seed = r.u8().unwrap();
    let flags = r.u8().unwrap();
    let n = r.u8().unwrap();
    let suites = (0..n)
        .map(|_| CipherSuite::from_code(r.u16().unwrap()).unwrap())
        .collect();
    let sec = |r: &mut Reader| {
        let n = r.u32().unwrap() as usize;
        r.take(n).unwrap().to_vec()
    };
    let (host, anchor, alpn) = (sec(&mut r), sec(&mut r), sec(&mut r));
    let (client, server, response) = (sec(&mut r), sec(&mut r), sec(&mut r));
    let mut events = Vec::new();
    for _ in 0..r.u32().unwrap() {
        let at = r.u32().unwrap() as usize;
        events.push(match r.u8().unwrap() {
            1 => (at, Event::Write(sec(&mut r))),
            2 => (at, Event::KeyUpdate(r.u8().unwrap() == 1)),
            k => panic!("event kind {k}"),
        });
    }
    let key_updates_received = r.u32().unwrap() as u64;
    let key_updates_sent = r.u32().unwrap() as u64;
    let closed = r.u8().unwrap() == 1;
    let saw_hrr = r.u8().unwrap() == 1;
    r.finish().unwrap();
    Recording {
        now,
        seed,
        probe_hello_retry: flags & 1 != 0,
        suites,
        host,
        anchor,
        alpn,
        client,
        server,
        response,
        events,
        key_updates_received,
        key_updates_sent,
        closed,
        saw_hrr,
    }
}

/// A client configured like the recorded one.
pub fn recorded_client(rec: &Recording) -> Client {
    let mut roots = RootStore::new();
    roots.add_der(rec.anchor.clone()).unwrap();
    let mut cfg = Config::new(Arc::new(roots));
    if !rec.alpn.is_empty() {
        cfg.alpn = vec![rec.alpn.clone()];
    }
    if !rec.suites.is_empty() {
        cfg.suites = rec.suites.clone();
    }
    cfg.probe_hello_retry = rec.probe_hello_retry;
    let host = core::str::from_utf8(&rec.host).unwrap();
    Client::new(Arc::new(cfg), host, rec.now, &mut rng(rec.seed)).unwrap()
}

/// Replays `server` (the recorded bytes, or a mutation of them) into a client made like the
/// recorded one, `chunk` bytes at a time, taking the recorded actions at their offsets;
/// returns the client, what it sent, the application data and the final result.
pub fn replay(
    rec: &Recording,
    server: &[u8],
    chunk: usize,
) -> (Client, Vec<u8>, Vec<u8>, Result<()>) {
    let mut c = recorded_client(rec);
    let mut sent = take(&mut c);
    let mut data = Vec::new();
    let mut at = 0;
    let mut r = Ok(());
    let feed_to =
        |c: &mut Client, sent: &mut Vec<u8>, data: &mut Vec<u8>, from: usize, to: usize| {
            for piece in server[from..to].chunks(chunk.max(1)) {
                feed_chunked(c, piece, usize::MAX)?;
                sent.extend_from_slice(&take(c));
                data.extend_from_slice(&read_all(c)?);
            }
            Ok(())
        };
    for (off, ev) in &rec.events {
        let off = (*off).min(server.len()).max(at);
        r = feed_to(&mut c, &mut sent, &mut data, at, off);
        at = off;
        if r.is_err() {
            break;
        }
        // In a mutated stream the client may not be connected here: the action may fail.
        let _ = match ev {
            Event::Write(b) => c.write(b).map(|_| ()),
            Event::KeyUpdate(req) => c.key_update(*req),
        };
        sent.extend_from_slice(&take(&mut c));
    }
    if r.is_ok() {
        r = feed_to(&mut c, &mut sent, &mut data, at, server.len());
    }
    if r.is_ok() && rec.closed {
        r = c.input_eof();
    }
    (c, sent, data, r)
}

fn check_replay(rec: &Recording, what: &str) {
    for chunk in [usize::MAX, 1, 7, 1000] {
        let (c, sent, data, r) = replay(rec, &rec.server, chunk);
        assert_eq!(r, Ok(()), "{what}, chunk {chunk}");
        assert!(!c.is_handshaking());
        assert_eq!(c.peer_closed(), rec.closed, "{what}");
        assert_eq!(data, rec.response, "{what}, chunk {chunk}");
        // Everything we sent is byte for byte what the real client sent to OpenSSL (which
        // accepted it): the same ClientHello(s), Finished, application data and KeyUpdates.
        assert!(
            sent == rec.client,
            "{what}, chunk {chunk}: sent bytes differ"
        );
        assert_eq!(c.key_updates_received, rec.key_updates_received, "{what}");
        assert_eq!(c.key_updates_sent, rec.key_updates_sent, "{what}");
        assert_eq!(c.saw_hello_retry_request(), rec.saw_hrr, "{what}");
    }
}

#[test]
fn openssl_session_replays_byte_for_byte() {
    let rec = recording();
    check_replay(&rec, "basic");
    assert!(rec.response.starts_with(b"HTTP/1.0 200 ok"));
}

/// OpenSSL's HelloRetryRequest (the client offered no key share): the `message_hash`
/// transcript, the cookie-less retry and the second ClientHello against an independent peer.
#[test]
fn openssl_hello_retry_request_replays() {
    let rec = parse_recording(HRR);
    assert!(rec.probe_hello_retry && rec.saw_hrr);
    check_replay(&rec, "hrr");
    assert!(rec.response.starts_with(b"HTTP/1.0 200 ok"));
}

/// TLS_AES_256_GCM_SHA384 (the SHA-384 key schedule) with KeyUpdates both ways (the
/// "traffic upd" label), against OpenSSL.
#[test]
fn openssl_aes256_key_updates_replay() {
    let rec = parse_recording(KEY_UPDATE);
    assert_eq!(rec.suites, vec![CipherSuite::Aes256GcmSha384]);
    assert!(rec.key_updates_received >= 1 && rec.key_updates_sent >= 2);
    check_replay(&rec, "keyupdate");
    assert!(rec.response.ends_with(b"pong\n"));
}
