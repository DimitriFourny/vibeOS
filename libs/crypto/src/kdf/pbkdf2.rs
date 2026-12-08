//! PBKDF2 (RFC 8018, section 5.2) over any [`Hash`] through the generic HMAC: each output
//! block is `T_i = U_1 ^ ... ^ U_c` with `U_1 = HMAC(P, S || INT(i))` (i counts from 1,
//! big-endian 32 bits) and `U_n = HMAC(P, U_{n-1})`. The accumulating registers are erased.

use crate::error::{Error, Result};
use crate::hash::{ByteArray, Hash, Sha1, Sha256};
use crate::mac::hmac::Hmac;
use crate::zeroize::Zeroize;

/// Derives `out` bytes into `out` (chunks of `H::OUTPUT_LEN`, at most `2^32 - 1` blocks as
/// RFC 8018 bounds dkLen). `iterations` is 1 or more; 0 is `InvalidLength`.
pub fn pbkdf2<H: Hash>(
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    out: &mut [u8],
) -> Result<()> {
    if iterations == 0 || out.len() > (u32::MAX as usize) * H::OUTPUT_LEN {
        return Err(Error::InvalidLength);
    }
    let keyed = Hmac::<H>::new(password);
    let mut t = H::Output::zeroed();
    let mut u = H::Output::zeroed();
    for (n, chunk) in out.chunks_mut(H::OUTPUT_LEN).enumerate() {
        // U_1 = HMAC(P, S || INT(i)) with i the 1-based block number.
        let mut m = keyed.clone();
        m.update(salt);
        m.update(&((n as u32 + 1).to_be_bytes()));
        u = m.finalize().into_bytes();
        t = u;
        // U_j = HMAC(P, U_{j-1}); T_i is the XOR of all the U_j.
        for _ in 1..iterations {
            let mut m = keyed.clone();
            m.update(u.as_ref());
            u = m.finalize().into_bytes();
            for (x, y) in t.as_mut().iter_mut().zip(u.as_ref()) {
                *x ^= y;
            }
        }
        chunk.copy_from_slice(&t.as_ref()[..chunk.len()]);
    }
    t.zeroize();
    u.zeroize();
    Ok(())
}

/// PBKDF2-HMAC-SHA1 (what WPA2's pass-phrase mapping and legacy RFC 8018 profiles use).
pub fn pbkdf2_hmac_sha1(
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    out: &mut [u8],
) -> Result<()> {
    pbkdf2::<Sha1>(password, salt, iterations, out)
}

/// PBKDF2-HMAC-SHA256 (RFC 7914 section 11 profiles this).
pub fn pbkdf2_hmac_sha256(
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    out: &mut [u8],
) -> Result<()> {
    pbkdf2::<Sha256>(password, salt, iterations, out)
}
