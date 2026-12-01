//! Deterministic mutation and fuzz tests (own PRNG, fixed seeds, thousands of cases): no
//! panic on any input, no authenticated state without a valid signature, bounded memory.
//!
//! * [`stream_mutations`]: a recorded client stream of a whole session (version, key
//!   exchange, authentication, a session with data, a re-key, close), mutated at the byte
//!   level and replayed into a fresh server with the same randomness. Before the
//!   authentication request is complete in the stream, a mutation must never lead to an
//!   authenticated server.
//! * [`random_messages_after_login`] / [`random_messages_before_login`]: well-encrypted
//!   packets with random message numbers and random or near-valid fields.

use std::vec;
use std::vec::Vec;

use super::*;
use crate::msg::*;
use crate::server::OUTPUT_LIMIT;
use crate::wire::{put_string, put_u32};

/// How much a server may hold for output at most: the limit plus what one input packet can
/// make it queue (a few replies) plus one full channel write.
const OUTPUT_BOUND: usize = OUTPUT_LIMIT + 64 * 1024;

/// The client's whole byte stream for a scripted session, and the offset just after its
/// signed authentication request.
fn record() -> (Vec<u8>, usize) {
    let mut p = Pair::new(Limits::default());
    let mut log = Vec::new();
    let step = |p: &mut Pair, log: &mut Vec<u8>| {
        for _ in 0..100 {
            let b = p.c.take_output();
            if b.is_empty() && p.s.output().is_empty() {
                break;
            }
            log.extend_from_slice(&b);
            assert!(p.feed_server(&b));
            let out = p.s.output().to_vec();
            p.s.output_sent(out.len());
            p.c.input(&out).unwrap();
        }
    };
    step(&mut p, &mut log);
    p.c.service_request(b"ssh-userauth").unwrap();
    p.c.userauth_request("vibe", &stranger_key(), true).unwrap();
    p.c.userauth_request("vibe", &user_key(), false).unwrap();
    p.c.userauth_request("vibe", &user_key(), true).unwrap();
    let auth_end = log.len() + p.c.output_len();
    step(&mut p, &mut log);
    assert!(p.s.is_authenticated());
    p.c.open_session(1 << 20, 32768).unwrap();
    step(&mut p, &mut log);
    p.c.pty(0, "xterm", 80, 24).unwrap();
    p.c.exec(0, "cat").unwrap();
    p.c.data(0, b"hello").unwrap();
    step(&mut p, &mut log);
    p.c.start_kex().unwrap();
    step(&mut p, &mut log);
    p.c.data(0, &[9u8; 3000]).unwrap();
    p.c.eof(0).unwrap();
    p.c.close(0).unwrap();
    step(&mut p, &mut log);
    assert!(p.err.is_none(), "{:?}", p.err);
    (log, auth_end)
}

/// Feeds `stream` in random-sized chunks into a fresh server with the recording's seeds.
/// Returns whether it ended authenticated.
fn replay(stream: &[u8], rng: &mut TestRng) -> bool {
    let mut p = Pair::new(Limits::default());
    let mut at = 0;
    while at < stream.len() {
        let n = (1 + rng.below(2000) as usize).min(stream.len() - at);
        let ok = p.feed_server(&stream[at..at + n]);
        at += n;
        assert!(p.s.output().len() <= OUTPUT_BOUND);
        assert!(p.s.channel_count() <= Limits::default().max_channels);
        // Half the time the client reads (drains the output), half it does not.
        if rng.below(2) == 0 {
            let l = p.s.output().len();
            p.s.output_sent(l);
        }
        if !ok {
            break;
        }
        p.now += rng.below(50);
    }
    p.s.is_authenticated()
}

#[test]
fn stream_mutations() {
    let (stream, auth_end) = record();
    let pads = clear_paddings(&stream);
    assert_eq!(pads.len(), 3, "KEXINIT, ECDH_INIT and NEWKEYS in the clear");
    // Sanity: the recording replays.
    assert!(replay(&stream, &mut TestRng(1)));
    let mut rng = TestRng(0x5eed);
    let mut authenticated_after = 0;
    for _ in 0..3000 {
        let mut m = stream.clone();
        for _ in 0..1 + rng.below(3) {
            if m.is_empty() {
                break;
            }
            let i = rng.below(m.len() as u64) as usize;
            match rng.below(6) {
                0 => m[i] ^= 1 << rng.below(8),
                1 => m[i] ^= 1 + (rng.next() % 255) as u8,
                2 => {
                    let n = 1 + rng.below(64) as usize;
                    let ins: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
                    m.splice(i..i, ins);
                }
                3 => {
                    let n = (1 + rng.below(64) as usize).min(m.len() - i);
                    m.drain(i..i + n);
                }
                4 => m.truncate(i),
                _ => {
                    let n = (1 + rng.below(256) as usize).min(m.len() - i);
                    let dup = m[i..i + n].to_vec();
                    m.splice(i..i, dup);
                }
            }
        }
        // Where the mutated stream first differs from the recording.
        let first = m
            .iter()
            .zip(&stream)
            .position(|(a, b)| a != b)
            .unwrap_or(m.len().min(stream.len()));
        // The padding of the packets sent in the clear is covered by nothing (RFC 4253: the
        // exchange hash covers payloads), so changing only those bytes changes nothing.
        let only_padding =
            m.len() >= auth_end && (0..auth_end).all(|i| m[i] == stream[i] || in_ranges(&pads, i));
        if replay(&m, &mut rng) {
            assert!(
                only_padding,
                "authenticated although the stream was changed at {first} (auth ends at {auth_end})"
            );
            authenticated_after += 1;
        }
    }
    // Mutations after the authentication request leave it authenticated: the property was
    // exercised both ways.
    assert!(authenticated_after > 100, "{authenticated_after}");
}

