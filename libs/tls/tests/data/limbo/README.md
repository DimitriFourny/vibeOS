# C2SP x509-limbo (subset)

Data only; read by `libs/tls/tests/x509_limbo.rs`. Nothing here is compiled into a binary.

* Source: <https://github.com/C2SP/x509-limbo>, file `limbo.json` at commit
  `b12423782a88abead01141fa6582254e3eb49e74` (committed 2026-11-17; fetched 2026-12-01 from
  `https://raw.githubusercontent.com/C2SP/x509-limbo/<commit>/limbo.json`).
* Full file: 41,805,636 bytes, SHA-256
  `56799cefd65fc9e0bdb9cb0f97fce6734533b45df3de4fc17fdc7b7b79654fca`, schema version 1,
  9,807 testcases. Too large for the repository: `limbo-subset.json` (910 testcases,
  about 5 MB) is made from it by `filter.py`, which copies testcases unmodified:
  every testcase except the BetterTLS ones, all `bettertls::pathbuilding::*`, and
  `bettertls::nameconstraints::tcN` with N % 16 == 0.
  ```sh
  python3 -I libs/tls/tests/data/limbo/filter.py limbo.json libs/tls/tests/data/limbo/limbo-subset.json
  LIMBO_JSON=limbo.json cargo test -p vibe-tls --release --test x509_limbo -- --nocapture  # the full file
  ```
* Licence: Apache License 2.0 (`LICENSE`, copied from the repository root at that commit).
  The BetterTLS testcases inside limbo come from Netflix's BetterTLS (Apache 2.0).
* `masked-verdicts.txt` (generated, ours): limbo agrees with us by verdict only, and many
  agreeing refusals are host-name mismatches that never reach what the testcase is about
  (most BetterTLS name-constraint cases). `x509_limbo.rs` re-runs each of them with every
  name of the leaf's own subjectAltName; the live test (`limbo_name_masked_vs_openssl`,
  `--ignored`) compares those verdicts with `openssl verify -x509_strict -purpose sslserver
  -verify_hostname/-verify_ip` and, with `RECORD_LIMBO=1`, writes this file (the subset's
  453 re-runs: 151 accepted, 299 NameConstraintViolation; OpenSSL agreed on all), which the
  default test `limbo_name_masked_recorded` checks. On the full file: 6,990 re-runs, 2,212
  accepted, 4,773 NameConstraintViolation, OpenSSL agreeing on every one.
