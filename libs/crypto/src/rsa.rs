//! RSA signature **verification** (RFC 8017): RSASSA-PKCS1-v1_5 (X.509 certificate
//! signatures) and RSASSA-PSS (TLS 1.3's `rsa_pss_rsae_*`, and certificates that use it).
//!
//! **Verify-only by construction**: there is no private-key type and no decryption. The
//! arithmetic ([`crate::bigint`]) is variable time, which is acceptable because the key,
//! the signature and the digest are public.
//!
//! Keys ([`PublicKey::from_components`]): modulus of 2048..=8192 bits, odd, given without a
//! leading zero byte; public exponent odd, `3 <= e < 2^32`, `e < n`. Smaller moduli are
//! refused (NIST SP 800-131A; the CA/Browser Forum minimum is 2048), larger ones would only
//! cost time. Bounding `e` keeps the exponentiation cheap (a hostile certificate cannot make
//! us run a 8192-bit exponent) — BoringSSL bounds it at 33 bits, Go at 31.
//!
//! Signatures must be exactly `k` bytes (`k` = the modulus length) and below the modulus.
//!
//! * PKCS#1 v1.5 (RFC 8017 section 8.2.2, EMSA-PKCS1-v1_5 section 9.2): the **expected**
//!   encoding `00 01 FF..FF 00 || DigestInfo || H` is built and compared with all `k`
//!   bytes of `s^e mod n` — the padding is never parsed, which is what rules out the
//!   Bleichenbacher 2006 forgery against `e = 3` and the BERserk class of DigestInfo parsing
//!   bugs (the approach of BoringSSL, Go, ring). Only DigestInfo with explicit NULL
//!   parameters is accepted (RFC 8017's encoding; BoringSSL's policy; the absent-parameters
//!   form RFC 4055 tolerates is refused).
//! * PSS (sections 8.1.2 and 9.1.2): EMSA-PSS-VERIFY step by step, MGF1 with the same hash
//!   as the message, salt length equal to the hash length (what TLS 1.3 requires, RFC 8446
//!   section 4.2.3, and what certificates use in practice), trailer `0xbc`, the leftmost
//!   `8·emLen - emBits` bits zero.
//!
//! A digest whose length is not the hash's is `InvalidLength`; every other failure is
//! `InvalidSignature` (or `InvalidPublicKey` for a key).

use core::cmp::Ordering;

use crate::bigint::{self, Modulus};
use crate::error::{Error, Result};
use crate::hash::{Hash, Sha256, Sha384, Sha512};

/// Limbs of the largest modulus (8192 bits).
const LIMBS: usize = 128;
pub const MIN_BITS: usize = 2048;
pub const MAX_BITS: usize = 8192;
const MAX_BYTES: usize = MAX_BITS / 8;

/// The hash a signature was made over (PKCS#1 v1.5 DigestInfo, PSS hash and MGF1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RsaHash {
    Sha256,
    Sha384,
    Sha512,
}

impl RsaHash {
    pub fn output_len(self) -> usize {
        match self {
            RsaHash::Sha256 => 32,
            RsaHash::Sha384 => 48,
            RsaHash::Sha512 => 64,
        }
    }

    /// DER `DigestInfo` up to (not including) the digest: `SEQUENCE { SEQUENCE { OID, NULL },
    /// OCTET STRING }` (RFC 8017 section 9.2, note 1).
    fn digest_info_prefix(self) -> &'static [u8] {
        match self {
            RsaHash::Sha256 => &[
                0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02,
                0x01, 0x05, 0x00, 0x04, 0x20,
            ],
            RsaHash::Sha384 => &[
                0x30, 0x41, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02,
                0x02, 0x05, 0x00, 0x04, 0x30,
            ],
            RsaHash::Sha512 => &[
                0x30, 0x51, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02,
                0x03, 0x05, 0x00, 0x04, 0x40,
            ],
        }
    }
}

/// A validated RSA public key. About 2 KiB (two 8192-bit numbers); verification uses
/// about 4 KiB more of stack.
#[derive(Clone)]
pub struct PublicKey {
    n: Modulus<LIMBS>,
    e: u32,
    /// Modulus length in bytes (`k`).
    k: usize,
}

