//! Ed25519 keys as SSH sees them: the host key (and its file), public key blobs (RFC 8709),
//! `authorized_keys` (OpenSSH's one-line format), and SHA-256 fingerprints.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use vibe_crypto::ct;
use vibe_crypto::ed25519::{Signature, SigningKey, VerifyingKey};
use vibe_crypto::hash::{Hash, Sha256};
use vibe_crypto::rand::CryptoRng;
use vibe_crypto::zeroize::Zeroizing;

use crate::msg::HOST_KEY_ED25519;
use crate::wire::{Reader, base64_decode, base64_encode, put_string};

/// `string "ssh-ed25519" || string key` (RFC 8709 section 4).
pub const PUBLIC_BLOB_LEN: usize = 4 + 11 + 4 + 32;
/// `string "ssh-ed25519" || string signature` (RFC 8709 section 6).
pub const SIGNATURE_BLOB_LEN: usize = 4 + 11 + 4 + 64;

/// The public key blob of `key`.
pub fn public_blob(key: &[u8; 32]) -> [u8; PUBLIC_BLOB_LEN] {
    let mut v = Vec::with_capacity(PUBLIC_BLOB_LEN);
    put_string(&mut v, HOST_KEY_ED25519.as_bytes());
    put_string(&mut v, key);
    v.try_into().unwrap()
}

/// The key in a public key blob: exactly `ssh-ed25519` and a valid (canonical, not small
/// order) Ed25519 point, nothing after it.
pub fn parse_public_blob(blob: &[u8]) -> Option<[u8; 32]> {
    let mut r = Reader::new(blob);
    if r.string().ok()? != HOST_KEY_ED25519.as_bytes() {
        return None;
    }
    let k = *r.fixed::<32>().ok()?;
    r.finish().ok()?;
    VerifyingKey::from_bytes(&k).ok()?;
    Some(k)
}

/// The signature in a signature blob (`ssh-ed25519` only, nothing after it).
pub fn parse_signature_blob(blob: &[u8]) -> Option<[u8; 64]> {
    let mut r = Reader::new(blob);
    if r.string().ok()? != HOST_KEY_ED25519.as_bytes() {
        return None;
    }
    let s = *r.fixed::<64>().ok()?;
    r.finish().ok()?;
    Some(s)
}

pub fn signature_blob(sig: &[u8; 64]) -> [u8; SIGNATURE_BLOB_LEN] {
    let mut v = Vec::with_capacity(SIGNATURE_BLOB_LEN);
    put_string(&mut v, HOST_KEY_ED25519.as_bytes());
    put_string(&mut v, sig);
    v.try_into().unwrap()
}

/// Strict Ed25519 verification of `sig` over `msg` by `key` (public data: variable time).
pub fn verify(key: &[u8; 32], msg: &[u8], sig: &[u8; 64]) -> bool {
    VerifyingKey::from_bytes(key).is_ok_and(|k| k.verify_vartime(msg, &Signature(*sig)).is_ok())
}

/// OpenSSH's fingerprint: `SHA256:` and the unpadded base64 of the blob's SHA-256.
pub fn fingerprint(key: &[u8; 32]) -> String {
    let mut s = String::from("SHA256:");
    s.push_str(&base64_encode(&Sha256::digest(&public_blob(key)), false));
    s
}

/// The `ssh-ed25519 AAAA... comment` line of `key`.
pub fn openssh_line(key: &[u8; 32], comment: &str) -> String {
    let mut s = String::from("ssh-ed25519 ");
    s.push_str(&base64_encode(&public_blob(key), true));
    if !comment.is_empty() {
        s.push(' ');
        s.push_str(comment);
    }
    s
}

/// Why an `authorized_keys` line grants nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Skipped {
    /// The line starts with options (`from=`, `command=`, `no-pty`, ...). None are
    /// implemented, and ignoring one would grant more than the line says, so the whole line
    /// is refused.
    Options,
    /// A key type other than `ssh-ed25519` (RSA, ECDSA, security keys, certificates).
    UnsupportedType,
    /// Not a valid `ssh-ed25519` key (bad base64, wrong blob, invalid point).
    Malformed,
    /// Beyond [`AuthorizedKeys::MAX`] keys.
    TooMany,
    /// The line is not valid UTF-8 (only that line is refused).
    NotText,
}

impl fmt::Display for Skipped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Skipped::Options => "key options are not supported",
            Skipped::UnsupportedType => "only ssh-ed25519 keys are supported",
            Skipped::Malformed => "malformed key",
            Skipped::TooMany => "too many keys",
            Skipped::NotText => "not valid text (UTF-8)",
        })
    }
}

