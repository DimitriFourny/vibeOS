//! Tests added after the security review: a full-transcript known answer (initial exchange
//! and re-key), per-phase deadlines, keep-alive probes, requests after start, NUL in `exec`
//! and `env`, pre-authentication re-keys, and errors of the glue's calls being kept.

use std::vec;
use std::vec::Vec;

use vibe_crypto::aead::ChaCha20Poly1305OpenSsh;

use super::*;
use crate::msg::*;
use crate::transport::{Receiver, Sender};
use crate::wire::{put_string, put_u32};

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn key64(s: &str) -> [u8; 64] {
    hex(s).try_into().unwrap()
}

// Produced by `python3 -I libs/ssh/src/tests/kat_gen.py` (an independent computation: its
// own splitmix64, X25519, Ed25519 public key, hashlib SHA-256, RFC 4253/8731 encodings).
const H1: &str = "4a8403cfd43b9f2255c288343ede24fe717d2eed7c1ba669727eba4d3b8781ee";
const C1: &str = "67dd59165b51591262fc3f0a29b857beeef916183ec72a08c74b36a18fe41a6baa20321a9b39c20b2f040413618e5e27ddf0f8c56584bc13f47c50dd2e4b753a";
const D1: &str = "52ad260e69288864a4cf1e17f2304014519e7a01bda9510c0cfa8f4bed05fac98a34f2bc4d7a04cf6da79226e63e57fd75b924e782087e87d601a404010683ce";
const H2: &str = "433cacea8b4c2f96ba631190fd2ffc56568e0a9a04baab8c58091f890ad4d238";
const C2: &str = "9f09baa59be06ac62fa636db200fe3cc9b37c955a29903deb9d3a822976d6074a397d37a30e6dac672d162eab09f7d12c17bd5b9e1445bf803934514cbcd0cb4";
const D2: &str = "210d41aa61604787f89099ca9a204565c21475c5075af360ee8443059f6d8b11bf7cb6657f518e87a1c220dcd9a4ba971aab2cdf58f57bb3985277243ec10732";

/// Opens one packet of `wire` with `key` at sequence number `seq`; returns its payload.
fn open(key: &str, seq: u32, wire: &[u8]) -> Vec<u8> {
    let mut r = Receiver::new();
    r.set_key(ChaCha20Poly1305OpenSsh::new(&key64(key)));
    r.set_seq(seq);
    let sp = r.space();
    sp[..wire.len()].copy_from_slice(wire);
    r.filled(wire.len());
    let range = r.next_packet().unwrap().expect("a whole packet");
    r.buf[range].to_vec()
}

/// One packet sealed with `key` as the first under it (sequence number 0, strict KEX).
fn seal(key: &str, payload: &[u8]) -> Vec<u8> {
    let mut s = Sender::new();
    s.set_key(ChaCha20Poly1305OpenSsh::new(&key64(key)));
    s.send(&[payload]).unwrap();
    s.pending().to_vec()
}

/// Skips the identification line and `n` packets in the clear; returns the rest.
fn after_clear(mut w: &[u8], n: usize) -> &[u8] {
    let nl = w.iter().position(|&b| b == b'\n').unwrap();
    w = &w[nl + 1..];
    for _ in 0..n {
        let len = u32::from_be_bytes(w[..4].try_into().unwrap()) as usize;
        w = &w[4 + len..];
    }
    w
}

#[test]
fn full_transcript_known_answers() {
    // Initial exchange, everything the server says captured.
    let mut p = Pair::new(Limits::default());
    let mut server_wire = Vec::new();
    for _ in 0..20 {
        let b = p.c.take_output();
        assert!(p.feed_server(&b));
        let out = p.s.output().to_vec();
        p.s.output_sent(out.len());
        if b.is_empty() && out.is_empty() {
            break;
        }
        server_wire.extend_from_slice(&out);
        p.c.input(&out).unwrap();
    }
    assert_eq!(p.s.session_id().unwrap().to_vec(), hex(H1));
    assert_eq!(p.s.last_exchange_hash().unwrap().to_vec(), hex(H1));
    // KEXINIT, KEX_ECDH_REPLY, NEWKEYS in the clear, then EXT_INFO under D1 (sequence 0).
    let ext = open(D1, 0, after_clear(&server_wire, 3));
    assert_eq!(ext[0], EXT_INFO);
    // A packet under C1 (the client's first) is accepted; the reply opens under D1.
    let mut m = vec![SERVICE_REQUEST];
    put_string(&mut m, b"ssh-userauth");
    assert!(p.feed_server(&seal(C1, &m)));
    let reply = p.s.output().to_vec();
    assert_eq!(open(D1, 1, &reply)[0], SERVICE_ACCEPT);

    // Same seeds, logged in, then a client-initiated re-key: new keys from H2 and the
    // session id H1.
    let mut p = Pair::new(Limits::default());
    p.login();
    p.c.start_kex().unwrap();
    assert!(p.pump());
    assert!(matches!(p.c.take_events()[..], [ClientEvent::KexDone(_)]));
    assert_eq!(p.s.session_id().unwrap().to_vec(), hex(H1));
    let mut m = vec![GLOBAL_REQUEST];
    put_string(&mut m, b"x@test");
    m.push(1);
    assert!(p.feed_server(&seal(C2, &m)));
    let reply = p.s.output().to_vec();
    assert_eq!(open(D2, 0, &reply), [REQUEST_FAILURE]);
    assert_eq!(p.s.last_exchange_hash().unwrap().to_vec(), hex(H2));
}