/// Padding ranges of the packets before encryption starts (version line, KEXINIT,
/// KEX_ECDH_INIT, NEWKEYS).
fn clear_paddings(stream: &[u8]) -> Vec<(usize, usize)> {
    let mut at = stream.iter().position(|&b| b == b'\n').unwrap() + 1;
    let mut out = Vec::new();
    for _ in 0..3 {
        let len = u32::from_be_bytes(stream[at..at + 4].try_into().unwrap()) as usize;
        let pad = stream[at + 4] as usize;
        let end = at + 4 + len;
        out.push((end - pad, end));
        at = end;
    }
    out
}

fn in_ranges(r: &[(usize, usize)], i: usize) -> bool {
    r.iter().any(|&(a, b)| (a..b).contains(&i))
}

fn random_string(rng: &mut TestRng) -> Vec<u8> {
    const WORDS: &[&[u8]] = &[
        b"session",
        b"exec",
        b"shell",
        b"pty-req",
        b"env",
        b"window-change",
        b"signal",
        b"subsystem",
        b"x11-req",
        b"direct-tcpip",
        b"tcpip-forward",
        b"keepalive@openssh.com",
        b"no-more-sessions@openssh.com",
        b"ssh-userauth",
        b"ssh-connection",
        b"publickey",
        b"ssh-ed25519",
        b"INT",
        b"LANG",
        b"xterm",
        b"",
        b"curve25519-sha256",
    ];
    match rng.below(4) {
        0 | 1 => WORDS[rng.below(WORDS.len() as u64) as usize].to_vec(),
        2 => (0..rng.below(40)).map(|_| rng.next() as u8).collect(),
        _ => vec![b'a'; rng.below(5000) as usize],
    }
}

/// A message that is well formed more often than not (so the fuzzer gets past the
/// parsers into the state machine).
fn structured_payload(rng: &mut TestRng) -> Vec<u8> {
    let ch = if rng.below(10) == 0 {
        rng.next() as u32 % 4
    } else {
        rng.below(2) as u32
    };
    let mut m = Vec::new();
    match rng.below(7) {
        0 => {
            m.push(CHANNEL_REQUEST);
            put_u32(&mut m, ch);
            let kinds: [&[u8]; 9] = [
                b"pty-req",
                b"env",
                b"shell",
                b"exec",
                b"window-change",
                b"signal",
                b"subsystem",
                b"x11-req",
                b"keepalive@openssh.com",
            ];
            let k = kinds[rng.below(9) as usize];
            put_string(&mut m, k);
            m.push(rng.below(2) as u8);
            match k {
                b"pty-req" => {
                    put_string(&mut m, &random_string(rng));
                    for _ in 0..4 {
                        put_u32(&mut m, rng.next() as u32);
                    }
                    put_string(&mut m, &random_string(rng));
                }
                b"env" => {
                    put_string(&mut m, if rng.below(2) == 0 { b"LANG" } else { b"LC_X" });
                    put_string(&mut m, &random_string(rng));
                }
                b"exec" | b"signal" | b"subsystem" => put_string(&mut m, &random_string(rng)),
                b"window-change" => {
                    for _ in 0..4 {
                        put_u32(&mut m, rng.next() as u32);
                    }
                }
                _ => {}
            }
        }
        1 => {
            m.push(CHANNEL_WINDOW_ADJUST);
            put_u32(&mut m, ch);
            put_u32(&mut m, rng.below(100_000) as u32);
        }
        2 => {
            m.push(CHANNEL_DATA);
            put_u32(&mut m, ch);
            let d: Vec<u8> = (0..rng.below(3000)).map(|_| rng.next() as u8).collect();
            put_string(&mut m, &d);
        }
        3 => {
            m.push(GLOBAL_REQUEST);
            put_string(&mut m, &random_string(rng));
            m.push(rng.below(2) as u8);
        }
        4 => {
            m.push(CHANNEL_OPEN);
            put_string(&mut m, &random_string(rng));
            put_u32(&mut m, rng.next() as u32);
            put_u32(&mut m, rng.next() as u32);
            put_u32(&mut m, rng.below(70_000) as u32);
        }
        5 => {
            m.push([IGNORE, DEBUG][rng.below(2) as usize]);
            put_string(&mut m, &random_string(rng));
        }
        _ => {
            m.push([CHANNEL_EOF, CHANNEL_CLOSE][rng.below(2) as usize]);
            put_u32(&mut m, ch);
        }
    }
    m
}

