//! # vibe-crypto — the vibeOS cryptography library
//!
//! A pure library (`no_std`, no `alloc`, no globals, no syscalls, no floating point) linked
//! into userspace programs and, for the CSPRNG, into the kernel. Original code, but every
//! algorithm follows a construction used by audited libraries; each module names its
//! reference and writes down the bounds and invariants it relies on.
//!
//! | module | what | reference construction |
//! |---|---|---|
//! | [`hash`] | SHA-256, SHA-384, SHA-512, streaming | FIPS 180-4 |
//! | [`hash::sha1`] | SHA-1, streaming (legacy: WPA2, PBKDF2-SHA1; never signatures) | FIPS 180-4 |
//! | [`mac::hmac`] | HMAC over any hash | RFC 2104 |
//! | [`kdf::hkdf`] | HKDF extract/expand (multi-part info for TLS labels) | RFC 5869 |
//! | [`kdf::pbkdf2`] | PBKDF2 over any hash (SHA-1, SHA-256) | RFC 8018 |
//! | [`cipher::chacha20`] | ChaCha20, IETF (32-bit counter) and original (64-bit counter) layouts | RFC 8439, Bernstein |
//! | [`mac::poly1305`] | Poly1305 | RFC 8439; radix 2^44 "donna-64" limbs |
//! | [`aead::chacha20poly1305`] | ChaCha20-Poly1305 AEAD | RFC 8439 section 2.8 |
//! | [`cipher::aes`] | AES-128/256 encryption and decryption, bitsliced, constant time | FIPS 197; BearSSL `aes_ct64`/`aes_ct64_dec` (Boyar–Peralta S-box) |
//! | [`cipher::aes_kw`] | AES Key Wrap / Unwrap, AES-128 and AES-256 | RFC 3394 |
//! | [`mac::cmac`] | AES-128-CMAC | RFC 4493 |
//! | [`wpa`] | WPA2/RSNA key derivation: PMK from pass-phrase, PRF/KDF PTK, EAPOL-Key MIC, GTK unwrap | IEEE 802.11-2020 12.7 |
//! | [`aead::aes_gcm`] | AES-128-GCM, AES-256-GCM (96-bit nonces); GHASH without tables | SP 800-38D; BearSSL `ghash_ctmul64` |
//! | [`x25519`] | X25519 key exchange, all-zero output rejected | RFC 7748 Montgomery ladder |
//! | [`ed25519`] | Ed25519 keys, signing, strict verification | RFC 8032; HWCD extended coordinates |
//! | [`ecdsa`] | ECDSA **verification** over P-256 and P-384 (variable time, public data) | FIPS 186-5 6.4.2; Renes–Costello–Batina 2016 complete formulas |
//! | [`rsa`] | RSA **verification**: PKCS#1 v1.5 (expected encoding compared) and PSS (variable time, public data) | RFC 8017 8.1.2, 8.2.2, 9.1.2, 9.2 |
//! | `bigint` (private) | fixed-size Montgomery arithmetic for public values (RSA up to 8192 bits, P-256/P-384 fields) | CIOS (Koç–Acar–Kaliski 1996); BearSSL i31/i62 structure |
//! | [`curve25519`] | field (radix 2^51), scalars mod L (Montgomery, radix 2^52), Edwards points | donna-c64 / ref10 / dalek representations |
//! | [`rand`] | `Csprng`: ChaCha20 fast-key-erasure generator, fed entropy | Bernstein 2017, arc4random |
//! | [`ct`] | constant-time equality, select, swap | `subtle` / BearSSL masking + barrier |
//! | [`zeroize`] | volatile erasure on drop; stack scrubbing after secret computations | `zeroize` crate, libsodium `sodium_stackzero` |
//!
//! ## Rules this crate keeps
//! * **Constant time on secrets.** No branch, table index, early exit, division or
//!   variable-latency instruction depends on secret data. Secret bits become masks
//!   ([`ct::Choice`]) behind an optimization barrier. Functions that are variable time on
//!   purpose (signature verification on public data) say `vartime` in their name.
//!
//!   The generated aarch64 code of the secret paths (swap, table select, equality, field and
//!   scalar arithmetic and reductions, the X25519 ladder, the fixed-window multiplication,
//!   Poly1305, ChaCha20, the bitsliced AES and its key schedule, GHASH) was inspected in both profiles userspace ships:
//!   * **release** (opt-level 3): branches only on lengths and loop counters. (This inspection
//!     caught LLVM turning an un-barriered borrow mask in the scalar reduction into a branch;
//!     every secret mask now goes through [`ct::Choice`].)
//!   * **dev** (opt-level 1 with overflow checks, what `cargo xtask run`/`test` build without
//!     `--release`): besides loop counters, iterator indices, lengths and null checks, the only
//!     conditional branches are the overflow checks of the limb arithmetic, which jump to a
//!     panic. Their condition depends on secret values, but the bounds written in
//!     `curve25519::field`, `curve25519::scalar` and `mac::poly1305` prove they are never
//!     taken (the differential tests run with them enabled), so the executed instruction
//!     stream does not depend on secrets.
//!
//!   Re-check after a compiler upgrade (then classify every `b.cond`/`cbz`/`tbz` of the secret
//!   functions in the emitted `.s`):
//!   ```text
//!   cargo rustc -p vibe-crypto --release --target aarch64-unknown-none -- --emit asm
//!   cargo rustc -p vibe-crypto --target aarch64-unknown-none -- --emit asm
//!   ```
//! * **Misuse-resistant types.** Keys, nonces and tags are fixed-size arrays. Secret types
//!   (`x25519::SecretKey`, `ed25519::SigningKey`, `Scalar`, AEAD and MAC states, the CSPRNG)
//!   are not `Copy`, print as `..`, and erase themselves when dropped; the curve operations
//!   scrub their dead stack. Exactly what is and is not erased: [`zeroize`]. MAC tags compare
//!   in constant time with `==` ([`mac::Tag`]); [`aead::SealingKey`]/[`aead::OpeningKey`] own
//!   the nonce sequence; the unchecked X25519 function says so in its name. AEAD decryption
//!   releases no plaintext when the tag is wrong.
//! * **Errors are values** ([`Error`]), deliberately uninformative about *why* a MAC or
//!   signature failed.
//!
//! ## Not here
//! X.509 and TLS 1.3 live in `vibe-tls` on top of this crate. P-256/P-384 ECDHE (a
//! constant-time scalar multiplication) is not planned: the [`ecdsa`] arithmetic is
//! verify-only and variable time.
//!
//! ## Testing
//! `cargo test -p vibe-crypto` runs the official vectors (RFCs, NIST CAVP, Wycheproof, the
//! "Taming the many EdDSAs" cases), differential tests against a big-integer reference and
//! structural tests. Heavier runs are `#[ignore]`d: `cargo test -p vibe-crypto --release --
//! --ignored`. `user/tests` repeats known answers on the target (aarch64, HVF and TCG).

#![no_std]

pub mod aead;
#[cfg(not(any(test, feature = "testing")))]
pub(crate) mod bigint;
/// Exposed only to the test builds (differential tests of the Montgomery arithmetic).
#[cfg(any(test, feature = "testing"))]
#[doc(hidden)]
pub mod bigint;
pub mod cipher;
pub mod ct;
pub mod curve25519;
pub mod ecdsa;
pub mod ed25519;
pub mod error;
pub mod hash;
pub mod kdf;
pub mod mac;
pub mod rand;
pub mod rsa;
#[cfg(any(test, feature = "testing"))]
#[doc(hidden)]
pub mod testing;
pub mod wpa;
pub mod x25519;
pub mod zeroize;

pub use error::{Error, Result};
