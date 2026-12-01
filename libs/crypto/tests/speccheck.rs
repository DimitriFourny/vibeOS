//! The twelve Ed25519 edge cases of "Taming the many EdDSAs" (Chalkias, Garillot,
//! Nikolaenko, SSR 2020), from `novifinancial/ed25519-speccheck` `cases.json`.
//!
//! | # | case | ours |
//! |---|------|------|
//! | 0 | small A, small R, S = 0 | reject (small-order A) |
//! | 1 | small A, mixed R | reject (small-order A) |
//! | 2 | mixed A, small R | reject (small-order R) |
//! | 3 | mixed A and R, valid cofactored and cofactorless | **accept** |
//! | 4 | mixed A and R, valid cofactored only | reject (cofactorless) |
//! | 5 | mixed A, valid only with a pre-reduced cofactored check | reject |
//! | 6 | S > L | reject (non-canonical S) |
//! | 7 | S >> L | reject (non-canonical S) |
//! | 8 | non-canonical R (reduced for hashing) | reject |
//! | 9 | non-canonical R (not reduced for hashing) | reject |
//! | 10 | non-canonical A (reduced for hashing) | reject |
//! | 11 | non-canonical A (not reduced for hashing) | reject |
//!
//! That is the libsodium / ed25519-dalek `verify_strict` row of the paper's table.

mod common;

use common::{Json, hex, read};
use vibe_crypto::ed25519::{Signature, VerifyingKey};

fn verdict(pk: &[u8], msg: &[u8], sig: &[u8]) -> bool {
    let Ok(pk) = <[u8; 32]>::try_from(pk) else {
        return false;
    };
    let Ok(sig) = <[u8; 64]>::try_from(sig) else {
        return false;
    };
    match VerifyingKey::from_bytes(&pk) {
        Ok(k) => k.verify_vartime(msg, &Signature(sig)).is_ok(),
        Err(_) => false,
    }
}

#[test]
fn taming_the_many_eddsas() {
    let cases = Json::parse(&read("speccheck/cases.json"));
    let cases = cases.arr();
    assert_eq!(cases.len(), 12);
    let got: Vec<bool> = cases
        .iter()
        .map(|c| {
            verdict(
                &hex(c.at("pub_key").str()),
                &hex(c.at("message").str()),
                &hex(c.at("signature").str()),
            )
        })
        .collect();
    let want: Vec<bool> = (0..12).map(|i| i == 3).collect();
    assert_eq!(got, want);
}

/// Cases 0, 1, 10 and 11 fail at key parsing; 2 and 3 have mixed-order keys that parse.
#[test]
fn speccheck_key_parsing() {
    let cases = Json::parse(&read("speccheck/cases.json"));
    let parses: Vec<bool> = cases
        .arr()
        .iter()
        .map(|c| {
            let pk: [u8; 32] = hex(c.at("pub_key").str()).try_into().unwrap();
            VerifyingKey::from_bytes(&pk).is_ok()
        })
        .collect();
    for (i, p) in parses.iter().enumerate() {
        assert_eq!(*p, ![0, 1, 10, 11].contains(&i), "case {i}");
    }
}
