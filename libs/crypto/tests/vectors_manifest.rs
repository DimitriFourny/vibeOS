//! The vector files fetched from outside (Wycheproof, the EdDSA speccheck cases, NIST CAVP,
//! the RFC extracts) cannot change silently: `tests/vectors/SHA256SUMS` lists the SHA-256 of
//! each, computed here with this crate's own SHA-256, and every file of those directories must
//! be listed. Updating a vector file means updating the manifest and its README entry together.

use std::collections::BTreeSet;
use std::path::Path;

use vibe_crypto::hash::{Hash, Sha256};

const DIRS: [&str; 5] = ["wycheproof", "speccheck", "nist", "rfc", "standard"];

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[test]
fn fetched_vectors_match_the_manifest() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/vectors");
    let manifest = std::fs::read_to_string(root.join("SHA256SUMS")).unwrap();
    let mut listed = BTreeSet::new();
    for line in manifest.lines() {
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        let (sum, path) = line.split_once("  ").expect("`<sha256>  <path>`");
        let data = std::fs::read(root.join(path)).unwrap_or_else(|e| panic!("{path}: {e}"));
        assert_eq!(hex(&Sha256::digest(&data)), sum, "{path} changed");
        assert!(listed.insert(path.to_string()), "{path} listed twice");
    }
    let mut present = BTreeSet::new();
    for d in DIRS {
        for e in std::fs::read_dir(root.join(d)).unwrap() {
            let name = e.unwrap().file_name().into_string().unwrap();
            present.insert(format!("{d}/{name}"));
        }
    }
    assert_eq!(present, listed, "files and manifest differ");
    assert_eq!(listed.len(), 71);
}
