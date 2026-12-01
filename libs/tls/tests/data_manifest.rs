//! The test data fetched from outside (the RFC 8448 text, the x509-limbo subset and its
//! licence) cannot change silently: `tests/data/SHA256SUMS` lists the SHA-256 of each,
//! computed here with vibe-crypto's SHA-256.

use std::path::Path;

use vibe_crypto::hash::{Hash, Sha256};

#[test]
fn fetched_data_matches_the_manifest() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
    let manifest = std::fs::read_to_string(root.join("SHA256SUMS")).unwrap();
    let mut n = 0;
    for line in manifest.lines() {
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        let (sum, path) = line.split_once("  ").expect("`<sha256>  <path>`");
        let data = std::fs::read(root.join(path)).unwrap_or_else(|e| panic!("{path}: {e}"));
        let got: String = Sha256::digest(&data)
            .iter()
            .map(|x| format!("{x:02x}"))
            .collect();
        assert_eq!(got, sum, "{path} changed");
        n += 1;
    }
    assert_eq!(n, 3, "rfc8448.txt, limbo/limbo-subset.json, limbo/LICENSE");
}
