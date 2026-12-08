//! IEEE 802.11 WPA2/RSNA key derivation (IEEE 802.11-2020, clause 12.7) for the WPA2-Personal
//! supplicant: the pass-phrase-to-PMK mapping, the PRF/KDF key expansions, the EAPOL-Key MIC
//! and the AES Key Wrap of the group key.
//!
//! Only the pure cryptography lives here; the EAPOL frame parsing, replay counters and nonce
//! handling are the caller's. The test vectors are Annex J of 802.11-2020 (identical to
//! Annex M of the consolidated 802.11-2012 text, which they were typed from) and the RFCs of
//! the underlying primitives.
//!
//! Everything holding key material (`Ptk`, [`Cmac`], the hash/HMAC states) erases itself.

use crate::cipher::aes_kw;
use crate::error::{Error, Result};
use crate::hash::{ByteArray, Hash, Sha1, Sha256};
use crate::kdf::pbkdf2::pbkdf2;
use crate::mac::cmac::Cmac;
use crate::mac::hmac::Hmac;
use crate::zeroize::Zeroize;

pub const PMK_LEN: usize = 32;
pub const KCK_LEN: usize = 16;
pub const KEK_LEN: usize = 16;
pub const TK_LEN: usize = 16;
pub const MIC_LEN: usize = 16;
pub const ADDR_LEN: usize = 6;
pub const NONCE_LEN: usize = 32;
/// KCK | KEK | TK, the pairwise key this module derives (both supported AKMs, CCMP-sized).
pub const PTK_LEN: usize = KCK_LEN + KEK_LEN + TK_LEN;

/// The AKM (authentication and key management) suite selectors this module derives keys for
/// (802.11-2020 Table 12-9, the two PSK suites).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Akm {
    /// 00-0F-AC:2 — PSK: the PTK comes from PRF-384 over HMAC-SHA1.
    Psk,
    /// 00-0F-AC:6 — PSK-SHA256: the PTK comes from KDF-384 over HMAC-SHA256.
    PskSha256,
}

/// The pairwise transient key split (802.11-2020 12.7.2): a 16-byte key confirmation key, a
/// 16-byte key encryption key and a 16-byte temporal key. Erased when dropped.
pub struct Ptk {
    pub kck: [u8; KCK_LEN],
    pub kek: [u8; KEK_LEN],
    pub tk: [u8; TK_LEN],
}

impl Drop for Ptk {
    fn drop(&mut self) {
        self.kck.zeroize();
        self.kek.zeroize();
        self.tk.zeroize();
    }
}

/// The EAPOL-Key MIC algorithms, selected by the key descriptor version (802.11-2020
/// 12.7.2: version 2 = HMAC-SHA1 truncated to 128 bits, version 3 = AES-128-CMAC).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum KeyDescriptorVersion {
    /// Key descriptor version 2 (WPA2 without management frame protection).
    V2,
    /// Key descriptor version 3 (management frame protection).
    V3,
}

/// The pass-phrase-to-PMK mapping (802.11-2020 12.7.1.1, the annex J.4 procedure):
/// `PMK = PBKDF2-HMAC-SHA1(passphrase, ssid, 4096, 256 bits)`. The pass-phrase is 8..=63
/// ASCII characters in the range 32..=126 and the SSID is 0..=32 octets; other lengths are
/// `InvalidLength`. The character-range check (which the standard's reference implementation
/// also does) runs on the caller's own input before any secret work, so it is not
/// constant-time; the PBKDF2 computation itself is.
pub fn pmk_from_passphrase(passphrase: &[u8], ssid: &[u8]) -> Result<[u8; PMK_LEN]> {
    if !(8..=63).contains(&passphrase.len()) || ssid.len() > 32 {
        return Err(Error::InvalidLength);
    }
    if passphrase.iter().any(|&c| !(32..=126).contains(&c)) {
        return Err(Error::InvalidLength);
    }
    let mut pmk = [0u8; PMK_LEN];
    pbkdf2::<Sha1>(passphrase, ssid, 4096, &mut pmk)?;
    Ok(pmk)
}

/// The 802.11 PRF (802.11-2020 12.7.1.2): the first `out.len()` bytes of the stream
/// `HMAC(H, K, prefix || 0x00 || data || i)` for `i = 0, 1, ...` (one byte per block). The
/// KDF of the SHA-256 AKMs is the same construction over HMAC-SHA256.
pub fn prf<H: Hash>(key: &[u8], prefix: &[u8], data: &[u8], out: &mut [u8]) {
    debug_assert!(out.len() <= 255 * H::OUTPUT_LEN, "PRF counter overflows");
    let keyed = Hmac::<H>::new(key);
    let mut block = H::Output::zeroed();
    for (i, chunk) in out.chunks_mut(H::OUTPUT_LEN).enumerate() {
        let mut m = keyed.clone();
        m.update(prefix);
        m.update(&[0]);
        m.update(data);
        m.update(&[i as u8]);
        block = m.finalize().into_bytes();
        chunk.copy_from_slice(&block.as_ref()[..chunk.len()]);
    }
    block.zeroize();
}

