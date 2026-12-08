# Test vectors

Data only; read by the tests in `libs/crypto/tests/`. Nothing here is compiled into a binary.

`SHA256SUMS` lists the SHA-256 of every file fetched from outside (`wycheproof/`, `speccheck/`,
`nist/`, `rfc/`) or typed from the standards (`standard/`); `tests/vectors_manifest.rs` checks
each with this crate's SHA-256 and that no file is missing from it, so the committed vectors
cannot change silently. The per-file case counts of the Wycheproof files are pinned in code too
(`tests/common/mod.rs`, `WYCHEPROOF_COUNTS`), as are the NIST CAVP counts (`tests/nist_cavp.rs`).
Adding or updating a vector file means updating the manifest, the pinned counts and this README
together.

## `wycheproof/` — Project Wycheproof

* Source: <https://github.com/C2SP/wycheproof>, directory `testvectors_v1/`, commit
  `c0cfeee0654850a5f407628a00381e6e685227cd` (fetched 2026-12-01), files unmodified.
* Licence: Apache License 2.0, `wycheproof/LICENSE` (copied from the repository root).
* Files: `x25519_test.json`, `ed25519_test.json`, `chacha20_poly1305_test.json`,
  `chacha20_counter_test.json`, `hmac_sha{256,384,512}_test.json`,
  `hkdf_sha{256,384,512}_test.json`.
* Added for TLS (same commit, fetched 2026-12-01, unmodified): `aes_gcm_test.json`
  (`tests/aes_gcm.rs`: the 96-bit-IV, 128-bit-tag, AES-128/256 groups; the other groups are
  counted as skipped), `ecdsa_secp256r1_sha256_test.json`, `ecdsa_secp384r1_sha384_test.json`
  (DER signatures), `rsa_signature_{2048,3072,4096}_sha{256,384,512}_test.json`,
  `rsa_pss_2048_sha256_mgf1_32_test.json`, `rsa_pss_2048_sha384_mgf1_48_test.json`,
  `rsa_pss_3072_sha256_mgf1_32_test.json`, `rsa_pss_4096_sha384_mgf1_48_test.json`,
  `rsa_pss_4096_sha512_mgf1_64_test.json` (salt length = hash length, MGF1 with the same hash:
  the only PSS parameters this library accepts) — `tests/ecdsa_rsa.rs`. "acceptable" policy:
  strict; the only such cases are the PKCS#1 `MissingNull` ones (refused).
* Added in the second round (same commit, fetched 2026-12-01, unmodified):
  `ecdsa_secp256r1_sha512_test.json`, `ecdsa_secp384r1_sha512_test.json`,
  `ecdsa_secp384r1_sha256_test.json` (DER signatures, other hashes on the same curves); the
  P1363 (`r || s`) files `ecdsa_secp256r1_sha256_p1363_test.json`,
  `ecdsa_secp256r1_sha512_p1363_test.json`, `ecdsa_secp384r1_sha384_p1363_test.json`,
  `ecdsa_secp384r1_sha512_p1363_test.json` (through `Signature::from_scalars`);
  `rsa_signature_8192_sha{256,384,512}_test.json`; and two PSS files outside this library's
  parameters, `rsa_pss_2048_sha256_mgf1_0_test.json` (salt length 0) and
  `rsa_pss_misc_test.json` (every message hash x MGF1 hash x salt length): every signature
  they call valid is refused unless it is SHA-256/384/512 with MGF1 of the same hash and a
  salt of the hash's length (3 of the misc file's 150; the 60 with SHA-1/SHA-224 message
  hashes cannot be checked at all); the one "invalid" case that is a correct signature under
  our parameters ("s_len changed to 32") is counted as such.

## `speccheck/` — "Taming the many EdDSAs"

* Source: <https://github.com/novifinancial/ed25519-speccheck>, `cases.json`, commit
  `65519336fda78a3d016e947df6d82848aca0c9da`, unmodified. The twelve cases of Chalkias,
  Garillot, Nikolaenko, "Taming the many EdDSAs" (SSR 2020, ePrint 2020/1244).
* Licence: Apache License 2.0, `speccheck/LICENSE`.

## `nist/` — NIST CAVP

