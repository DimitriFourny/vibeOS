//! ECDSA verification over NIST P-256 (secp256r1, prime256v1): TLS 1.3's
//! `ecdsa_secp256r1_sha256`. Verify-only and variable time on public data; see
//! [`crate::ecdsa`].
//!
//! Domain parameters from SEC 2 v2 section 2.4.2 / FIPS 186-5 (SP 800-186 section 3.2.1.3),
//! compared digit for digit with
//! `openssl ecparam -name prime256v1 -param_enc explicit -text`;
//! every OpenSSL-signed vector in `tests/ecdsa_rsa.rs` exercises them.

use crate::bigint::limbs_from_be_hex as h;

super::curve_api!(
    4,
    32,
    super::Params {
        p: h("ffffffff 00000001 00000000 00000000 00000000 ffffffff ffffffff ffffffff"),
        n: h("ffffffff 00000000 ffffffff ffffffff bce6faad a7179e84 f3b9cac2 fc632551"),
        b: h("5ac635d8 aa3a93e7 b3ebbd55 769886bc 651d06b0 cc53b0f6 3bce3c3e 27d2604b"),
        gx: h("6b17d1f2 e12c4247 f8bce6e5 63a440f2 77037d81 2deb33a0 f4a13945 d898c296"),
        gy: h("4fe342e2 fe1a7f9b 8ee7eb4a 7c0f9e16 2bce3357 6b315ece cbb64068 37bf51f5"),
        bytes: 32,
    },
    "P-256"
);

#[cfg(test)]
pub(super) const PARAMS_FOR_TESTS: super::Params<4> = PARAMS;
