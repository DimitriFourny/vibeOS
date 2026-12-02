//! The output record buffer is never reallocated between copying a record's plaintext in and
//! sealing it in place (a reallocation would leave the plaintext in a freed heap block).

use alloc::vec::Vec;

use crate::record::{APPLICATION_DATA, HANDSHAKE, RecordOut};
use crate::suite::{CipherSuite, Opener, Sealer, Secret};

const SUITES: [CipherSuite; 3] = [
    CipherSuite::ChaCha20Poly1305Sha256,
    CipherSuite::Aes128GcmSha256,
    CipherSuite::Aes256GcmSha384,
];

/// One record of `n` plaintext bytes into an output buffer that already holds `before` bytes
/// and whose capacity is exactly `cap`.
fn push_into(suite: CipherSuite, before: usize, cap: usize, n: usize) -> RecordOut {
    let secret = Secret::from_slice(&[0x42; 32]);
    let mut o = RecordOut::new();
    o.key = Some(Sealer::new(suite, &secret));
    let mut out = Vec::with_capacity(cap);
    out.resize(before, 0xee);
    assert_eq!(out.capacity(), cap);
    o.out = out;
    let data: Vec<u8> = (0..n).map(|i| i as u8).collect();
    o.push(APPLICATION_DATA, &data).unwrap();
    // The record is still what it was: it opens to the same plaintext and type.
    let mut rec = o.out[before..].to_vec();
    let mut opener = Opener::new(suite, &secret);
    let (aad, rest) = rec.split_at_mut(5);
    let (body, tag) = rest.split_at_mut(n + 1);
    opener.open(aad, body, (&*tag).try_into().unwrap()).unwrap();
    assert_eq!(&body[..n], &data[..]);
    assert_eq!(body[n], APPLICATION_DATA);
    o
}

#[test]
fn no_reallocation_between_plaintext_and_sealing() {
    for suite in SUITES {
        for n in [1usize, 15, 16, 100, 1000, 16384] {
            for before in [0usize, 3, 37] {
                // Capacities around every boundary: exactly the header and plaintext (the
                // inner content type would not fit), plus or minus one, the whole record,
                // and far too small.
                let header_and_plain = before + 5 + n;
                let record = header_and_plain + 1 + 16;
                for cap in [
                    before,
                    header_and_plain - 1,
                    header_and_plain,
                    header_and_plain + 1,
                    header_and_plain + 16,
                    record - 1,
                    record,
                    record + 100,
                ] {
                    if cap < before {
                        continue;
                    }
                    let o = push_into(suite, before, cap, n);
                    assert!(
                        !o.moved_before_seal,
                        "{suite:?}: {n} bytes after {before}, capacity {cap}: the buffer was \
                         reallocated between the plaintext copy and the sealing"
                    );
                    assert!(
                        !o.moved_after_copy,
                        "{suite:?}: {n} bytes after {before}, capacity {cap}: the buffer moved \
                         with the plaintext in it"
                    );
                }
            }
        }
    }
}

#[test]
fn unprotected_records_are_unchanged() {
    let mut o = RecordOut::new();
    o.push(HANDSHAKE, &[1, 2, 3]).unwrap();
    assert_eq!(o.out, [HANDSHAKE, 0x03, 0x01, 0, 3, 1, 2, 3]);
    assert!(!o.moved_after_copy && !o.moved_before_seal);
}