#[test]
fn silent_peers_end_at_each_phase_deadline() {
    let l = Limits::default();
    // Nothing at all: the identification deadline.
    let mut p = Pair::new(l);
    assert_eq!(p.s.deadline(), Some(l.version_timeout_ms));
    p.now = l.version_timeout_ms;
    p.poll_server();
    assert!(matches!(p.err, Some(Error::Timeout(_))));
    // A version line, then silence: the key exchange deadline (counted from the start: the
    // line did not extend it).
    let mut p = Pair::new(l);
    p.now = l.version_timeout_ms - 1;
    assert!(p.feed_server(b"SSH-2.0-slow\r\n"));
    assert_eq!(p.s.deadline(), Some(l.initial_kex_timeout_ms));
    p.now = l.initial_kex_timeout_ms;
    p.poll_server();
    assert!(matches!(p.err, Some(Error::Timeout(_))));
    // Key exchange done: still its deadline until the client's first packet under the new
    // keys; then the login grace.
    let mut p = Pair::new(l);
    assert!(p.pump());
    assert_eq!(p.s.deadline(), Some(l.initial_kex_timeout_ms));
    p.c.service_request(b"ssh-userauth").unwrap();
    assert!(p.pump());
    assert_eq!(p.s.deadline(), Some(l.login_grace_ms));
    // A trickle of auth failures does not extend it either.
    for t in [5_000, 15_000, 25_000] {
        p.now = t;
        p.c.userauth_method("vibe", "none", &[]).unwrap();
        assert!(p.pump());
    }
    p.now = l.login_grace_ms;
    p.poll_server();
    assert!(matches!(p.err, Some(Error::Timeout(_))));
}

#[test]
fn keepalive_probes_live_and_dead_clients() {
    let l = Limits {
        alive_interval_ms: 1000,
        alive_max: 3,
        ..Limits::default()
    };
    let mut p = Pair::new(l);
    p.login();
    p.start(None);
    // Traffic more often than the interval: no probe, and the deadline follows it.
    for t in [500, 1400, 2300] {
        p.now = t;
        p.c.window_adjust(0, 1).unwrap();
        assert!(p.pump());
        assert_eq!(p.s.deadline(), Some(t + 1000));
    }
    assert!(!p.c.take_events().contains(&ClientEvent::GlobalRequest));
    // Idle: a probe per interval, each answered (REQUEST_FAILURE) — for many intervals.
    for i in 1..=10 {
        p.now = 2300 + i * 1000;
        assert!(p.pump(), "{:?}", p.err);
        assert_eq!(
            p.c.take_events(),
            [ClientEvent::GlobalRequest],
            "interval {i}"
        );
    }
    // A dead client (reads nothing, answers nothing): disconnected after 3 more probes.
    p.client_reads = false;
    let base = p.now;
    for i in 1..=3 {
        p.now = base + i * 1000;
        p.poll_server();
        assert!(p.err.is_none(), "probe {i}");
    }
    p.now = base + 4000;
    p.poll_server();
    assert!(matches!(p.err, Some(Error::Timeout(_))), "{:?}", p.err);

    // A reply nobody asked for ends the connection.
    let mut p = Pair::new(l);
    p.login();
    p.c.send_raw(&[REQUEST_SUCCESS]).unwrap();
    assert!(!p.pump());
}

