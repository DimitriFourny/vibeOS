# Test data of vibe-tls

Data only; read by the tests. Nothing here is compiled into a binary.

`SHA256SUMS` lists the SHA-256 of the files fetched from outside (`rfc8448.txt`,
`limbo/limbo-subset.json` as filtered from the pinned upstream file, `limbo/LICENSE`);
`tests/data_manifest.rs` checks them, so they cannot change silently.

## `rfc8448.txt` — RFC 8448, "Example Handshake Traces for TLS 1.3"

* Source: <https://www.rfc-editor.org/rfc/rfc8448.txt>, fetched 2026-12-01, unmodified
  (159,343 bytes, SHA-256 `6564d1376d1ec744fc7a9993da15ebc1b9be361908b166091f47ef605c537fba`).
* Licence: the traces are code components of the RFC (IETF Trust Legal Provisions, BSD
  licence), as for the RFC vectors in `libs/crypto/tests/vectors/`.
* Read by `src/tests/rfc8448.rs`, which extracts every labelled hex dump mechanically (lengths
  checked against the RFC's annotations) and checks sections 3–7 byte for byte: every HKDF
  operation, the key schedule along each trace, and every record.

## `kat/` — a recorded `openssl s_server` session

Made by `tests/interop.rs::record_openssl_session` (throw-away CA and server key; no private
key here). Replayed by `src/tests/kat.rs` and `src/tests/fuzz.rs`.

## `x509/` — the X.509 corpus

Made by `tests/x509/gen_corpus.py` with the host's OpenSSL (throw-away keys, never committed);
`manifest.txt` lists each case and its expected result.
