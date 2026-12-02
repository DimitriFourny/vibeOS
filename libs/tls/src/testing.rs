//! Test support (feature `testing`, or this crate's own tests): the record keys' dead-stack
//! residue check, so the target suite (`user/tests`) can run it on the target's own code
//! generation. Nothing here is used by the library itself.

use alloc::vec;
use alloc::vec::Vec;

use crate::error::Result;
use crate::record::{APPLICATION_DATA, RecordOut};
use crate::suite::{CipherSuite, Opener, Sealer, Secret, expand_label};

/// What must not be found in dead stack after the record keys of `secret` were made (and
/// used): the raw traffic key and, for AES-GCM, round-key words of a middle and of the last
/// round as the bitsliced key stores them, and both words of `H`.
pub fn record_key_needles(suite: CipherSuite, secret: &[u8]) -> Vec<Vec<u8>> {
    let s = Secret::from_slice(secret);
    let kl = suite.key_len();
    let mut key = [0u8; 32];
    expand_label(suite.hash(), &s, b"key", b"", &mut key[..kl]);
    let mut out = vec![key[..kl].to_vec()];
    if suite != CipherSuite::ChaCha20Poly1305Sha256 {
        use vibe_crypto::testing::{aes_round_key_words, gcm_h_words};
        let last_round = if kl == 16 { 10 } else { 14 };
        let words = |w: &[u64]| w.iter().flat_map(|x| x.to_ne_bytes()).collect::<Vec<u8>>();
        for round in [5, last_round] {
            let r = aes_round_key_words(&key[..kl], round);
            for pair in r.chunks(2) {
                out.push(words(pair));
            }
        }
        for h in gcm_h_words(&key[..kl]) {
            out.push(h.to_ne_bytes().to_vec());
        }
    }
    out
}

/// Makes the record keys of `secret` (as the handshake does) and drops them.
#[inline(never)]
pub fn make_record_keys(suite: CipherSuite, secret: &[u8]) -> bool {
    let s = Secret::from_slice(secret);
    let k = (Sealer::new(suite, &s), Opener::new(suite, &s));
    core::hint::black_box(&k);
    true
}

/// Makes the record keys of `secret`, seals a record and opens it, then drops them.
#[inline(never)]
pub fn seal_and_open_record(suite: CipherSuite, secret: &[u8]) -> bool {
    let s = Secret::from_slice(secret);
    let (mut seal, mut open) = (Sealer::new(suite, &s), Opener::new(suite, &s));
    let aad = [23, 3, 3, 1, 60];
    let mut buf = [0x55u8; 300];
    let Ok(tag) = seal.seal(&aad, &mut buf) else {
        return false;
    };
    let Ok(tag) = <[u8; 16]>::try_from(tag.as_bytes()) else {
        return false;
    };
    open.open(&aad, &mut buf, &tag).is_ok() && buf == [0x55; 300]
}

/// Appends `data` as application-data records to `out` (any length and capacity: the state
/// a client's output buffer may be in), exactly as `Client::write` does, with the record
/// protection of `secret` starting at record `seq` (`u64::MAX`: sealing fails, the error
/// path). Returns the buffer and the result.
pub fn push_records(
    suite: CipherSuite,
    secret: &[u8],
    seq: u64,
    out: Vec<u8>,
    data: &[u8],
) -> (Vec<u8>, Result<()>) {
    let s = Secret::from_slice(secret);
    let mut o = RecordOut::new();
    o.key = Some(Sealer::new_at(suite, &s, seq));
    o.out = out;
    let r = o.push(APPLICATION_DATA, data);
    (core::mem::take(&mut o.out), r)
}