/// One `authorized_keys` line: `ssh-ed25519 BASE64 [comment]`.
pub fn parse_public_line(line: &str) -> Result<[u8; 32], Skipped> {
    let mut words = line.split_ascii_whitespace();
    let ty = words.next().ok_or(Skipped::Malformed)?;
    if ty != HOST_KEY_ED25519 {
        let known = ty.starts_with("ssh-") || ty.starts_with("ecdsa-") || ty.starts_with("sk-");
        return Err(if known {
            Skipped::UnsupportedType
        } else {
            Skipped::Options
        });
    }
    let blob = words
        .next()
        .and_then(base64_decode)
        .ok_or(Skipped::Malformed)?;
    parse_public_blob(&blob).ok_or(Skipped::Malformed)
}

/// The keys allowed to log in.
#[derive(Clone, Debug, Default)]
pub struct AuthorizedKeys {
    keys: Vec<[u8; 32]>,
}

impl AuthorizedKeys {
    /// Keys kept from one file (the rest are reported as [`Skipped::TooMany`]).
    pub const MAX: usize = 64;

    /// Parses an `authorized_keys` file. Blank lines and `#` comments are ignored; every
    /// other line either adds a key or is reported with its 1-based number.
    /// The same walk as [`crate::authorized::entries`] (Settings' list), by construction:
    /// the file's bytes, each line judged on its own (a line that is not UTF-8 is refused).
    pub fn parse<T: AsRef<[u8]> + ?Sized>(text: &T) -> (AuthorizedKeys, Vec<(usize, Skipped)>) {
        let mut keys = Vec::new();
        let mut skipped = Vec::new();
        for e in crate::authorized::entries(text) {
            match e.key {
                Ok(k) => keys.push(k),
                Err(why) => skipped.push((e.line, why)),
            }
        }
        (AuthorizedKeys { keys }, skipped)
    }

    pub fn from_keys(keys: Vec<[u8; 32]>) -> AuthorizedKeys {
        AuthorizedKeys { keys }
    }

    /// Whether `key` is listed. Compares against every entry without stopping early, in
    /// time that depends only on the number of keys.
    pub fn contains(&self, key: &[u8; 32]) -> bool {
        let mut found = ct::Choice::FALSE;
        for k in &self.keys {
            found = found | ct::eq_bytes(k, key);
        }
        found.into_bool()
    }

    pub fn len(&self) -> usize {
        self.keys.len()
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }
}

/// The server's Ed25519 host key. Not printable (Debug shows the fingerprint), erased on
/// drop (by [`SigningKey`]).
pub struct HostKey {
    key: SigningKey,
}

/// Why a host key file was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyFileError {
    Format,
    /// The stored public key does not match the private key (corruption).
    Mismatch,
}

impl HostKey {
    /// File format: this magic, the 32-byte RFC 8032 private key, the 32-byte public key.
    pub const FILE_MAGIC: &'static [u8; 8] = b"VSSHHK01";
    pub const FILE_LEN: usize = 8 + 32 + 32;

    pub fn generate(rng: &mut impl CryptoRng) -> HostKey {
        HostKey {
            key: SigningKey::generate(rng),
        }
    }

    pub fn from_seed(seed: &[u8; 32]) -> HostKey {
        HostKey {
            key: SigningKey::from_seed(seed),
        }
    }

    /// Reads the key file format ([`HostKey::FILE_MAGIC`]).
    pub fn from_file(data: &[u8]) -> Result<HostKey, KeyFileError> {
        if data.len() != Self::FILE_LEN || &data[..8] != Self::FILE_MAGIC {
            return Err(KeyFileError::Format);
        }
        let mut seed = Zeroizing::new([0u8; 32]);
        seed.copy_from_slice(&data[8..40]);
        let k = HostKey::from_seed(&seed);
        if k.public()[..] != data[40..72] {
            return Err(KeyFileError::Mismatch);
        }
        Ok(k)
    }

    /// The key file's contents (erased when dropped).
    pub fn to_file(&self) -> Zeroizing<[u8; 72]> {
        let mut f = Zeroizing::new([0u8; 72]);
        f[..8].copy_from_slice(Self::FILE_MAGIC);
        f[8..40].copy_from_slice(self.key.seed());
        f[40..].copy_from_slice(self.public());
        f
    }

    pub fn public(&self) -> &[u8; 32] {
        self.key.verifying_key().as_bytes()
    }

