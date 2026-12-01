//! Known answers.
//!
//! * RFC 8448 section 3 ("Simple 1-RTT Handshake"): the X25519 exchange and every value of the
//!   key schedule that does not need the transcript bytes (early, handshake and master
//!   secrets, the `derived` salts, the record keys and IVs of the traffic secrets, the
//!   server's finished key). The transcript-dependent links (handshake traffic secrets from
//!   the handshake secret) need the RFC's message bytes, which are not in this repository:
//!   the OpenSSL session below covers them end to end.
//! * A recorded session with `openssl s_server` (`tests/data/kat/openssl_session.bin`, made
//!   by `tests/interop.rs::record_openssl_session`): this client, with fixed randomness and
//!   time, must produce byte for byte the records it sent then, and accept the server's.

use alloc::vec::Vec;

use super::*;
use crate::suite::{HashAlg, empty_hash, expand_label};

fn h(s: &str) -> Vec<u8> {
    let s: Vec<u8> = s.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    s.chunks(2)
        .map(|p| u8::from_str_radix(core::str::from_utf8(p).unwrap(), 16).unwrap())
        .collect()
}

fn secret(s: &str) -> Secret {
    Secret::from_slice(&h(s))
}

#[test]
fn rfc8448_simple_1rtt_key_schedule() {
    let alg = HashAlg::Sha256;
    let c_priv: [u8; 32] = h("49af42ba7f7994852d713ef2784bcbcaa7911de26adc5642cb634540e7ea5005")
        .try_into()
        .unwrap();
    let s_priv: [u8; 32] = h("b1580eeadf6dd589b8ef4f2d5652578cc810e9980191ec8d058308cea216a21e")
        .try_into()
        .unwrap();
    let c = SecretKey::from_bytes(&c_priv);
    let s = SecretKey::from_bytes(&s_priv);
    assert_eq!(
        c.public_key().as_bytes()[..],
        h("99381de560e4bd43d23d8e435a7dbafeb3c06e51c13cae4d5413691e529aaf2c")[..]
    );
    assert_eq!(
        s.public_key().as_bytes()[..],
        h("c9828876112095fe66762bdbf7c672e156d6cc253b833df1dd69b1b04e751f0f")[..]
    );
    let ikm = c.agree(&s.public_key(), |k| k.to_vec()).unwrap();
    assert_eq!(
        ikm,
        h("8bd4054fb55b9d63fdfbacf9f04b9f0d35e6d63f537563efd46272900f89492d")
    );
    let zero = [0u8; 32];
    let early = extract(alg, &zero, &zero);
    assert_eq!(
        early.as_bytes(),
        h("33ad0a1c607ec03b09e6cd9893680ce210adf300aa1f2660e1b22e10f170f92a")
    );
    let derived = derive_secret(alg, &early, b"derived", empty_hash(alg).as_bytes());
    assert_eq!(
        derived.as_bytes(),
        h("6f2615a108c702c5678f54fc9dbab69716c076189c48250cebeac3576c3611ba")
    );
    assert_eq!(handshake_salt(alg).as_bytes(), derived.as_bytes());
    let hs = extract(alg, derived.as_bytes(), &ikm);
    assert_eq!(
        hs.as_bytes(),
        h("1dc826e93606aa6fdc0aadc12f741b01046aa6b99f691ed221a9f0ca043fbeac")
    );
    let derived2 = derive_secret(alg, &hs, b"derived", empty_hash(alg).as_bytes());
    assert_eq!(
        derived2.as_bytes(),
        h("43de77e0c77713859a944db9db2590b53190a65b3ee2e4f12dd7a0bb7ce254b4")
    );
    assert_eq!(
        master_secret(alg, &hs).as_bytes(),
        h("18df06843d13a08bf2a449844c5f8a478001bc4d4c627984d5a41da8d0402919")
    );

    // Record keys of the traffic secrets.
    let key_iv = |sec: &str| {
        let s = secret(sec);
        let mut k = [0u8; 16];
        let mut iv = [0u8; 12];
        expand_label(alg, &s, b"key", b"", &mut k);
        expand_label(alg, &s, b"iv", b"", &mut iv);
        (k.to_vec(), iv.to_vec())
    };
    let s_hs = "b67b7d690cc16c4e75e54213cb2d37b4e9c912bcded9105d42befd59d391ad38";
    let c_hs = "b3eddb126e067f35a780b3abf45e2d8f3b1a950738f52e9600746a0e27a55a21";
    assert_eq!(
        key_iv(s_hs),
        (
            h("3fce516009c21727d0f2e4e86ee403bc"),
            h("5d313eb2671276ee13000b30")
        )
    );
    assert_eq!(
        key_iv(c_hs),
        (
            h("dbfaa693d1762c5b666af5d950258d01"),
            h("5bd3c71b836e0b76bb73265f")
        )
    );
    let s_ap = "a11af9f05531f856ad47116b45a950328204b4f44bfb6b3a4b4f1f3fcb631643";
    assert_eq!(
        key_iv(s_ap),
        (
            h("9f02283b6c9c07efc26bb9f2ac92e356"),
            h("cf782b88dd83549aadf1e984")
        )
    );
    // The server's finished key.
    let mut fk = [0u8; 32];
    expand_label(alg, &secret(s_hs), b"finished", b"", &mut fk);
    assert_eq!(
        fk[..],
        h("008d3b66f816ea559f96b537e885c31fc068bf492c652f01f288a1d8cdc19fc8")[..]
    );
}