* SHAVS: `shabytetestvectors.zip` from the NIST Cryptographic Algorithm Validation Program
  (<https://csrc.nist.gov/projects/cryptographic-algorithm-validation-program/secure-hashing>),
  the byte-oriented `SHA{256,384,512}{ShortMsg,LongMsg,Monte}.rsp` files, unmodified.
* Added for TLS (fetched 2026-12-01; the archives were unpacked with `unzip` outside the
  repository and only these `.rsp` files copied, unmodified; archives not committed). Base URL
  `https://csrc.nist.gov/CSRC/media/Projects/Cryptographic-Algorithm-Validation-Program/documents/`:
  * `aes/KAT_AES.zip` (726,299 bytes, SHA-256 `a203b16c…8eb60`): `ECB{GFSbox,KeySbox,VarKey,VarTxt}{128,256}.rsp`
    (the AES-192 and CBC/CFB/OFB files are not used: no AES-192, no such modes).
  * `mac/gcmtestvectors.zip` (9,154,174 bytes, SHA-256 `f9fc479e…a023`):
    `gcmEncryptExtIV{128,256}.rsp`, `gcmDecrypt{128,256}.rsp` (≈3 MB each; the 192-bit files
    are not used). Only the 96-bit-IV, 128-bit-tag groups apply (375 cases per file); the rest
    is counted as skipped by policy.
  * `dss/186-4ecdsatestvectors.zip` (1,144,603 bytes, SHA-256 `fe47cc92…4752`): `SigVer.rsp`
    (P-256 and P-384 with SHA-256/384/512 apply, 90 of 1,125 cases).
  * `dss/186-3rsatestvectors.zip` (4,682,322 bytes, SHA-256 `8405aeb3…d19c`):
    `SigVer15_186-3.rsp`, `SigVerPSS_186-3.rsp` (2048 and 3072-bit keys with SHA-256/384/512
    apply; PSS with salt length = hash length runs, the 3072-bit PSS sections with other salt
    lengths must be refused). Note: `SigVer15_186-3.rsp` prints `Msg` and `S` as integers, so
    a few have leading zero digits dropped; `tests/nist_cavp.rs` left-pads them (128-byte
    messages, k-byte signatures).
  * `tests/nist_cavp.rs` runs them and asserts the counts (run / refused / skipped by policy /
    skipped by feature) per file.
* Work of the US government (public domain).

## `rfc/` — vectors from the RFC texts

Extracted mechanically (a script parsing the hex dumps of the plain-text RFCs from
rfc-editor.org), then checked by length against the RFCs' own annotations. Test vectors are
code components of the RFCs (IETF Trust Legal Provisions, BSD licence).

* `rfc4231.txt` — RFC 4231 section 4, test cases 1–7. Note: the RFC's test case 3 lacks the
  `=` after `Key`; the key is twenty `0xaa` bytes. Test case 5 lists 128-bit truncated outputs.
* `rfc5869.txt` — RFC 5869 appendix A, test cases 1–7 (the tests use 1–3, SHA-256; 4–7 are
  SHA-1).
* `rfc8032.txt` — RFC 8032 section 7.1, the five Ed25519 tests (1, 2, 3, 1024, SHA(abc)).
* `rfc8439.txt` — RFC 8439 sections 2.3.2–2.8.2 and appendix A.1–A.5, labels as in the RFC.
  The main-text inputs printed in prose (`Key = 00:01:...`) are in `tests/rfc.rs` directly.

RFC 7748's vectors (sections 5.2 and 6.1) are short and written directly in `tests/rfc.rs`.

## `standard/` — vectors typed from the standards

`w01-wpa.txt` (W-01: WPA2 cryptography, run by `tests/w01_wpa.rs`): SHA-1 (the FIPS 180-4
examples as printed in RFC 6234's test suite), RFC 2202 section 3 (HMAC-SHA1), RFC 6070
section 2 and RFC 7914 section 11 (PBKDF2), RFC 3394 section 4 (AES Key Wrap), RFC 4493
sections 2.3 and 4 (AES-128-CMAC) and IEEE 802.11-2020 Annex J (the 12.7.1.2 PRF vectors, the
J.4 pass-phrase-to-PSK mapping and the J.7 pairwise key hierarchy), typed from Annex M of the
consolidated IEEE 802.11-2012 text. Unlike the `rfc/` files these were not extracted
mechanically: every record carries its source and section in the file, and every value was
cross-checked against python3 (`hashlib`/`hmac`) before being committed. RFC 6070's
16,777,216-iteration case is `#[ignore]`d in the runner, and the runner also holds a
python3 interop test (skipped without python3).

## `oracle/` — independent reference implementation

`vectors.txt` is generated by `tests/oracle/gen.py`, a slow Python reference (big integers,
written from RFC 8032 section 6, RFC 7748 section 5, RFC 8439 and OpenSSH's
`PROTOCOL.chacha20poly1305`, plus `hashlib`/`hmac`) that the security reviewer of the crypto
branch wrote independently of this library. It covers Ed25519 signing, strict verification
(non-canonical, small- and mixed-order points, S >= L) and key decoding, X25519 (special and
non-canonical u, twist points), ChaCha20 in both layouts at counter edges, Poly1305 with
adversarial keys, the RFC 8439 AEAD, `chacha20-poly1305@openssh.com`, SHA-2, HMAC and HKDF.
`tests/oracle.rs` checks every line.

The committed file is seed 1234 at scale 0.4 (1,519 vectors, under 1 MB). Regenerate or make
more (the scale multiplies the random cases; scale 1.0 is about 2 MB and 3,400 vectors):

```sh
python3 -I libs/crypto/tests/oracle/gen.py libs/crypto/tests/vectors/oracle/vectors.txt 1234 0.4
python3 -I libs/crypto/tests/oracle/gen.py /tmp/more.txt 99 2.0
ORACLE_VECTORS=/tmp/more.txt cargo test -p vibe-crypto --release --test oracle
```

`aes_gcm.txt` is generated by `tests/oracle/gen_aes_gcm.py` from OpenSSL's libcrypto (EVP API,
through Python's `ctypes`; an implementation independent of this library). It holds AES-128/256
single blocks and AES-128/256-GCM encryptions with 96-bit IVs: every plaintext length 0..=600
(both key sizes around each 16-byte boundary), log-uniform random lengths up to 4 KiB, two
record-sized messages, AAD of 0, 5, 13, 16, 32..71 and up to 599 bytes. Before writing anything
the script checks that the library reproduces the FIPS 197 and GCM-specification vectors that
`tests/aes_gcm.rs` hard-codes. The committed file is seed 2026 at scale 0.4 (1,036 vectors,
1.4 MB); `tests/aes_gcm.rs` checks every line and tampers with every seventh case.

```sh
python3 -I libs/crypto/tests/oracle/gen_aes_gcm.py libs/crypto/tests/vectors/oracle/aes_gcm.txt 2026 0.4
cargo test -p vibe-crypto --release --test aes_gcm -- --ignored    # live: seed 97531, scale 3.0
```

`pk.txt` is generated by `tests/oracle/gen_pk.py`: keys and signatures from the host's OpenSSL
command line (`openssl genpkey`, `dgst -sign`), verdicts from OpenSSL's libcrypto through
`ctypes` (`EVP_DigestVerify`, `EVP_PKEY_verify`), which receive the whole signature. (The command
line is not trusted for verdicts: `dgst -verify -signature FILE` reads at most `EVP_PKEY_size`
bytes of the file, so a maximum-length DER signature with a byte appended was judged on its
prefix and "verified"; the CLI is still run as a cross-check where it reads everything, and must
agree.) Content: ECDSA P-256/P-384 signatures over SHA-256/384/512 and their mutations (including
a byte appended to a maximum-length signature, every run), edge cases built with an independent
affine implementation in the script (digest above n, x(R) above n, R at infinity), RSA 2048
(e = 65537 and 3), 2049 (made in the script, signed by OpenSSL), 3072, 4096 and 8192-bit PKCS#1
v1.5 and PSS signatures (and the same one byte longer or shorter), crafted encodings signed with
the raw private exponent (block type, padding, DigestInfo forms, salt lengths, MGF1 hash,
trailer, top bits, `s + n`) and the e = 3 Bleichenbacher 2006 forgery. Expected verdicts are
OpenSSL's except where this library's policy is documented stricter (PSS salt length and MGF1
hash; DigestInfo with NULL only; exactly k signature bytes, where OpenSSL left-pads a shorter
one): `gen_pk.py --recheck FILE` re-judges every line with libcrypto and lists the policy lines
(committed file: 362 lines, 37 policy lines, 0 disagreements). Throw-away keys only (deleted
after the run); the committed file is seed 1 with `--big`. Regenerate or compare a fresh set:

```sh
python3 -I libs/crypto/tests/oracle/gen_pk.py libs/crypto/tests/vectors/oracle/pk.txt 1 --big
cargo test -p vibe-crypto --release --test ecdsa_rsa -- --ignored    # oracle_live: new keys
```
