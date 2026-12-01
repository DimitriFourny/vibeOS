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
}

fn nonce(seq: u32) -> [u8; 8] {
    (seq as u64).to_be_bytes()
}

impl ChaCha20Poly1305OpenSsh {
    pub fn new(key: &[u8; 64]) -> Self {
        let mut main = [0u8; 32];
        let mut header = [0u8; 32];
        main.copy_from_slice(&key[..32]);
        header.copy_from_slice(&key[32..]);
        ChaCha20Poly1305OpenSsh { main, header }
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
        p.update(ciphertext);
        p.finalize()
    }

    /// The packet length (the number of bytes after the length field, tag excluded) of packet
    /// `seq`, from its first 4 encrypted bytes. **Unauthenticated**: use it only to decide how
    /// much to read, after checking it against the protocol's maximum.
    pub fn decrypt_length(&self, seq: u32, encrypted: &[u8; 4]) -> u32 {
        let mut l = *encrypted;
        self.length_cipher(seq, &mut l);
        u32::from_be_bytes(l)
    }

    /// Encrypts `packet` (the 4-byte length followed by the rest of the binary packet) in
    /// place as packet `seq` and returns the tag to append.
    pub fn seal_in_place(&self, seq: u32, packet: &mut [u8]) -> Result<Tag16> {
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
    pub fn open_in_place(&self, seq: u32, packet: &mut [u8], tag: &[u8; 16]) -> Result<()> {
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
        self.main.zeroize();
        self.header.zeroize();
    }
}