/// Derives the pairwise transient key (802.11-2020 12.7.1.2 / 12.7.1.3):
/// `PRF-X(PMK, "Pairwise key expansion", Min(AA, SPA) || Max(AA, SPA) || Min(ANonce, SNonce)
/// || Max(ANonce, SNonce))`, 48 bytes split into KCK | KEK | TK — with HMAC-SHA1 for
/// [`Akm::Psk`] and HMAC-SHA256 for [`Akm::PskSha256`]. The ordering comparison is on public
/// values (addresses and nonces travel in the clear).
pub fn ptk(
    pmk: &[u8; PMK_LEN],
    aa: &[u8; ADDR_LEN],
    spa: &[u8; ADDR_LEN],
    anonce: &[u8; NONCE_LEN],
    snonce: &[u8; NONCE_LEN],
    akm: Akm,
) -> Ptk {
    let (a1, a2) = if aa <= spa { (aa, spa) } else { (spa, aa) };
    let (n1, n2) = if anonce <= snonce {
        (anonce, snonce)
    } else {
        (snonce, anonce)
    };
    let mut data = [0u8; 2 * ADDR_LEN + 2 * NONCE_LEN];
    data[..ADDR_LEN].copy_from_slice(a1);
    data[ADDR_LEN..2 * ADDR_LEN].copy_from_slice(a2);
    data[2 * ADDR_LEN..2 * ADDR_LEN + NONCE_LEN].copy_from_slice(n1);
    data[2 * ADDR_LEN + NONCE_LEN..].copy_from_slice(n2);
    let mut out = [0u8; PTK_LEN];
    match akm {
        Akm::Psk => prf::<Sha1>(pmk, b"Pairwise key expansion", &data, &mut out),
        Akm::PskSha256 => prf::<Sha256>(pmk, b"Pairwise key expansion", &data, &mut out),
    }
    let mut ptk = Ptk {
        kck: [0; KCK_LEN],
        kek: [0; KEK_LEN],
        tk: [0; TK_LEN],
    };
    ptk.kck.copy_from_slice(&out[..KCK_LEN]);
    ptk.kek.copy_from_slice(&out[KCK_LEN..KCK_LEN + KEK_LEN]);
    ptk.tk.copy_from_slice(&out[KCK_LEN + KEK_LEN..]);
    out.zeroize();
    ptk
}

/// The EAPOL-Key MIC over the frames' key data fields, without the MIC field itself
/// (802.11-2020 12.7.2): HMAC-SHA1 truncated to 128 bits for [`KeyDescriptorVersion::V2`],
/// AES-128-CMAC for [`KeyDescriptorVersion::V3`].
pub fn eapol_key_mic(
    kck: &[u8; KCK_LEN],
    version: KeyDescriptorVersion,
    data: &[u8],
) -> [u8; MIC_LEN] {
    match version {
        KeyDescriptorVersion::V2 => {
            let tag = Hmac::<Sha1>::mac(kck, data);
            let mut mic = [0u8; MIC_LEN];
            mic.copy_from_slice(&tag.as_bytes()[..MIC_LEN]);
            mic
        }
        KeyDescriptorVersion::V3 => Cmac::mac(kck, data).into_bytes(),
    }
}

/// Checks a received EAPOL-Key MIC in constant time.
pub fn eapol_key_mic_verify(
    kck: &[u8; KCK_LEN],
    version: KeyDescriptorVersion,
    data: &[u8],
    mic: &[u8; MIC_LEN],
) -> Result<()> {
    let expected = eapol_key_mic(kck, version, data);
    if crate::ct::eq_bytes(&expected, mic).into_bool() {
        Ok(())
    } else {
        Err(Error::AuthenticationFailed)
    }
}

/// Unwraps the group temporal key from an EAPOL-Key frame's Key Data (802.11-2020
/// 12.7.2: the GTK KDE carries the key AES Key Wrapped with the KEK, RFC 3394). The GTK is
/// 16 bytes (CCMP-128) or 32 bytes (TKIP, GCMP-256). On failure `gtk` is erased and nothing
/// is returned.
pub fn gtk_unwrap(kek: &[u8; KEK_LEN], wrapped: &[u8], gtk: &mut [u8]) -> Result<()> {
    aes_kw::unwrap128(kek, wrapped, gtk)
}