/// The recorded session: sections of `u32 length || bytes`.
pub struct Recording {
    pub now: u64,
    pub seed: u8,
    pub host: Vec<u8>,
    pub anchor: Vec<u8>,
    pub request: Vec<u8>,
    pub client: Vec<u8>,
    pub server: Vec<u8>,
    pub response: Vec<u8>,
}

pub fn recording() -> Recording {
    parse_recording(include_bytes!("../../tests/data/kat/openssl_session.bin"))
}

pub fn parse_recording(b: &[u8]) -> Recording {
    let mut r = Reader::new(b);
    assert_eq!(r.take(8).unwrap(), b"VTLSREC1");
    let now = u64::from_be_bytes(r.take(8).unwrap().try_into().unwrap());
    let seed = r.u8().unwrap();
    let mut next = || {
        let n = r.u32().unwrap() as usize;
        r.take(n).unwrap().to_vec()
    };
    Recording {
        now,
        seed,
        host: next(),
        anchor: next(),
        request: next(),
        client: next(),
        server: next(),
        response: next(),
    }
}

/// Replays the server's bytes into a client made like the recorded one; returns the client,
/// what it sent, the application data and the final result.
pub fn replay(
    rec: &Recording,
    server: &[u8],
    chunk: usize,
) -> (Client, Vec<u8>, Vec<u8>, Result<()>) {
    let mut roots = RootStore::new();
    roots.add_der(rec.anchor.clone()).unwrap();
    let mut cfg = Config::new(Arc::new(roots));
    cfg.alpn = vec![b"http/1.1".to_vec()];
    let host = core::str::from_utf8(&rec.host).unwrap();
    let mut c = Client::new(Arc::new(cfg), host, rec.now, &mut rng(rec.seed)).unwrap();
    let mut sent = take(&mut c);
    let mut data = Vec::new();
    let mut wrote = false;
    let mut r = Ok(());
    for piece in server.chunks(chunk.max(1)) {
        r = feed_chunked(&mut c, piece, usize::MAX);
        if r.is_err() {
            break;
        }
        if !c.is_handshaking() && !wrote {
            wrote = true;
            c.write(&rec.request).unwrap();
        }
        sent.extend_from_slice(&take(&mut c));
        match read_all(&mut c) {
            Ok(d) => data.extend_from_slice(&d),
            Err(e) => {
                r = Err(e);
                break;
            }
        }
    }
    sent.extend_from_slice(&take(&mut c));
    if r.is_ok() {
        r = c.input_eof();
    }
    (c, sent, data, r)
}

#[test]
fn openssl_session_replays_byte_for_byte() {
    let rec = recording();
    for chunk in [usize::MAX, 1, 7, 1000] {
        let (c, sent, data, r) = replay(&rec, &rec.server, chunk);
        assert_eq!(r, Ok(()), "chunk {chunk}");
        assert!(c.peer_closed());
        assert_eq!(data, rec.response);
        // Everything we sent is what the real client sent: the same ClientHello, CCS,
        // Finished (so the same transcript and keys) and request; then our close_notify is
        // not in the recording (sent after it ended).
        assert!(sent.starts_with(&rec.client), "chunk {chunk}");
    }
    assert!(rec.response.starts_with(b"HTTP/1.0 200 ok"));
}
