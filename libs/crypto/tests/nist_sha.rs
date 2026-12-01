//! NIST CAVP SHAVS byte-oriented vectors (`shabytetestvectors.zip`): ShortMsg, LongMsg and the
//! Monte Carlo test for SHA-256, SHA-384 and SHA-512, every case.

mod common;

use common::{hex, read};
use vibe_crypto::hash::{Hash, Sha256, Sha384, Sha512};

/// `(Len in bits, Msg, MD)` triples from a ShortMsg/LongMsg file.
fn msg_cases(file: &str) -> Vec<(usize, Vec<u8>, Vec<u8>)> {
    let text = read(&format!("nist/{file}"));
    let mut out = Vec::new();
    let mut len = None;
    let mut msg = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("Len = ") {
            len = Some(v.parse::<usize>().unwrap());
        } else if let Some(v) = line.strip_prefix("Msg = ") {
            msg = Some(hex(v));
        } else if let Some(v) = line.strip_prefix("MD = ") {
            let l = len.take().unwrap();
            let mut m = msg.take().unwrap();
            m.truncate(l / 8); // "Len = 0" comes with "Msg = 00"
            out.push((l, m, hex(v)));
        }
    }
    out
}

fn check_msgs<H: Hash>(file: &str, expect: usize) {
    let cases = msg_cases(file);
    assert_eq!(cases.len(), expect, "{file}");
    for (len, msg, md) in &cases {
        assert_eq!(H::digest(msg).as_ref(), &md[..], "{file} Len={len}");
        // Streaming in two uneven parts must agree.
        let mut h = H::new();
        let cut = msg.len() / 3;
        h.update(&msg[..cut]);
        h.update(&msg[cut..]);
        assert_eq!(h.finalize().as_ref(), &md[..], "{file} Len={len} streamed");
    }
}

#[test]
fn sha256_short_and_long() {
    check_msgs::<Sha256>("SHA256ShortMsg.rsp", 65);
    check_msgs::<Sha256>("SHA256LongMsg.rsp", 64);
}

#[test]
fn sha384_short_and_long() {
    check_msgs::<Sha384>("SHA384ShortMsg.rsp", 129);
    check_msgs::<Sha384>("SHA384LongMsg.rsp", 128);
}

#[test]
fn sha512_short_and_long() {
    check_msgs::<Sha512>("SHA512ShortMsg.rsp", 129);
    check_msgs::<Sha512>("SHA512LongMsg.rsp", 128);
}

/// SHAVS section 6.4: from a seed, 100 checkpoints of 1000 chained hashes each, where every
/// message is the concatenation of the three previous digests.
fn monte<H: Hash>(file: &str) {
    let text = read(&format!("nist/{file}"));
    let seed = text
        .lines()
        .find_map(|l| l.trim().strip_prefix("Seed = "))
        .map(hex)
        .unwrap();
    let expected: Vec<Vec<u8>> = text
        .lines()
        .filter_map(|l| l.trim().strip_prefix("MD = "))
        .map(hex)
        .collect();
    assert_eq!(expected.len(), 100, "{file}");
    let mut seed = seed;
    for (j, want) in expected.iter().enumerate() {
        let mut md = [seed.clone(), seed.clone(), seed.clone()];
        for _ in 3..1003 {
            let mut h = H::new();
            h.update(&md[0]);
            h.update(&md[1]);
            h.update(&md[2]);
            let next = h.finalize().as_ref().to_vec();
            md = [md[1].clone(), md[2].clone(), next];
        }
        seed = md[2].clone();
        assert_eq!(&seed, want, "{file} COUNT={j}");
    }
}

#[test]
fn sha256_monte_carlo() {
    monte::<Sha256>("SHA256Monte.rsp");
}

#[test]
fn sha384_monte_carlo() {
    monte::<Sha384>("SHA384Monte.rsp");
}

#[test]
fn sha512_monte_carlo() {
    monte::<Sha512>("SHA512Monte.rsp");
}