#[test]
fn requests_after_start_are_refused() {
    let mut p = Pair::new(Limits::default());
    p.login();
    let ch = p.start(None);
    p.c.exec(ch, "echo second").unwrap();
    p.c.request(ch, "shell", true, &[]).unwrap();
    p.c.pty(ch, "xterm", 80, 24).unwrap();
    let mut env = Vec::new();
    put_string(&mut env, b"LANG");
    put_string(&mut env, b"C");
    p.c.request(ch, "env", true, &env).unwrap();
    assert!(p.pump());
    let ev = p.c.take_events();
    assert_eq!(ev.len(), 4, "{ev:?}");
    assert!(
        ev.iter().all(|e| matches!(e, ClientEvent::Failure(_))),
        "{ev:?}"
    );
    assert!(p.take().is_empty(), "no second Start");
    assert!(p.s.channel_command(ch).is_none());
}

#[test]
fn nul_and_oversized_values_are_refused_not_fatal() {
    let mut p = Pair::new(Limits::default());
    p.login();
    let local = p.c.open_session(1 << 20, 32768).unwrap();
    assert!(p.pump());
    p.c.take_events();
    let env = |n: &[u8], v: &[u8]| {
        let mut b = Vec::new();
        put_string(&mut b, n);
        put_string(&mut b, v);
        b
    };
    p.c.request(0, "env", true, &env(b"LANG", b"C\0X=1"))
        .unwrap();
    p.c.request(0, "env", true, &env(b"LANG\0X", b"C")).unwrap();
    p.c.request(0, "env", true, &env(b"LANG", &[b'a'; 300]))
        .unwrap();
    p.c.request(0, "env", true, &env(b"LANG", &[0xff, 0xfe]))
        .unwrap();
    let mut term = Vec::new();
    put_string(&mut term, &[b'x'; 300]);
    for v in [80u32, 24, 0, 0] {
        put_u32(&mut term, v);
    }
    put_string(&mut term, &[0]);
    p.c.request(0, "pty-req", true, &term).unwrap();
    p.c.exec(0, "echo safe\0\u{1e}\0/\0EVIL=1").unwrap();
    let long: std::string::String =
        core::iter::repeat_n('a', crate::server::MAX_COMMAND + 1).collect();
    p.c.exec(0, &long).unwrap();
    assert!(
        p.pump(),
        "refusals must not end the connection: {:?}",
        p.err
    );
    assert_eq!(p.c.take_events(), vec![ClientEvent::Failure(local); 7]);
    assert!(p.take().is_empty());
    assert!(p.s.channel_env(0).is_empty());
    // And the channel still works.
    p.c.exec(0, "echo ok").unwrap();
    assert!(p.pump());
    assert_eq!(p.take(), [Got::Start(0)]);
}

#[test]
fn rekey_before_authentication_is_refused() {
    let mut p = Pair::new(Limits::default());
    assert!(p.pump());
    p.c.start_kex().unwrap();
    assert!(!p.pump());
    assert!(matches!(p.err, Some(Error::Protocol { .. })));
}

#[test]
fn errors_of_glue_calls_are_kept() {
    let mut p = Pair::new(Limits::default());
    p.login();
    let ch = p.start(Some("cat"));
    // The sender at the end of its sequence space: the next send fails...
    p.s.tx_set_seq_for_test(u32::MAX);
    assert!(p.s.channel_send(ch, b"x").is_err());
    // ... and the connection is over: poll reports it, nothing more is sent.
    assert!(p.s.error().is_some());
    assert!(p.s.poll(p.now).is_err());
    assert_eq!(p.s.channel_room(ch), 0);
    assert!(p.s.channel_eof(ch).is_err());
    assert!(p.s.channel_consumed(ch, 1).is_err());
}

#[test]
fn authorized_keys_load_once_and_only_when_authentication_starts() {
    use crate::keys::AuthorizedKeys;
    use crate::server::{Config, KeySource, Server};
    use std::cell::Cell;
    use std::rc::Rc;
    let loads = Rc::new(Cell::new(0));
    let l = loads.clone();
    let cfg = Config {
        authorized_keys: KeySource::Load(std::boxed::Box::new(move || {
            l.set(l.get() + 1);
            AuthorizedKeys::from_keys(vec![*user_key().public()])
        })),
        limits: Limits::default(),
    };
    let mut p = Pair::new(Limits::default());
    p.s = Server::new(host_key(), cfg, TestRng(1), 0);
    // Key exchange, service, a "none" probe: nothing loaded yet.
    assert!(p.pump());
    p.c.service_request(b"ssh-userauth").unwrap();
    p.c.userauth_method("vibe", "none", &[]).unwrap();
    assert!(p.pump());
    assert_eq!(loads.get(), 0);
    // The first public key attempt loads them; later ones reuse them.
    p.c.userauth_request("vibe", &stranger_key(), true).unwrap();
    p.c.userauth_request("vibe", &user_key(), false).unwrap();
    p.c.userauth_request("vibe", &user_key(), true).unwrap();
    assert!(p.pump());
    assert_eq!(loads.get(), 1);
    assert!(p.s.is_authenticated());
}

