//! `chacha20-poly1305@openssh.com`, the SSH packet cipher (OpenSSH `PROTOCOL.chacha20poly1305`;
//! draft-josefsson-ssh-chacha20-poly1305-openssh).
//!
//! The 64-byte key is two ChaCha20 keys: `K_2 = key[0..32]` (payload and MAC) and
//! `K_1 = key[32..64]` (packet length only). Both use Bernstein's original layout with the
//! packet sequence number as the 64-bit nonce, big-endian. For packet `seq`:
//!
//! * the 4-byte length is encrypted with `K_1`, block counter 0;
//! * the Poly1305 key is the first 32 bytes of `K_2`'s block 0;
//! * the rest of the packet (padding length, payload, padding) is encrypted with `K_2` from
//!   block 1;
//! * the tag is Poly1305 over the whole ciphertext: encrypted length || encrypted rest.
//!
//! Receiving: [`ChaCha20Poly1305OpenSsh::decrypt_length`] reveals the length (still
//! unauthenticated — only to know how many bytes to read; the caller must bound it), then
//! [`ChaCha20Poly1305OpenSsh::open_in_place`] checks the tag over the whole ciphertext in
//! constant time **before** decrypting anything. The SSH transport owns the sequence numbers
//! (they count every packet and wrap at 2^32; SSH rekeys long before) and must never use one
//! twice under a key.
//!
//! Keying: [`ChaCha20Poly1305OpenSsh::unkeyed`] put where the key will live (a boxed slot of
//! the transport), then [`ChaCha20Poly1305OpenSsh::set_key`] there, so the 64-byte key exists
//! in that one place; an unkeyed value refuses every operation ([`Error::NoKey`]), so there
//! is no silent all-zero key. [`ChaCha20Poly1305OpenSsh::new`] is the by-value path (tests,
//! vectors): moving the value can leave copies of the key in the frames it passes through.
//!
//! Every [`seal_in_place`](ChaCha20Poly1305OpenSsh::seal_in_place),
//! [`open_in_place`](ChaCha20Poly1305OpenSsh::open_in_place) and
//! [`decrypt_length`](ChaCha20Poly1305OpenSsh::decrypt_length) runs its work out of line and
//! then scrubs that dead stack ([`crate::zeroize::scrub_record_stack`]): the ChaCha20 states
//! (which hold `K_1` or `K_2`) and the Poly1305 one-time key are spilled there as the compiler
//! sees fit, and explicit erasure of named temporaries cannot reach those spills.

use crate::cipher::chacha20::ChaCha20Legacy;
use crate::error::{Error, Result};
use crate::mac::poly1305::Poly1305;
use crate::mac::tag::Tag16;
use crate::zeroize::Zeroize;

pub const KEY_LEN: usize = 64;
pub const TAG_LEN: usize = 16;
/// The encrypted length field at the start of every packet.
pub const LENGTH_LEN: usize = 4;

pub struct ChaCha20Poly1305OpenSsh {
    /// `K_2`: payload and Poly1305 key.
    main: [u8; 32],
    /// `K_1`: the length field.
    header: [u8; 32],
    /// 0 until `set_key` (an `unkeyed` placeholder refuses every operation), then 1; erased
    /// with the key.
    keyed: u8,
}

fn nonce(seq: u32) -> [u8; 8] {
    (seq as u64).to_be_bytes()
}

impl ChaCha20Poly1305OpenSsh {
    /// A keyed cipher returned by value (moves may leave copies of the 64-byte key in the
    /// frames it passes through; [`unkeyed`](Self::unkeyed) + [`set_key`](Self::set_key) in
    /// the final location avoid them).
    pub fn new(key: &[u8; 64]) -> Self {
        let mut c = Self::unkeyed();
        c.set_key(key);
        c
    }

    /// A placeholder that refuses every operation ([`Error::NoKey`]) until
    /// [`set_key`](Self::set_key).
    pub const fn unkeyed() -> Self {
        ChaCha20Poly1305OpenSsh {
            main: [0; 32],
            header: [0; 32],
            keyed: 0,
        }
    }