impl PublicKey {
    /// `n` and `e` as big-endian magnitudes without a leading zero byte (strip DER's sign
    /// byte first). See the module docs for the accepted range.
    pub fn from_components(n: &[u8], e: &[u8]) -> Result<PublicKey> {
        if n.first().is_none_or(|&b| b == 0) || e.first().is_none_or(|&b| b == 0) {
            return Err(Error::InvalidPublicKey);
        }
        if n.len() > MAX_BYTES || e.len() > 4 {
            return Err(Error::InvalidPublicKey);
        }
        let mut eb = [0u8; 4];
        eb[4 - e.len()..].copy_from_slice(e);
        let ev = u32::from_be_bytes(eb);
        if ev < 3 || ev & 1 == 0 {
            return Err(Error::InvalidPublicKey);
        }
        // Built in place: the key is 2 KiB and must not be copied around on small stacks.
        let mut key = PublicKey {
            n: Modulus::zero(),
            e: ev,
            k: n.len(),
        };
        if !key.n.set_be_bytes(n) {
            return Err(Error::InvalidPublicKey); // even
        }
        // n >= 2^2047 > e, so `e < n` holds.
        if !(MIN_BITS..=MAX_BITS).contains(&key.n.bits()) {
            return Err(Error::InvalidPublicKey);
        }
        Ok(key)
    }

    /// Bits in the modulus.
    pub fn bits(&self) -> usize {
        self.n.bits()
    }

    /// Bytes in the modulus (`k`): the length of every signature.
    pub fn modulus_len(&self) -> usize {
        self.k
    }

    pub fn exponent(&self) -> u32 {
        self.e
    }

    /// RSAVP1: `s^e mod n` as `k` big-endian bytes into `em[..k]`.
    fn public_op(&self, sig: &[u8], em: &mut [u8; MAX_BYTES]) -> Result<()> {
        if sig.len() != self.k {
            return Err(Error::InvalidSignature);
        }
        // Three 1 KiB buffers in all (verification must fit small thread stacks).
        let mut a: [u64; LIMBS] = bigint::from_be_bytes(sig).ok_or(Error::InvalidSignature)?;
        if bigint::cmp(&a, self.n.limbs()) != Ordering::Less {
            return Err(Error::InvalidSignature);
        }
        let mut base = [0u64; LIMBS];
        let mut tmp = [0u64; LIMBS];
        self.n.to_mont_into(&a, &mut base);
        self.n.pow_into(&base, &[self.e as u64], &mut a, &mut tmp);
        // Out of the Montgomery domain: multiply by plain 1 (`base` is free now).
        base.fill(0);
        base[0] = 1;
        self.n.mul_into(&a, &base, &mut tmp);
        let m = &tmp;
        if !bigint::to_be_bytes(m, &mut em[..self.k]) {
            return Err(Error::InvalidSignature); // cannot happen: m < n < 256^k
        }
        Ok(())
    }

    /// RSASSA-PKCS1-v1_5 verification over a precomputed digest (module docs).
    pub fn verify_pkcs1v15_vartime(&self, hash: RsaHash, digest: &[u8], sig: &[u8]) -> Result<()> {
        if digest.len() != hash.output_len() {
            return Err(Error::InvalidLength);
        }
        let mut em = [0u8; MAX_BYTES];
        self.public_op(sig, &mut em)?;
        let em = &em[..self.k];

        let prefix = hash.digest_info_prefix();
        let t_len = prefix.len() + digest.len();
        // k >= 256 > t_len + 11 for every accepted key and hash.
        let ps_len = self.k - 3 - t_len;
        let mut expected = [0u8; MAX_BYTES];
        let x = &mut expected[..self.k];
        x[0] = 0x00;
        x[1] = 0x01;
        x[2..2 + ps_len].fill(0xff);
        x[2 + ps_len] = 0x00;
        x[3 + ps_len..3 + ps_len + prefix.len()].copy_from_slice(prefix);
        x[3 + ps_len + prefix.len()..].copy_from_slice(digest);
        if em == x {
            Ok(())
        } else {
            Err(Error::InvalidSignature)
        }
    }

