# Test vectors

Data only; read by the tests in `libs/crypto/tests/`. Nothing here is compiled into a binary.

## `wycheproof/` — Project Wycheproof

* Source: <https://github.com/C2SP/wycheproof>, directory `testvectors_v1/`, commit
  `c0cfeee0654850a5f407628a00381e6e685227cd` (fetched 2026-12-01), files unmodified.
* Licence: Apache License 2.0, `wycheproof/LICENSE` (copied from the repository root).
* Files: `x25519_test.json`, `ed25519_test.json`, `chacha20_poly1305_test.json`,
  `chacha20_counter_test.json`, `hmac_sha{256,384,512}_test.json`,
  `hkdf_sha{256,384,512}_test.json`.

## `speccheck/` — "Taming the many EdDSAs"

* Source: <https://github.com/novifinancial/ed25519-speccheck>, `cases.json`, commit
  `65519336fda78a3d016e947df6d82848aca0c9da`, unmodified. The twelve cases of Chalkias,
  Garillot, Nikolaenko, "Taming the many EdDSAs" (SSR 2020, ePrint 2020/1244).
* Licence: Apache License 2.0, `speccheck/LICENSE`.

## `nist/` — NIST CAVP SHAVS

* Source: `shabytetestvectors.zip` from the NIST Cryptographic Algorithm Validation Program
  (<https://csrc.nist.gov/projects/cryptographic-algorithm-validation-program/secure-hashing>),
  the byte-oriented `SHA{256,384,512}{ShortMsg,LongMsg,Monte}.rsp` files, unmodified.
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
