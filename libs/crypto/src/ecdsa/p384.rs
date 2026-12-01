//! ECDSA verification over NIST P-384 (secp384r1): TLS 1.3's `ecdsa_secp384r1_sha384`.
//! Verify-only and variable time on public data; see [`crate::ecdsa`].
//!
//! Domain parameters from SEC 2 v2 section 2.5.1 / FIPS 186-5 (SP 800-186 section 3.2.1.4),
//! compared digit for digit with
//! `openssl ecparam -name secp384r1 -param_enc explicit -text`;
//! every OpenSSL-signed vector in `tests/ecdsa_rsa.rs` exercises them.

use crate::bigint::limbs_from_be_hex as h;

super::curve_api!(
    6,
    48,
    super::Params {
        p: h("ffffffff ffffffff ffffffff ffffffff ffffffff ffffffff \
              ffffffff fffffffe ffffffff 00000000 00000000 ffffffff"),
        n: h("ffffffff ffffffff ffffffff ffffffff ffffffff ffffffff \
              c7634d81 f4372ddf 581a0db2 48b0a77a ecec196a ccc52973"),
        b: h("b3312fa7 e23ee7e4 988e056b e3f82d19 181d9c6e fe814112 \
              0314088f 5013875a c656398d 8a2ed19d 2a85c8ed d3ec2aef"),
        gx: h("aa87ca22 be8b0537 8eb1c71e f320ad74 6e1d3b62 8ba79b98 \
               59f741e0 82542a38 5502f25d bf55296c 3a545e38 72760ab7"),
        gy: h("3617de4a 96262c6f 5d9e98bf 9292dc29 f8f41dbd 289a147c \
               e9da3113 b5f0b8c0 0a60b1ce 1d7e819d 7a431d7c 90ea0e5f"),
        bytes: 48,
    },
    "P-384"
);

#[cfg(test)]
pub(super) const PARAMS_FOR_TESTS: super::Params<6> = PARAMS;