/// A client being served slowly (it reads a trickle of a large output backlog, so input
/// processing stays paused and its packets wait) is alive: bytes moving either way count,
/// it is not probed to death.
#[test]
fn slow_reader_is_not_taken_for_dead() {
    let l = Limits {
        alive_interval_ms: 1000,
        alive_max: 2,
        ..Limits::default()
    };
    let mut p = Pair::new(l);
    p.login();
    let ch = p.start(Some("x"));
    // Requests that each need a reply, while the client does not read: the output grows
    // past the backlog limit and input processing pauses.
    p.client_reads = false;
    for _ in 0..20_000 {
        p.c.request(ch, "keepalive@openssh.com", true, &[]).unwrap();
    }
    let pending = p.c.take_output();
    let mut at = 0;
    while p.s.output().len() <= crate::server::OUTPUT_LIMIT {
        let n = p.s.input_space().len().min(pending.len() - at);
        assert!(n > 0);
        p.s.input_space()[..n].copy_from_slice(&pending[at..at + n]);
        p.s.input_filled(n);
        at += n;
        p.poll_server();
    }
    assert!(p.s.output().len() > crate::server::OUTPUT_LIMIT);
    // For 20 intervals the client reads a byte every 400 ms (a link too slow to deliver one
    // reply per interval) and keeps sending.
    for i in 1..=50u64 {
        p.now = i * 400;
        p.s.output_sent(1);
        let n = p.s.input_space().len().min(pending.len() - at).min(64);
        p.s.input_space()[..n].copy_from_slice(&pending[at..at + n]);
        p.s.input_filled(n);
        at += n;
        p.poll_server();
        assert!(p.err.is_none(), "dropped at {} ms: {:?}", p.now, p.err);
    }
    assert!(
        p.s.output().len() > crate::server::OUTPUT_LIMIT,
        "input stayed paused"
    );
}

/// The same canned bytes for every connection (version line, KEXINIT, KEX_ECDH_INIT with an
/// arbitrary point, NEWKEYS; no X25519 by the client): the reviewer's third proof of concept.
fn canned() -> Vec<u8> {
    let mut tx = Sender::new();
    tx.raw(b"SSH-2.0-x\r\n");
    tx.send(&[&crate::kex::client_kexinit(&[0; 16])]).unwrap();
    let mut init = vec![KEX_ECDH_INIT];
    put_string(&mut init, &[0x42; 32]);
    tx.send(&[&init]).unwrap();
    tx.send(&[&[NEWKEYS]]).unwrap();
    tx.pending().to_vec()
}

/// Canned bytes do not reach the never-evicted class: they stay in key exchange (evictable,
/// so a newcomer gets in) and end at the key exchange deadline, not the login grace. A real
/// client reaches `Authenticating` with its first encrypted packet.
#[test]
fn canned_key_exchange_stays_evictable() {
    use crate::admit::{Admit, Progress, Slot, admit};
    let bytes = canned();
    let mut slots = Vec::new();
    let mut held = Vec::new();
    for seed in 0..3 {
        let mut p = Pair::with_seeds(Limits::default(), seed + 10, 99);
        assert!(p.feed_server(&bytes), "{:?}", p.err);
        assert_eq!(p.s.progress(), Progress::KeyExchange);
        slots.push(Slot {
            progress: p.s.progress(),
        });
        held.push(p);
    }
    assert!(matches!(
        admit(&slots, 6, 3, &mut TestRng(5)),
        Admit::Evict(_)
    ));
    // The key exchange deadline (10 s), not the login grace (30 s), ends them.
    let l = Limits::default();
    for p in &mut held {
        assert_eq!(p.s.deadline(), Some(l.initial_kex_timeout_ms));
        p.now = l.initial_kex_timeout_ms;
        p.poll_server();
        assert!(matches!(p.err, Some(Error::Timeout(_))), "{:?}", p.err);
    }
    // A real client: NEWKEYS alone is not enough, its first encrypted packet is.
    let mut p = Pair::new(Limits::default());
    assert!(p.pump());
    assert_eq!(p.s.progress(), Progress::KeyExchange);
    p.c.service_request(b"ssh-userauth").unwrap();
    assert!(p.pump());
    assert_eq!(p.s.progress(), Progress::Authenticating);
    assert_eq!(p.s.deadline(), Some(l.login_grace_ms));
}
