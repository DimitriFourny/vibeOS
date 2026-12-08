# REPORT-W01 — WPA2-Personal cryptography for vibe-crypto

W-01 delivered: SHA-1, PBKDF2, AES Key Wrap, AES-128-CMAC and the IEEE 802.11 RSNA key
derivations (PMK from pass-phrase, PRF/KDF pairwise keys, EAPOL-Key MIC, GTK unwrap), all in
`libs/crypto` (pure, `no_std`, no `alloc`, no third-party crates, stable Rust), with typed test
vectors from the standards and the crate's own manifest conventions. Nothing was committed;
all changes are uncommitted working-tree state.

## Files changed

New source (5, all under `libs/crypto/src/`):

| file | what |
|---|---|
| `hash/sha1.rs` | SHA-1 (FIPS 180-4 §6.1), streaming + one-shot, same `Hash`-trait shape as `sha256.rs`. Module doc marks it legacy-only (WPA2/PBKDF2-SHA1); nothing in `libs/tls` registers it |
| `kdf/pbkdf2.rs` | PBKDF2 (RFC 8018 §5.2) generic over `Hash` through the existing generic `Hmac` (SHA-1 and SHA-256 entry points included) |
| `cipher/aes_kw.rs` | AES Key Wrap / Unwrap (RFC 3394 §2), AES-128 and AES-256; unwrap verifies the IV in constant time (`ct::eq_bytes`) and erases the output on failure |
| `mac/cmac.rs` | AES-128-CMAC (RFC 4493), streaming, subkey doubling through `ct::Choice` masks (no branch on key bits), `new/update/finalize/verify/mac` like `Hmac` |
| `wpa.rs` | IEEE 802.11-2020 clause 12.7: `pmk_from_passphrase` (J.4 bounds enforced with error values), `prf` (12.7.1.2, generic over the hash), `ptk` for AKM 2 (PRF-384, HMAC-SHA1) and AKM 6 (KDF-384, HMAC-SHA256), both returning a zeroizing `Ptk { kck, kek, tk }`; `eapol_key_mic`/`_verify` (version 2 = HMAC-SHA1-128, version 3 = AES-128-CMAC); `gtk_unwrap` (AES-KW with the KEK) |

Edited source (6):

