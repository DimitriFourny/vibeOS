//! Deterministic mutation and fuzz tests (own PRNG, fixed seeds, thousands of cases): no
//! panic on any input, never "connected" without the server's valid CertificateVerify and
//! Finished, bounded memory.
//!
//! * [`server_stream_mutations`]: the recorded OpenSSL session's server bytes, mutated at the
//!   byte level (flips, random bytes, insertions, deletions, truncations) and replayed into a
//!   client with the recorded randomness, in random-sized pieces. A mutation inside the
//!   handshake that touches anything but a record header's (ignored) version field must keep
//!   the client out of the connected state; any accepted stream must give exactly the
//!   recorded data (or a prefix with an error).
//! * [`random_messages_under_handshake_keys`]: well-encrypted records holding random
//!   handshake messages (random types, lengths and bodies, and near-valid ones) in place of
//!   the server's flight or of its CertificateVerify.

use alloc::vec;
use alloc::vec::Vec;

use super::kat::{recording, replay};
use super::*;

/// Offsets of the version bytes of every record header in `stream`, and where the server's
/// handshake ends (the client is connected after feeding that many bytes).
fn layout(stream: &[u8]) -> (Vec<usize>, usize) {
    let mut versions = Vec::new();
    let mut at = 0;
    while at + 5 <= stream.len() {
        versions.push(at + 1);
        versions.push(at + 2);
        at += 5 + u16::from_be_bytes([stream[at + 3], stream[at + 4]]) as usize;
    }
    let rec = recording();
    let mut hs_end = 0;
    let mut at = 0;
    let mut roots = RootStore::new();
    roots.add_der(rec.anchor.clone()).unwrap();
    let mut cfg = Config::new(Arc::new(roots));
    cfg.alpn = vec![b"http/1.1".to_vec()];
    let host = core::str::from_utf8(&rec.host).unwrap();
    let mut c = Client::new(Arc::new(cfg), host, rec.now, &mut rng(rec.seed)).unwrap();
    while at + 5 <= stream.len() {
        let end = at + 5 + u16::from_be_bytes([stream[at + 3], stream[at + 4]]) as usize;
        feed(&mut c, &stream[at..end]).unwrap();
        at = end;
        if !c.is_handshaking() {
            hs_end = at;
            break;
        }
    }
    assert!(hs_end > 0);
    (versions, hs_end)
}

#[test]
fn server_stream_mutations() {
    let rec = recording();
    let (versions, hs_end) = layout(&rec.server);
    let mut rng = TestRng(0x5eed_1234_abcd_0001);
    let mut stats = [0usize; 4]; // failed, connected-then-failed, accepted, version-only
    for case in 0..3000 {
        let mut s = rec.server.clone();
        // (position, only a byte value change?) of each mutation, in the original stream.
        let mut touched: Vec<(usize, bool)> = Vec::new();
        for _ in 0..1 + rng.below(3) {
            let len = s.len() as u64;
            // Half the mutations land in the handshake, where the interesting checks are.
            let pos = if rng.below(2) == 0 {
                rng.below(hs_end.min(s.len()) as u64) as usize
            } else {
                rng.below(len) as usize
            };
            match rng.below(6) {
                0 | 1 => {
                    s[pos] ^= 1 << rng.below(8);
                    touched.push((pos, true));
                }
                2 => {
                    let v = rng.next() as u8;
                    if s[pos] != v {
                        s[pos] = v;
                        touched.push((pos, true));
                    }
                }
                3 => {
                    s.insert(pos, rng.next() as u8);
                    touched.push((pos, false));
                }
                4 => {
                    s.remove(pos);
                    touched.push((pos, false));
                }
                _ => {
                    s.truncate(pos);
                    touched.push((pos, false));
                }
            }
            if s.is_empty() {
                break;
            }
        }
        let chunk = 1 + rng.below(3000) as usize;
        let (c, _sent, data, r) = replay(&rec, &s, chunk);
        let (hs_buf, out) = c.buffered();
        assert!(hs_buf <= 64 * 1024 + 4 && out <= 256 * 1024, "case {case}");
        let harmless = touched
            .iter()
            .all(|&(p, value)| value && versions.contains(&p));
        let in_handshake = touched.iter().any(|&(p, _)| p < hs_end);
        if !c.is_handshaking() && in_handshake {
            assert!(
                harmless,
                "case {case}: connected after a mutation in the handshake {touched:?}"
            );
        }
        match r {
            Ok(()) => {
                assert!(
                    harmless,
                    "case {case}: accepted a mutated stream {touched:?}"
                );
                assert_eq!(data, rec.response, "case {case}");
                stats[2 + harmless as usize] += 1;
            }
            Err(_) => {
                assert!(
                    rec.response.starts_with(&data),
                    "case {case}: data not a prefix"
                );
                stats[!c.is_handshaking() as usize] += 1;
            }
        }
    }
    std::eprintln!(
        "server stream mutations: {} refused in the handshake, {} refused later, {} accepted (header versions only)",
        stats[0],
        stats[1],
        stats[3]
    );
}

