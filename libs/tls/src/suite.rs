//! Cipher suites and the TLS 1.3 key schedule (RFC 8446 section 7).
//!
//! * [`CipherSuite`]: `TLS_CHACHA20_POLY1305_SHA256` (preferred: constant time and fast
//!   in software), `TLS_AES_128_GCM_SHA256` (mandatory to implement), `TLS_AES_256_GCM_SHA384`.
//! * [`Secret`]: a traffic or intermediate secret (32 or 48 bytes), erased when dropped.
//! * `expand_label` / `derive_secret`: `HKDF-Expand-Label` and `Derive-Secret` (section
//!   7.1), built on `vibe_crypto::kdf::Hkdf::expand_multi` so the label is never assembled in
//!   a heap buffer.
//! * `Transcript`: the running transcript hash (section 4.4.1), with the `message_hash`
//!   rewrite after a HelloRetryRequest.
//! * `Sealer` / `Opener`: one direction's record protection: the suite's AEAD under a
//!   `SealingKey`/`OpeningKey`, which own the 64-bit record sequence number and build
//!   the per-record nonce (section 5.3), so a nonce cannot repeat.

use alloc::boxed::Box;

use vibe_crypto::aead::{Aes128Gcm, Aes256Gcm, ChaCha20Poly1305, OpeningKey, SealingKey};
use vibe_crypto::hash::{Hash, Sha256, Sha384};
use vibe_crypto::kdf::Hkdf;
use vibe_crypto::mac::Hmac;
use vibe_crypto::mac::tag::Tag16;
use vibe_crypto::zeroize::Zeroize;

use crate::error::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CipherSuite {
    Aes128GcmSha256,
    Aes256GcmSha384,
    ChaCha20Poly1305Sha256,
}

impl CipherSuite {
    /// Our order of preference (the ClientHello lists them so).
    pub const ALL: [CipherSuite; 3] = [
        CipherSuite::ChaCha20Poly1305Sha256,
        CipherSuite::Aes128GcmSha256,
        CipherSuite::Aes256GcmSha384,
    ];

    pub fn code(self) -> u16 {
        match self {
            CipherSuite::Aes128GcmSha256 => 0x1301,
            CipherSuite::Aes256GcmSha384 => 0x1302,
            CipherSuite::ChaCha20Poly1305Sha256 => 0x1303,
        }
    }

    pub fn from_code(c: u16) -> Option<CipherSuite> {
        CipherSuite::ALL.into_iter().find(|s| s.code() == c)
    }