fn random_payload(rng: &mut TestRng, types: &[u8]) -> Vec<u8> {
    if rng.below(8) != 0 {
        return structured_payload(rng);
    }
    let t = if rng.below(8) == 0 {
        rng.next() as u8
    } else {
        types[rng.below(types.len() as u64) as usize]
    };
    let mut m = vec![t];
    for _ in 0..rng.below(8) {
        match rng.below(5) {
            0 => put_u32(&mut m, rng.below(4) as u32),
            1 => put_u32(&mut m, rng.next() as u32),
            2 => m.push(rng.below(3) as u8),
            3 => {
                let s = random_string(rng);
                put_string(&mut m, &s);
            }
            _ => m.extend((0..rng.below(20)).map(|_| rng.next() as u8)),
        }
    }
    m
}

#[test]
fn random_messages_after_login() {
    let types = [
        GLOBAL_REQUEST,
        CHANNEL_OPEN,
        CHANNEL_WINDOW_ADJUST,
        CHANNEL_DATA,
        CHANNEL_EXTENDED_DATA,
        CHANNEL_EOF,
        CHANNEL_CLOSE,
        CHANNEL_REQUEST,
        CHANNEL_SUCCESS,
        KEXINIT,
        NEWKEYS,
        KEX_ECDH_INIT,
        SERVICE_REQUEST,
        USERAUTH_REQUEST,
        IGNORE,
        DEBUG,
        UNIMPLEMENTED,
        DISCONNECT,
        REQUEST_SUCCESS,
    ];
    let mut rng = TestRng(0xf022);
    let mut survived = 0;
    let mut processed = 0;
    for _ in 0..400 {
        let mut p = Pair::new(Limits::default());
        p.login();
        // Two channels (so channel messages hit live ones), one or both started.
        p.start(Some("cat"));
        p.c.open_session(1 << 20, 32768).unwrap();
        assert!(p.pump());
        p.c.take_events();
        for _ in 0..30 {
            let m = random_payload(&mut rng, &types);
            p.c.send_raw(&m).unwrap();
            let ok = p.pump_lenient();
            processed += 1;
            assert!(p.s.output().len() <= OUTPUT_BOUND);
            assert!(p.s.channel_count() <= Limits::default().max_channels);
            // Whatever happens, the glue's calls stay safe.
            for ch in 0..4 {
                let _ = p.s.channel_send(ch, b"out");
                let _ = p.s.channel_consumed(ch, 1);
            }
            if !ok {
                break;
            }
        }
        if p.err.is_none() {
            survived += 1;
        }
    }
    std::eprintln!("{processed} random messages, {survived} of 400 connections survived 30");
    assert!(processed > 2000, "the fuzzer dies too early: {processed}");
}

#[test]
fn random_messages_before_login() {
    let types = [
        USERAUTH_REQUEST,
        SERVICE_REQUEST,
        IGNORE,
        CHANNEL_OPEN,
        GLOBAL_REQUEST,
        KEXINIT,
    ];
    let mut rng = TestRng(0xa17);
    for i in 0..400 {
        let mut p = Pair::new(Limits::default());
        assert!(p.pump());
        if i % 2 == 0 {
            p.c.service_request(b"ssh-userauth").unwrap();
        }
        for _ in 0..20 {
            let m = if rng.below(2) == 0 {
                random_payload(&mut rng, &types)
            } else {
                // Near-valid: the authorized key with random signature bytes or fields.
                let blob = user_key().public_blob();
                let mut m = vec![USERAUTH_REQUEST];
                put_string(&mut m, &random_string(&mut rng));
                put_string(
                    &mut m,
                    if rng.below(4) == 0 {
                        b"x"
                    } else {
                        b"ssh-connection"
                    },
                );
                put_string(&mut m, b"publickey");
                m.push(rng.below(3) as u8);
                put_string(&mut m, b"ssh-ed25519");
                put_string(&mut m, &blob);
                let mut sig = Vec::new();
                put_string(&mut sig, b"ssh-ed25519");
                let s: Vec<u8> = (0..64).map(|_| rng.next() as u8).collect();
                put_string(&mut sig, &s);
                put_string(&mut m, &sig);
                m
            };
            p.c.send_raw(&m).unwrap();
            let ok = p.pump_lenient();
            assert!(
                !p.s.is_authenticated(),
                "authenticated without a valid signature"
            );
            assert!(p.s.output().len() <= OUTPUT_BOUND);
            if !ok {
                break;
            }
        }
    }
}

impl Pair {
    /// [`Pair::pump`] where the client tolerates whatever the server says.
    fn pump_lenient(&mut self) -> bool {
        for _ in 0..1000 {
            let to_server = self.c.take_output();
            let ok = self.feed_server(&to_server);
            let out = self.s.output().to_vec();
            self.s.output_sent(out.len());
            if self.c.input(&out).is_err() {
                return false;
            }
            if !ok {
                return false;
            }
            if to_server.is_empty() && out.is_empty() {
                return true;
            }
        }
        true
    }
}