/// Random handshake messages, properly encrypted under the server handshake key.
#[test]
fn random_messages_under_handshake_keys() {
    let pki = pki(HOST, 1);
    let mut rng = TestRng(77);
    let types = [0u8, 1, 2, 4, 5, 8, 11, 13, 15, 20, 24, 254, 99];
    for case in 0..2000 {
        let mut c = client(config(&pki), 9);
        let mut s = Srv::new(&pki, CipherSuite::ALL[case % 3]);
        let hello = s.read_client_hello(&take(&mut c));
        let sh = s.default_sh(&hello);
        s.send_server_hello(hello, &sh);
        let mut flight = s.good_flight();
        let n = 1 + rng.below(4) as usize;
        let mode = rng.below(3);
        let mut msgs = Vec::new();
        for _ in 0..n {
            let t = types[rng.below(types.len() as u64) as usize];
            let len = match rng.below(4) {
                0 => 0,
                1 => rng.below(8) as usize,
                2 => rng.below(300) as usize,
                _ => 32 + rng.below(4) as usize,
            };
            let mut body: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
            // Sometimes plausible framing: a leading zero length byte, a 2-byte vector...
            if rng.below(3) == 0 && !body.is_empty() {
                body[0] = 0;
            }
            msgs.push(M::Raw(t, body));
        }
        match mode {
            // Instead of the whole flight.
            0 => flight = msgs,
            // Instead of the CertificateVerify (the Finished stays valid).
            1 => {
                flight.splice(2..3, msgs);
            }
            // Between Certificate and CertificateVerify.
            _ => {
                flight.splice(2..2, msgs);
            }
        }
        s.send_flight(&flight);
        let r = feed_chunked(&mut c, &s.take(), 1 + rng.below(100) as usize);
        assert!(c.is_handshaking(), "case {case}: connected");
        assert!(r.is_err() || mode == 0, "case {case}: no error");
        let (hs_buf, _) = c.buffered();
        assert!(hs_buf <= 64 * 1024 + 4);
    }
}

/// Random bytes as the server's whole answer, and random plaintext records.
#[test]
fn random_server_bytes() {
    let pki = pki(HOST, 1);
    let mut rng = TestRng(4242);
    for case in 0..3000 {
        let mut c = client(config(&pki), 9);
        take(&mut c);
        let len = rng.below(400) as usize;
        let mut b: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
        if !b.is_empty() && rng.below(2) == 0 {
            // A plausible record header.
            b[0] = [20u8, 21, 22, 23][rng.below(4) as usize];
            if b.len() >= 5 {
                b[1] = 3;
                b[2] = 3;
                let l = (b.len() - 5) as u16;
                b[3..5].copy_from_slice(&l.to_be_bytes());
            }
        }
        let _ = feed_chunked(&mut c, &b, 1 + rng.below(50) as usize);
        assert!(c.is_handshaking(), "case {case}");
    }
}