    pub fn name(self) -> &'static str {
        match self {
            CipherSuite::Aes128GcmSha256 => "TLS_AES_128_GCM_SHA256",
            CipherSuite::Aes256GcmSha384 => "TLS_AES_256_GCM_SHA384",
            CipherSuite::ChaCha20Poly1305Sha256 => "TLS_CHACHA20_POLY1305_SHA256",
        }
    }

    pub fn hash(self) -> HashAlg {
        match self {
            CipherSuite::Aes256GcmSha384 => HashAlg::Sha384,
            _ => HashAlg::Sha256,
        }
    }

    pub(crate) fn key_len(self) -> usize {
        match self {
            CipherSuite::Aes128GcmSha256 => 16,
            _ => 32,
        }
    }

    /// Records one key may protect before it is replaced (RFC 8446 section 5.5: AES-GCM
    /// "up to 2^24.5 full-size records"; we rotate at 2^24). ChaCha20-Poly1305 has no
    /// practical limit (the sequence number would wrap first; 2^48 keeps it far away).
    pub(crate) fn record_limit(self) -> u64 {
        match self {
            CipherSuite::ChaCha20Poly1305Sha256 => 1 << 48,
            _ => 1 << 24,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HashAlg {
    Sha256,
    Sha384,
}

impl HashAlg {
    pub fn output_len(self) -> usize {
        match self {
            HashAlg::Sha256 => 32,
            HashAlg::Sha384 => 48,
        }
    }
}

/// A secret of the key schedule (`HashLen` bytes), erased when dropped. Not `Copy`, not
/// printable.
pub struct Secret {
    b: [u8; 48],
    len: usize,
}

impl Secret {
    pub(crate) fn zero(alg: HashAlg) -> Secret {
        Secret {
            b: [0; 48],
            len: alg.output_len(),
        }
    }

    pub(crate) fn from_slice(s: &[u8]) -> Secret {
        let mut b = [0u8; 48];
        b[..s.len()].copy_from_slice(s);
        Secret { b, len: s.len() }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.b[..self.len]
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.b.zeroize();
    }
}

impl core::fmt::Debug for Secret {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Secret(..)")
    }
}

/// `HKDF-Extract(salt, ikm)`.
pub(crate) fn extract(alg: HashAlg, salt: &[u8], ikm: &[u8]) -> Secret {
    match alg {
        HashAlg::Sha256 => Secret::from_slice(Hkdf::<Sha256>::extract(salt, ikm).prk()),
        HashAlg::Sha384 => Secret::from_slice(Hkdf::<Sha384>::extract(salt, ikm).prk()),
    }
}

fn expand_label_h<H: Hash>(secret: &[u8], label: &[u8], ctx: &[u8], out: &mut [u8]) {
    let len = (out.len() as u16).to_be_bytes();
    let llen = [(6 + label.len()) as u8];
    let clen = [ctx.len() as u8];
    let info: [&[u8]; 6] = [&len, &llen, b"tls13 ", label, &clen, ctx];
    // Cannot fail: `secret` is HashLen bytes and every output here is short.
    if let Ok(k) = Hkdf::<H>::from_prk(secret) {
        let _ = k.expand_multi(&info, out);
    }
}

/// `HKDF-Expand-Label(secret, label, context, out.len())` (section 7.1). Labels and
/// contexts are ours and short (at most 255 bytes each, as the encoding requires).
pub(crate) fn expand_label(
    alg: HashAlg,
    secret: &Secret,
    label: &[u8],
    ctx: &[u8],
    out: &mut [u8],
) {
    debug_assert!(label.len() <= 249 && ctx.len() <= 255);
    match alg {
        HashAlg::Sha256 => expand_label_h::<Sha256>(secret.as_bytes(), label, ctx, out),
        HashAlg::Sha384 => expand_label_h::<Sha384>(secret.as_bytes(), label, ctx, out),
    }
}

/// `Derive-Secret(secret, label, messages)` given `Transcript-Hash(messages)`.
pub(crate) fn derive_secret(alg: HashAlg, secret: &Secret, label: &[u8], hash: &[u8]) -> Secret {
    let mut s = Secret::zero(alg);
    let n = s.len;
    expand_label(alg, secret, label, hash, &mut s.b[..n]);
    s
}

/// The hash of the empty string (the context of `Derive-Secret(., "derived", "")`).
pub(crate) fn empty_hash(alg: HashAlg) -> Digest {
    match alg {
        HashAlg::Sha256 => Digest::from_slice(&Sha256::digest(b"")),
        HashAlg::Sha384 => Digest::from_slice(&Sha384::digest(b"")),
    }
}

/// `HMAC(key, data)` with the suite's hash (Finished messages).
pub(crate) fn hmac(alg: HashAlg, key: &Secret, data: &[u8]) -> Digest {
    match alg {
        HashAlg::Sha256 => {
            Digest::from_slice(&Hmac::<Sha256>::mac(key.as_bytes(), data).into_bytes())
        }
        HashAlg::Sha384 => {
            Digest::from_slice(&Hmac::<Sha384>::mac(key.as_bytes(), data).into_bytes())
        }
    }
}

/// A transcript hash or Finished value (public once computed, but erased anyway).
#[derive(Clone)]
pub struct Digest {
    b: [u8; 48],
    len: usize,
}

impl Digest {
    fn from_slice(s: &[u8]) -> Digest {
        let mut b = [0u8; 48];
        b[..s.len()].copy_from_slice(s);
        Digest { b, len: s.len() }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.b[..self.len]
    }
}

impl Drop for Digest {
    fn drop(&mut self) {
        self.b.zeroize();
    }
}

/// The running transcript hash (section 4.4.1).
#[derive(Clone)]
pub(crate) enum Transcript {
    Sha256(Sha256),
    Sha384(Sha384),
}

impl Transcript {
    pub fn new(alg: HashAlg) -> Transcript {
        match alg {
            HashAlg::Sha256 => Transcript::Sha256(Sha256::new()),
            HashAlg::Sha384 => Transcript::Sha384(Sha384::new()),
        }
    }

    pub fn alg(&self) -> HashAlg {
        match self {
            Transcript::Sha256(_) => HashAlg::Sha256,
            Transcript::Sha384(_) => HashAlg::Sha384,
        }
    }

    pub fn update(&mut self, m: &[u8]) {
        match self {
            Transcript::Sha256(h) => h.update(m),
            Transcript::Sha384(h) => h.update(m),
        }
    }

    /// The hash of everything so far (the state continues).
    pub fn current(&self) -> Digest {
        match self {
            Transcript::Sha256(h) => Digest::from_slice(&h.clone().finalize()),
            Transcript::Sha384(h) => Digest::from_slice(&h.clone().finalize()),
        }
    }

    /// After a HelloRetryRequest the first ClientHello is replaced by
    /// `message_hash(254) || 00 00 HashLen || Hash(ClientHello1)` (section 4.4.1).
    pub fn restart_with_message_hash(alg: HashAlg, client_hello1: &[u8]) -> Transcript {
        let mut h = Transcript::new(alg);
        h.update(client_hello1);
        let d = h.current();
        let mut t = Transcript::new(alg);
        t.update(&[254, 0, 0, alg.output_len() as u8]);
        t.update(d.as_bytes());
        t
    }
}

/// The early secret without a PSK, then `Derive-Secret(., "derived", "")`: the salt of the
/// handshake secret's extraction.
pub(crate) fn handshake_salt(alg: HashAlg) -> Secret {
    let zero = [0u8; 48];
    let early = extract(alg, &zero[..alg.output_len()], &zero[..alg.output_len()]);
    derive_secret(alg, &early, b"derived", empty_hash(alg).as_bytes())
}

/// `Master Secret = HKDF-Extract(Derive-Secret(hs, "derived", ""), 0)`.
pub(crate) fn master_secret(alg: HashAlg, hs: &Secret) -> Secret {
    let salt = derive_secret(alg, hs, b"derived", empty_hash(alg).as_bytes());
    let zero = [0u8; 48];
    extract(alg, salt.as_bytes(), &zero[..alg.output_len()])
}

/// `finished_key = HKDF-Expand-Label(base_key, "finished", "", HashLen)`; the Finished value
/// is `HMAC(finished_key, transcript)` (section 4.4.4).
pub(crate) fn finished_value(alg: HashAlg, base: &Secret, transcript: &[u8]) -> Digest {
    let mut fk = Secret::zero(alg);
    let n = fk.len;
    expand_label(alg, base, b"finished", b"", &mut fk.b[..n]);
    hmac(alg, &fk, transcript)
}

/// The next application traffic secret (section 7.2, KeyUpdate).
pub(crate) fn next_traffic_secret(alg: HashAlg, cur: &Secret) -> Secret {
    let mut s = Secret::zero(alg);
    let n = s.len;
    expand_label(alg, cur, b"traffic upd", b"", &mut s.b[..n]);
    s
}

/// The record key and IV of a traffic secret (section 7.3), written into the caller's
/// buffers (a returned value would leave copies in the frames it is moved through).
fn traffic_key(suite: CipherSuite, secret: &Secret, key: &mut [u8; 32], iv: &mut [u8; 12]) {
    let alg = suite.hash();
    expand_label(alg, secret, b"key", b"", &mut key[..suite.key_len()]);
    expand_label(alg, secret, b"iv", b"", iv);
}

/// One direction's record protection (sending). The AEAD state (for AES, about 1 KiB of
/// expanded round keys) is keyed in place on the heap, so no moved copy of it is left in dead
/// stack frames (`vibe_crypto::zeroize`).
pub(crate) enum Sealer {
    ChaCha(Box<SealingKey<ChaCha20Poly1305>>),
    Aes128(Box<SealingKey<Aes128Gcm>>),
    Aes256(Box<SealingKey<Aes256Gcm>>),
}

/// One direction's record protection (receiving). Dead after one bad record.
pub(crate) enum Opener {
    ChaCha(Box<OpeningKey<ChaCha20Poly1305>>),
    Aes128(Box<OpeningKey<Aes128Gcm>>),
    Aes256(Box<OpeningKey<Aes256Gcm>>),
}

impl Sealer {
    /// The record protection of `secret`, keyed in place on the heap; the dead stack of the
    /// derivation (HKDF/HMAC frames hold the key bytes) is scrubbed afterwards.
    pub fn new(suite: CipherSuite, secret: &Secret) -> Sealer {
        let k = Self::derive(suite, secret);
        vibe_crypto::zeroize::scrub_stack();
        k
    }

    #[inline(never)]
    fn derive(suite: CipherSuite, secret: &Secret) -> Sealer {
        let (mut key, mut iv) = ([0u8; 32], [0u8; 12]);
        traffic_key(suite, secret, &mut key, &mut iv);
        let s = match suite {
            CipherSuite::ChaCha20Poly1305Sha256 => {
                let mut k = Box::new(SealingKey::new(ChaCha20Poly1305::unkeyed(), &iv));
                // Fresh and unkeyed: cannot fail (an unkeyed AEAD would refuse to work anyway).
                let _ = k.set_key(&key);
                Sealer::ChaCha(k)
            }
            CipherSuite::Aes128GcmSha256 => {
                let mut k = Box::new(SealingKey::new(Aes128Gcm::unkeyed(), &iv));
                if let Some(k16) = key.first_chunk::<16>() {
                    let _ = k.set_key(k16);
                }
                Sealer::Aes128(k)
            }
            CipherSuite::Aes256GcmSha384 => {
                let mut k = Box::new(SealingKey::new(Aes256Gcm::unkeyed(), &iv));
                // Fresh and unkeyed: cannot fail (an unkeyed AEAD would refuse to work anyway).
                let _ = k.set_key(&key);
                Sealer::Aes256(k)
            }
        };
        key.zeroize();
        iv.zeroize();
        s
    }

    /// A sealer whose next record is number `seq` (`u64::MAX`: every seal fails, the
    /// sequence being exhausted): tests of the record layer's error path only.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn new_at(suite: CipherSuite, secret: &Secret, seq: u64) -> Sealer {
        let (mut key, mut iv) = ([0u8; 32], [0u8; 12]);
        traffic_key(suite, secret, &mut key, &mut iv);
        let s = match suite {
            CipherSuite::ChaCha20Poly1305Sha256 => {
                let mut k = Box::new(SealingKey::new_at(ChaCha20Poly1305::unkeyed(), &iv, seq));
                let _ = k.set_key(&key);
                Sealer::ChaCha(k)
            }
            CipherSuite::Aes128GcmSha256 => {
                let mut k = Box::new(SealingKey::new_at(Aes128Gcm::unkeyed(), &iv, seq));
                if let Some(k16) = key.first_chunk::<16>() {
                    let _ = k.set_key(k16);
                }
                Sealer::Aes128(k)
            }
            CipherSuite::Aes256GcmSha384 => {
                let mut k = Box::new(SealingKey::new_at(Aes256Gcm::unkeyed(), &iv, seq));
                let _ = k.set_key(&key);
                Sealer::Aes256(k)
            }
        };
        key.zeroize();
        iv.zeroize();
        s
    }

    pub fn sequence(&self) -> u64 {
        match self {
            Sealer::ChaCha(k) => k.sequence(),
            Sealer::Aes128(k) => k.sequence(),
            Sealer::Aes256(k) => k.sequence(),
        }
    }

    pub fn seal(&mut self, aad: &[u8], buf: &mut [u8]) -> Result<Tag16> {
        let r = match self {
            Sealer::ChaCha(k) => k.seal_in_place(aad, buf),
            Sealer::Aes128(k) => k.seal_in_place(aad, buf),
            Sealer::Aes256(k) => k.seal_in_place(aad, buf),
        };
        r.map_err(|_| Error::Internal("record key exhausted"))
    }
}