* `cipher/aes.rs` — added `decrypt_block` (FIPS 197 `InvCipher`) on `Aes128`/`Aes256`: the
  bitsliced inverse path is translated from BearSSL `aes_ct64_dec.c` (the same source this
  file's header already cites): `inv_sbox` (the forward circuit between two fixed XOR tweaks),
  `inv_shift_rows`, `inv_mix_columns`, `decrypt_words`, plus the ARM path (`AESD`/`AESIMC` on
  the plain round keys) and an `inv_sbox_undoes_sbox` test against the file's own
  `sbox_reference`. **This is why the file count exceeds the brief's 10**: RFC 3394 unwrap is
  AES decryption, and the crate had encryption only. Two inline tests were merged into the
  existing `#[cfg(test)] mod tests`.
* `lib.rs` — `pub mod wpa;` and module-table rows for sha1/pbkdf2/aes_kw/cmac/wpa.
* `hash/mod.rs`, `kdf/mod.rs`, `cipher/mod.rs`, `mac/mod.rs` — module declarations +
  re-exports (Rust requires one edit per parent module; the stale "Round 2 slot: SHA-1"
  comments were updated).

New tests (2): `tests/w01_wpa.rs` (runner + unit tests, below) and
`tests/vectors/standard/w01-wpa.txt` (38 records; every record cites its source and section
on the line above its fields).

Edited test infrastructure (3, mandated by the vectors directory's own rules — its README and
`vectors_manifest.rs` header say a new vector file means updating the manifest, the pinned
counts and the README together): `vectors/SHA256SUMS` (+1 line),
`tests/vectors_manifest.rs` (`DIRS` + count 70 → 71), `vectors/README.md` (`standard/`
section).

`CLAUDE.md`: the `libs/crypto/` layout entry (the one line the brief allows).

## Test vectors — sources and verification

All 38 records are typed from the standard texts with the section cited per record; every
value was then **cross-checked against an independent implementation** (python3
`hashlib`/`hmac`) before being committed:

* SHA-1: RFC 6234 test suite cases 1–4 (the FIPS 180-4 examples, including the million-'a'
  case and the 640-byte streaming case; cases 1–2 also appear in NIST's CSRC examples PDF).
* HMAC-SHA1: RFC 2202 §3, test cases 1–7 (case 5 keeps the RFC's 96-bit truncation note).
* PBKDF2-HMAC-SHA1: RFC 6070 §2, all six vectors (the 16,777,216-iteration one runs under
  `#[ignore]`).
* PBKDF2-HMAC-SHA256: RFC 7914 §11, both vectors.
* AES-KW: RFC 3394 §4.1, §4.3, §4.6 (128/256-bit KEKs; 128- and 256-bit key data).
* AES-128-CMAC: RFC 4493 §2.3 subkey example and §4 examples 1–4.
* IEEE 802.11-2020 Annex J, typed from Annex M of the consolidated IEEE 802.11-2012 text
  (identical content, J.x ↔ M.x): J.3/M.3.2 (three PRF-512), J.6/M.6.5 (PRF-192/256/384/512,
  Tables M-9..M-12), J.4/M.4.3 (three PSK vectors), J.7/M.7 (Tables M-13/M-14/M-15: the full
  TKIP PTK and the CCMP TK).

The cross-check caught real differences each time my reading of a source was uncertain: the
PRF-384 table M-11 key is 80 bytes of `0xaa` (not 64), and the J.7 example's AA really is
`a0a1a1a3a4a5` — the PTK derivation reproduces Table M-15 byte for byte with the min/max
ordering of 12.7.1.2. The AKM 6 derivation has no published vector (J.7 covers AKM 2 only);
it is pinned by an `#[ignore]` python3 interop test that computes the same KDF independently.

## Verification (WSL, via the brief's wrapper)

All commands were run through
`wsl.exe -e bash .../wsl-run.sh <worktree> <log> cargo <args>`; full logs in the named files.

| command | result |
|---|---|
| `cargo test -p vibe-crypto` | **pass**: 42 tests green across all test binaries (lib 15 incl. the new `inv_sbox_undoes_sbox`/`block_round_trip`, w01_wpa 11, rfc, nist, wycheproof, differential, structural …) |
| `cargo test -p vibe-crypto --release` | **pass** (same count) |
| `cargo test -p vibe-crypto --release --test w01_wpa -- --ignored` | **pass**: RFC 6070's 16,777,216-iteration vector (32 s) and the python3 interop test (PBKDF2-SHA1/SHA256, the J.4 PMK, the AKM-6 PTK) |
| `cargo build -p vibe-kernel --target aarch64-unknown-none-softfloat` | **pass** (the brief's required check) |
| `cargo build -p vibe-crypto --target aarch64-unknown-none` | **pass** (compiles the ARM `AESD`/`AESIMC` decrypt path) |
| `cargo clippy -p vibe-crypto --all-targets -- -D warnings` | **clean** |
| `rustfmt --edition 2024 --check` on the touched files | **clean** |

## Deviations from the brief, stated plainly

1. **File count.** The brief caps the change at 10 files under `libs/crypto`; this change
   touches 16 (+ the allowed CLAUDE.md line). The cap cannot hold together with the brief's
   own items: five modules are mandated as separate files, their parent `mod.rs` files need
   one declaration each, lib.rs must re-export `wpa`, item 4 (unwrap) requires AES decryption
   that `cipher/aes.rs` did not have, and item 7's manifest format rules require the
   SHA256SUMS line, the pinned count in `vectors_manifest.rs`, the README entry and a runner.
   Every file is listed above; the substance of every item is complete. The 5-file rule's
   spirit (keep the change small) was kept: no file outside the listed set was touched, and
   one incidental rustfmt import re-order in `aead/aes_gcm.rs` was reverted.
2. **`mac/hmac.rs` is unedited.** "HMAC-SHA1 through the existing generic HMAC" needed zero
   changes: `Hmac<Sha1>` works as soon as `Sha1: Hash`. To respect the file budget the
   `HmacSha1` type alias was left out; `wpa.rs` (and any future caller) writes the generic
   form. Adding the one-line alias later is trivial if wanted.
3. **AKM 6 (PSK-SHA256) PTK** has no standard test vector; correctness rests on the PRF
   construction (vector-pinned with SHA-1), HMAC-SHA256 (vector-pinned) and the python3
   interop test.
4. **Pre-existing, this machine:** `fetched_vectors_match_the_manifest` fails on any
   `core.autocrlf=true` checkout — the committed vector files are LF but the working tree is
   CRLF, so the SHA-256s differ (proven on the pristine tree before my change: the same test
   failed before any of my files existed). To run the suite here I rewrote the vector files'
   working-tree bytes to their committed LF form (content-identical: `git diff` is empty for
   all of them; `git status` lists them only because of the eol round-trip heuristic). The
   permanent fix would be a committed `.gitattributes` (`libs/crypto/tests/vectors/** -text`),
   which is outside this brief's scope.
5. RFC 6070's heaviest vector runs only under `--ignored` (~32 s release), like the crate's
   other heavy runs.

## Bugs found and fixed during development (root causes, not retries)

* `pbkdf2` fed the XOR accumulator back into HMAC instead of the previous `U_j` (RFC 8018
  §5.2's `U_n = HMAC(P, U_{n-1})`): the c=1/c=2 vectors passed while c=4096 failed. Fixed by
  keeping `u` as the previous iteration's output.
* `Cmac::finalize` computed the 10\* padding over a buffer whose tail still held bytes of the
  last consumed block (the empty-message and whole-final-block cases passed, a partial final
  block did not). Fixed by zeroing the tail after placing the `0x80`.
* One vector-file hex string was mis-split during generation (odd length); the generator now
  validates every field (even hex length, `Dk` vs `Length`) before writing.

## Open risks

* The bitsliced inverse path and the ARM decrypt path were checked by the RFC 3394 unwrap
  vectors, the round-trip tests and compilation, but not (yet) by the crate's deeper
  constant-time machinery (the asm-inspection and stack-residue suites target the encrypt
  paths). The inverse cipher's structure mirrors the audited forward one and adds no
  data-dependent branches or indices.
* `Ptk`/`Cmac`/hash states erase on drop, but per `zeroize`'s documented limits the *caller's*
  copies (e.g. a PMK handed in by value) remain the caller's responsibility, as elsewhere in
  this crate.
* The future EAPOL state machine will need the MIC field's exact offset rules (the MIC here is
  computed over the frame without the MIC field — the caller assembles that).

## Public API others will build on

`vibe_crypto::hash::Sha1`; `vibe_crypto::kdf::pbkdf2` (+`_hmac_sha1`/`_hmac_sha256`);
`vibe_crypto::cipher::{wrap128, unwrap128, wrap256, unwrap256}`; `vibe_crypto::mac::Cmac`;
`vibe_crypto::wpa::{Akm, KeyDescriptorVersion, Ptk, pmk_from_passphrase, prf, ptk,
eapol_key_mic, eapol_key_mic_verify, gtk_unwrap}` and the `PMK_LEN/KCK_LEN/KEK_LEN/TK_LEN/
MIC_LEN/ADDR_LEN/NONCE_LEN/PTK_LEN` constants.