    /// Keys (or re-keys) `self` in place: `key` is copied straight into it.
    pub fn set_key(&mut self, key: &[u8; 64]) {
        self.main.copy_from_slice(&key[..32]);
        self.header.copy_from_slice(&key[32..]);
        self.keyed = 1;
    }

    /// Erases the key: `self` is unkeyed again and refuses every operation.
    pub fn clear(&mut self) {
        self.main.zeroize();
        self.header.zeroize();
        self.keyed = 0;
    }

    pub fn is_keyed(&self) -> bool {
        self.keyed != 0
    }

    fn check(&self) -> Result<()> {
        if self.keyed == 0 {
            Err(Error::NoKey)
        } else {
            Ok(())
        }
    }

    fn length_cipher(&self, seq: u32, len: &mut [u8]) {
        // Cannot fail: 4 bytes from block 0.
        let _ = ChaCha20Legacy::new(&self.header, &nonce(seq), 0).apply_keystream(len);
    }

    fn tag(&self, seq: u32, ciphertext: &[u8]) -> Tag16 {
        let mut otk = [0u8; 32];
        let _ = ChaCha20Legacy::new(&self.main, &nonce(seq), 0).apply_keystream(&mut otk);
        let mut p = Poly1305::new(&otk);
        otk.zeroize();
        crate::zeroize::erasure_probe!(otk);
        p.update(ciphertext);
        p.finalize()
    }

    /// The packet length (the number of bytes after the length field, tag excluded) of packet
    /// `seq`, from its first 4 encrypted bytes. **Unauthenticated**: use it only to decide how
    /// much to read, after checking it against the protocol's maximum. Scrubs its dead stack
    /// (module docs).
    pub fn decrypt_length(&self, seq: u32, encrypted: &[u8; 4]) -> Result<u32> {
        let r = self.length_work(seq, encrypted);
        crate::zeroize::scrub_record_stack();
        r
    }

    #[inline(never)]
    pub(crate) fn length_work(&self, seq: u32, encrypted: &[u8; 4]) -> Result<u32> {
        self.check()?;
        let mut l = *encrypted;
        self.length_cipher(seq, &mut l);
        Ok(u32::from_be_bytes(l))
    }

    /// Encrypts `packet` (the 4-byte length followed by the rest of the binary packet) in
    /// place as packet `seq` and returns the tag to append. Scrubs its dead stack (module
    /// docs).
    pub fn seal_in_place(&self, seq: u32, packet: &mut [u8]) -> Result<Tag16> {
        let r = self.seal_work(seq, packet);
        crate::zeroize::scrub_record_stack();
        r
    }

    #[inline(never)]
    pub(crate) fn seal_work(&self, seq: u32, packet: &mut [u8]) -> Result<Tag16> {
        self.check()?;
        if packet.len() < LENGTH_LEN {
            return Err(Error::InvalidLength);
        }
        let (len, rest) = packet.split_at_mut(LENGTH_LEN);
        self.length_cipher(seq, len);
        ChaCha20Legacy::new(&self.main, &nonce(seq), 1).apply_keystream(rest)?;
        Ok(self.tag(seq, packet))
    }

    /// Checks `tag` over the encrypted `packet` (length field included) in constant time,
    /// then decrypts it in place. On a bad tag nothing is decrypted and `packet` is unchanged.
    /// Scrubs its dead stack (module docs), whatever the outcome.
    pub fn open_in_place(&self, seq: u32, packet: &mut [u8], tag: &[u8; 16]) -> Result<()> {
        let r = self.open_work(seq, packet, tag);
        crate::zeroize::scrub_record_stack();
        r
    }

    #[inline(never)]
    pub(crate) fn open_work(&self, seq: u32, packet: &mut [u8], tag: &[u8; 16]) -> Result<()> {
        self.check()?;
        if packet.len() < LENGTH_LEN {
            return Err(Error::InvalidLength);
        }
        if self.tag(seq, packet) != *tag {
            return Err(Error::AuthenticationFailed);
        }
        let (len, rest) = packet.split_at_mut(LENGTH_LEN);
        self.length_cipher(seq, len);
        ChaCha20Legacy::new(&self.main, &nonce(seq), 1).apply_keystream(rest)
    }
}

impl Drop for ChaCha20Poly1305OpenSsh {
    fn drop(&mut self) {
        self.clear();
    }
}