impl Opener {
    /// The record protection of `secret`, keyed in place on the heap; the dead stack of the
    /// derivation (HKDF/HMAC frames hold the key bytes) is scrubbed afterwards.
    pub fn new(suite: CipherSuite, secret: &Secret) -> Opener {
        let k = Self::derive(suite, secret);
        vibe_crypto::zeroize::scrub_stack();
        k
    }

    #[inline(never)]
    fn derive(suite: CipherSuite, secret: &Secret) -> Opener {
        let (mut key, mut iv) = ([0u8; 32], [0u8; 12]);
        traffic_key(suite, secret, &mut key, &mut iv);
        let o = match suite {
            CipherSuite::ChaCha20Poly1305Sha256 => {
                let mut k = Box::new(OpeningKey::new(ChaCha20Poly1305::unkeyed(), &iv));
                // Fresh and unkeyed: cannot fail (an unkeyed AEAD would refuse to work anyway).
                let _ = k.set_key(&key);
                Opener::ChaCha(k)
            }
            CipherSuite::Aes128GcmSha256 => {
                let mut k = Box::new(OpeningKey::new(Aes128Gcm::unkeyed(), &iv));
                if let Some(k16) = key.first_chunk::<16>() {
                    let _ = k.set_key(k16);
                }
                Opener::Aes128(k)
            }
            CipherSuite::Aes256GcmSha384 => {
                let mut k = Box::new(OpeningKey::new(Aes256Gcm::unkeyed(), &iv));
                // Fresh and unkeyed: cannot fail (an unkeyed AEAD would refuse to work anyway).
                let _ = k.set_key(&key);
                Opener::Aes256(k)
            }
        };
        key.zeroize();
        iv.zeroize();
        o
    }

    pub fn sequence(&self) -> u64 {
        match self {
            Opener::ChaCha(k) => k.sequence(),
            Opener::Aes128(k) => k.sequence(),
            Opener::Aes256(k) => k.sequence(),
        }
    }

    /// Authenticates and decrypts in place; any failure is `bad_record_mac`.
    pub fn open(&mut self, aad: &[u8], buf: &mut [u8], tag: &[u8; 16]) -> Result<()> {
        let r = match self {
            Opener::ChaCha(k) => k.open_in_place(aad, buf, tag),
            Opener::Aes128(k) => k.open_in_place(aad, buf, tag),
            Opener::Aes256(k) => k.open_in_place(aad, buf, tag),
        };
        r.map_err(|_| Error::BadRecordMac)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suite_codes() {
        for s in CipherSuite::ALL {
            assert_eq!(CipherSuite::from_code(s.code()), Some(s));
        }
        assert_eq!(CipherSuite::from_code(0x1304), None);
        assert_eq!(CipherSuite::from_code(0x1305), None);
        assert_eq!(CipherSuite::from_code(0xc02f), None);
    }
}
