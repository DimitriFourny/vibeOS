//! MAC tags whose comparison is constant time.
//!
//! `Hmac::finalize`, `Poly1305::finalize` and the AEADs return a [`Tag`], not a byte array, so
//! the natural `tag == received` compiles to [`ct::eq_bytes`] instead of a short-circuiting
//! memcmp that leaks how many leading bytes matched. Getting the raw bytes out is explicit
//! ([`Tag::as_bytes`], [`Tag::into_bytes`]), for sending a tag or using an HMAC output as a key.
//!
//! An HMAC output is often a key (TLS Finished keys, HKDF internals), so a `Tag` is treated as
//! a secret: not `Copy` (cloning is explicit), never printed by `Debug`, erased when dropped.

use core::fmt;

use crate::ct;
use crate::hash::ByteArray;

#[derive(Clone)]
pub struct Tag<A: ByteArray>(A);

/// A Poly1305 / ChaCha20-Poly1305 tag.
pub type Tag16 = Tag<[u8; 16]>;

impl<A: ByteArray> Tag<A> {
    pub fn new(bytes: A) -> Self {
        Tag(bytes)
    }

    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_ref()
    }

    /// The raw bytes; the `Tag` (now holding zeros) is erased as usual.
    pub fn into_bytes(mut self) -> A {
        core::mem::replace(&mut self.0, A::zeroed())
    }

    pub fn len(&self) -> usize {
        self.0.as_ref().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Constant-time comparison with a received tag (of the same length; another length is
    /// unequal).
    pub fn ct_eq(&self, received: &[u8]) -> bool {
        ct::eq_bytes(self.0.as_ref(), received).into_bool()
    }
}

impl<A: ByteArray> PartialEq for Tag<A> {
    fn eq(&self, other: &Self) -> bool {
        self.ct_eq(other.0.as_ref())
    }
}

impl<A: ByteArray> Eq for Tag<A> {}

/// `tag == [u8; N]`, constant time.
impl<A: ByteArray> PartialEq<A> for Tag<A> {
    fn eq(&self, other: &A) -> bool {
        self.ct_eq(other.as_ref())
    }
}

/// Redacted: a tag may be key material.
impl<A: ByteArray> fmt::Debug for Tag<A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Tag(..)")
    }
}

impl<A: ByteArray> Drop for Tag<A> {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}
