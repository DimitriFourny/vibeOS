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

// A distinct type keeps the existing vector runners identical for both backends and
// avoids global configuration races when the test runner executes tests in parallel.
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[derive(Clone)]
struct ArmSha256(Sha256);

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
impl Hash for ArmSha256 {
    type Output = [u8; 32];
    type Block = [u8; 64];
    const OUTPUT_LEN: usize = 32;
    const BLOCK_LEN: usize = 64;

    fn new() -> Self {
        assert!(std::arch::is_aarch64_feature_detected!("sha2"));
        assert!(std::arch::is_aarch64_feature_detected!("neon"));
        // SAFETY: The host OS feature detection above establishes SHA2 and NEON support.
        let features = unsafe { vibe_crypto::hash::sha256::Features::arm_sha2() };
        Self(Sha256::with_features(features))
    }

    fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    fn finalize(self) -> Self::Output {
        self.0.finalize()
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[test]
fn sha256_arm_vectors() {
    if !std::arch::is_aarch64_feature_detected!("sha2")
        || !std::arch::is_aarch64_feature_detected!("neon")
    {
        eprintln!("ARM SHA2 vectors skipped: CPU lacks SHA2 or NEON");
        return;
    }
    check_msgs::<ArmSha256>("SHA256ShortMsg.rsp", 65);
    check_msgs::<ArmSha256>("SHA256LongMsg.rsp", 64);
    monte::<ArmSha256>("SHA256Monte.rsp");

    // Exercise every padding boundary, byte-at-a-time buffering, and cloned states.
    for len in 0..=256 {
        let msg: Vec<u8> = (0..len).map(|i| i as u8).collect();
        let expected = Sha256::digest(&msg);
        let mut arm = ArmSha256::new();
        for byte in &msg {
            arm.update(core::slice::from_ref(byte));
        }
        assert_eq!(arm.clone().finalize(), expected, "clone length {len}");
        assert_eq!(arm.finalize(), expected, "length {len}");
    }
}

#[test]
fn sha256_explicit_software_configuration() {
    let mut hash = Sha256::with_features(vibe_crypto::hash::sha256::Features::default());
    hash.update(b"abc");
    assert_eq!(hash.finalize(), Sha256::digest(b"abc"));
}