    /// RSASSA-PSS verification over a precomputed digest, MGF1 with the same hash, salt
    /// length = hash length (module docs).
    pub fn verify_pss_vartime(&self, hash: RsaHash, digest: &[u8], sig: &[u8]) -> Result<()> {
        if digest.len() != hash.output_len() {
            return Err(Error::InvalidLength);
        }
        let mut em = [0u8; MAX_BYTES];
        self.public_op(sig, &mut em)?;
        match hash {
            RsaHash::Sha256 => self.emsa_pss_verify::<Sha256>(digest, &mut em),
            RsaHash::Sha384 => self.emsa_pss_verify::<Sha384>(digest, &mut em),
            RsaHash::Sha512 => self.emsa_pss_verify::<Sha512>(digest, &mut em),
        }
    }

    /// RFC 8017 section 9.1.2 on `em[..k]` (`s^e mod n`), with `sLen = hLen`.
    fn emsa_pss_verify<H: Hash>(&self, m_hash: &[u8], em_full: &mut [u8; MAX_BYTES]) -> Result<()> {
        let h_len = H::OUTPUT_LEN;
        let s_len = h_len;
        let mod_bits = self.bits();
        let em_bits = mod_bits - 1;
        let em_len = em_bits.div_ceil(8);
        // RSAVP1 output is k bytes; I2OSP(m, emLen) needs the extra leading byte (if any) to
        // be zero (section 8.1.2 step 2c).
        let skip = self.k - em_len; // 0 or 1
        if em_full[..skip].iter().any(|&b| b != 0) {
            return Err(Error::InvalidSignature);
        }
        let em = &mut em_full[skip..self.k];
        // Step 3.
        if em_len < h_len + s_len + 2 {
            return Err(Error::InvalidSignature);
        }
        // Step 4.
        if em[em_len - 1] != 0xbc {
            return Err(Error::InvalidSignature);
        }
        // Step 5.
        let db_len = em_len - h_len - 1;
        let (masked_db, rest) = em.split_at_mut(db_len);
        let h: &[u8] = &rest[..h_len];
        // Step 6: the leftmost 8·emLen - emBits bits of maskedDB must be zero.
        let top_bits = 8 * em_len - em_bits; // 0..=7
        let top_mask = (0xffu16 << (8 - top_bits)) as u8; // the bits that must be zero
        if masked_db[0] & top_mask != 0 {
            return Err(Error::InvalidSignature);
        }
        // Steps 7-8: DB = maskedDB xor MGF1(H, emLen - hLen - 1), in place.
        mgf1_xor::<H>(h, masked_db);
        let db = masked_db;
        // Step 9.
        db[0] &= !top_mask;
        // Step 10: PS (zeros) then 0x01.
        let ps_len = em_len - h_len - s_len - 2;
        if db[..ps_len].iter().any(|&b| b != 0) || db[ps_len] != 0x01 {
            return Err(Error::InvalidSignature);
        }
        // Steps 11-13.
        let salt = &db[db_len - s_len..];
        let mut hh = H::new();
        hh.update(&[0u8; 8]);
        hh.update(m_hash);
        hh.update(salt);
        let h2 = hh.finalize();
        // Step 14.
        if h2.as_ref() == h {
            Ok(())
        } else {
            Err(Error::InvalidSignature)
        }
    }
}

impl core::fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "rsa::PublicKey({} bits, e = {})", self.bits(), self.e)
    }
}

/// `out ^= MGF1(seed, out.len())` (RFC 8017 appendix B.2.1).
fn mgf1_xor<H: Hash>(seed: &[u8], out: &mut [u8]) {
    for (counter, chunk) in out.chunks_mut(H::OUTPUT_LEN).enumerate() {
        let mut h = H::new();
        h.update(seed);
        h.update(&(counter as u32).to_be_bytes());
        let d = h.finalize();
        for (o, m) in chunk.iter_mut().zip(d.as_ref()) {
            *o ^= m;
        }
    }
}