    pub fn public_blob(&self) -> [u8; PUBLIC_BLOB_LEN] {
        public_blob(self.public())
    }

    pub fn sign(&self, msg: &[u8]) -> [u8; 64] {
        self.key.sign(msg).to_bytes()
    }

    pub fn fingerprint(&self) -> String {
        fingerprint(self.public())
    }
}

impl fmt::Debug for HostKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HostKey({})", self.fingerprint())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::format;

    #[test]
    fn rfc8032_test1_blob_fingerprint_line() {
        // RFC 8032 section 7.1 TEST 1.
        let seed: [u8; 32] = [
            0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec,
            0x2c, 0xc4, 0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03,
            0x1c, 0xae, 0x7f, 0x60,
        ];
        let k = HostKey::from_seed(&seed);
        assert_eq!(k.public()[..4], [0xd7, 0x5a, 0x98, 0x01]);
        let line = openssh_line(k.public(), "test");
        assert!(
            line.starts_with("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAI"),
            "{line}"
        );
        assert_eq!(parse_public_line(&line), Ok(*k.public()));
        let f = HostKey::from_file(&*k.to_file()).unwrap();
        assert_eq!(f.public(), k.public());
        let mut bad = *k.to_file();
        bad[50] ^= 1;
        assert_eq!(
            HostKey::from_file(&bad).unwrap_err(),
            KeyFileError::Mismatch
        );
        assert_eq!(
            HostKey::from_file(&bad[..71]).unwrap_err(),
            KeyFileError::Format
        );
        // A signature verifies through the blob path.
        let sig = k.sign(b"msg");
        assert_eq!(parse_signature_blob(&signature_blob(&sig)), Some(sig));
        assert!(verify(k.public(), b"msg", &sig));
        assert!(!verify(k.public(), b"msh", &sig));
        assert!(k.fingerprint().starts_with("SHA256:"));
        assert!(!format!("{k:?}").contains(&format!("{:02x}", seed[0])));
    }

    #[test]
    fn authorized_keys_lines() {
        let a = HostKey::from_seed(&[1; 32]);
        let b = HostKey::from_seed(&[2; 32]);
        let c = HostKey::from_seed(&[3; 32]);
        let text = alloc::format!(
            "# comment\n\n{}\n  {}  \nno-pty {}\nssh-rsa AAAAB3NzaC1yc2E= x\n\
             ssh-ed25519 AAAA!!\nssh-ed25519 {}\ncommand=\"/bin/sh\" {}\n",
            openssh_line(a.public(), "a@host"),
            openssh_line(b.public(), ""),
            openssh_line(c.public(), "c"),
            base64_encode(&public_blob(&[0u8; 32]), true),
            openssh_line(c.public(), "c"),
        );
        let (keys, skipped) = AuthorizedKeys::parse(&text);
        assert_eq!(keys.len(), 2);
        assert!(keys.contains(a.public()));
        assert!(keys.contains(b.public()));
        assert!(
            !keys.contains(c.public()),
            "a key behind options is refused"
        );
        assert_eq!(
            skipped,
            [
                (5, Skipped::Options),
                (6, Skipped::UnsupportedType),
                (7, Skipped::Malformed),
                (8, Skipped::Malformed), // small-order point
                (9, Skipped::Options),
            ]
        );
        // A blob claiming another type inside an ssh-ed25519 line.
        let mut blob = Vec::new();
        put_string(&mut blob, b"ssh-ed25518");
        put_string(&mut blob, a.public());
        let l = alloc::format!("ssh-ed25519 {}", base64_encode(&blob, true));
        assert_eq!(parse_public_line(&l), Err(Skipped::Malformed));
        // Trailing bytes in the blob.
        let mut blob = public_blob(a.public()).to_vec();
        blob.push(0);
        let l = alloc::format!("ssh-ed25519 {}", base64_encode(&blob, true));
        assert_eq!(parse_public_line(&l), Err(Skipped::Malformed));
    }

    #[test]
    fn too_many_keys() {
        let mut text = String::new();
        for i in 0..AuthorizedKeys::MAX + 2 {
            let k = HostKey::from_seed(&[i as u8 + 1; 32]);
            text.push_str(&openssh_line(k.public(), ""));
            text.push('\n');
        }
        let (keys, skipped) = AuthorizedKeys::parse(&text);
        assert_eq!(keys.len(), AuthorizedKeys::MAX);
        assert_eq!(skipped.len(), 2);
    }
}
