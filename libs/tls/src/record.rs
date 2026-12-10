//! The record layer (RFC 8446 section 5).
//!
//! [`RecordIn`] owns one fixed receive buffer the glue reads the socket into
//! ([`RecordIn::space`]): it never grows, whatever the peer sends. Each record's length is
//! checked against the protocol maximum (2^14 + 256 bytes of ciphertext, 2^14 of plaintext)
//! as soon as its header is in, the AEAD tag is checked over the whole record before any byte
//! of it is used, and decrypted application data stays where it was decrypted until the
//! application has read it (no copy besides the final one into the caller's buffer).
//!
//! [`RecordOut`] appends finished records to an output buffer the glue drains. Plaintext is
//! cut into records of at most 2^14 bytes; protected records get the inner content type and
//! no padding. Room for a whole record is reserved before its plaintext is copied into the
//! buffer, so the buffer is never reallocated between that copy and the sealing in place: no
//! plaintext (an API key in a request header, say) is left behind in a freed block.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use vibe_crypto::zeroize::Zeroize;

use crate::error::{Error, Result, alert};
use crate::suite::{Opener, Sealer};

pub(crate) const CHANGE_CIPHER_SPEC: u8 = 20;
pub(crate) const ALERT: u8 = 21;
pub(crate) const HANDSHAKE: u8 = 22;
pub(crate) const APPLICATION_DATA: u8 = 23;

const HEADER: usize = 5;
const TAG: usize = 16;
/// Largest plaintext in one record (section 5.1).
pub const MAX_PLAINTEXT: usize = 1 << 14;
/// Largest `TLSCiphertext.length` (section 5.2).
pub const MAX_CIPHERTEXT: usize = MAX_PLAINTEXT + 256;
/// Receive buffer: one record of the largest size plus room to read ahead.
const IN_CAP: usize = 2 * (HEADER + MAX_CIPHERTEXT);

/// A record ready to be handled: its (inner) content type and where its plaintext is.
pub(crate) struct Record {
    pub typ: u8,
    pub start: usize,
    pub end: usize,
    /// Was it protected (decrypted with a record key)?
    pub protected: bool,
}

pub(crate) struct RecordIn {
    buf: Box<[u8]>,
    /// Unprocessed bytes are `buf[rd..wr]`.
    rd: usize,
    wr: usize,
    /// The plaintext of the last record is lent out (application data being read).
    held: bool,
    pub key: Option<Opener>,
    /// Have we seen any byte yet (for the "not TLS at all" diagnosis)?
    seen_first: bool,
}

impl RecordIn {
    pub fn new() -> RecordIn {
        RecordIn {
            buf: vec![0u8; IN_CAP].into_boxed_slice(),
            rd: 0,
            wr: 0,
            held: false,
            key: None,
            seen_first: false,
        }
    }

    /// Where the next bytes from the transport go (empty when the buffer is full of records
    /// not yet handled).
    pub fn space(&mut self) -> &mut [u8] {
        if !self.held && self.rd > 0 {
            self.buf.copy_within(self.rd..self.wr, 0);
            self.wr -= self.rd;
            self.rd = 0;
        }
        &mut self.buf[self.wr..]
    }

    pub fn filled(&mut self, n: usize) {
        self.wr = (self.wr + n).min(self.buf.len());
    }

    /// Plaintext of a record [`next`](Self::next) returned.
    pub fn buffer_range(&self, start: usize, end: usize) -> &[u8] {
        &self.buf[start..end]
    }

    /// Releases the record whose plaintext was lent ([`hold`](Self::hold)).
    pub fn release_held(&mut self) {
        self.held = false;
    }

    /// Lends the plaintext of the record just returned by [`next`](Self::next) until
    /// [`release_held`](Self::release_held): the buffer is not compacted meanwhile, and the
    /// caller handles no other record.
    pub fn hold(&mut self) {
        self.held = true;
    }

    /// The next complete record, decrypted if a key is in place, and where its raw bytes
    /// end. `Ok(None)`: more bytes needed. The record is consumed (its bytes may be reused
    /// after the next `space`) unless the caller [`hold`](Self::hold)s it.
    pub fn next(&mut self) -> Result<Option<(Record, usize)>> {
        debug_assert!(!self.held);
        let avail = &self.buf[self.rd..self.wr];
        if avail.is_empty() {
            return Ok(None);
        }
        if !self.seen_first {
            // A TLS server's first byte is a handshake, alert or (middlebox compatibility)
            // change_cipher_spec record type; anything else (e.g. "HTTP/1.1 400") is not
            // TLS at all.
            if !matches!(avail[0], HANDSHAKE | ALERT | CHANGE_CIPHER_SPEC) {
                return Err(Error::NotTls);
            }
            self.seen_first = true;
        }
        if avail.len() < HEADER {
            return Ok(None);
        }
        let typ = avail[0];
        // legacy_record_version is ignored for all purposes (section 5.1).
        let len = u16::from_be_bytes([avail[3], avail[4]]) as usize;
        let limit = if self.key.is_some() {
            MAX_CIPHERTEXT
        } else {
            MAX_PLAINTEXT
        };
        if len > limit {
            return Err(Error::proto(alert::RECORD_OVERFLOW, "record too long"));
        }
        if avail.len() < HEADER + len {
            return Ok(None);
        }
        let start = self.rd + HEADER;
        let raw_end = start + len;
        self.rd = raw_end;
        if !matches!(
            typ,
            CHANGE_CIPHER_SPEC | ALERT | HANDSHAKE | APPLICATION_DATA
        ) {
            return Err(Error::unexpected("unknown record type"));
        }
        let Some(key) = self.key.as_mut() else {
            return Ok(Some((
                Record {
                    typ,
                    start,
                    end: raw_end,
                    protected: false,
                },
                raw_end,
            )));
        };
        // Under protection only application_data records carry data; an unprotected
        // ChangeCipherSpec is the caller's to judge (middlebox compatibility).
        if typ != APPLICATION_DATA {
            return Ok(Some((
                Record {
                    typ,
                    start,
                    end: raw_end,
                    protected: false,
                },
                raw_end,
            )));
        }
        if len < TAG + 1 {
            return Err(Error::decode("protected record too short"));
        }
        // TLSInnerPlaintext (content, type, padding) is at most 2^14 + 1 bytes (5.4).
        if len - TAG > MAX_PLAINTEXT + 1 {
            return Err(Error::proto(
                alert::RECORD_OVERFLOW,
                "inner plaintext too long",
            ));
        }
        let mut aad = [0u8; HEADER];
        aad.copy_from_slice(&self.buf[start - HEADER..start]);
        let (body, tag) = self.buf[start..raw_end].split_at_mut(len - TAG);
        let tag: &[u8; TAG] = (&*tag)
            .try_into()
            .map_err(|_| Error::Internal("tag length"))?;
        key.open(&aad, body, tag)?;
        // TLSInnerPlaintext: content || type || zeros. The type is the last non-zero byte.
        let Some(t) = body.iter().rposition(|&b| b != 0) else {
            return Err(Error::unexpected("protected record without a content type"));
        };
        // t <= len - TAG - 1 <= MAX_PLAINTEXT by the inner-plaintext check above.
        debug_assert!(t <= MAX_PLAINTEXT);
        let inner = body[t];
        Ok(Some((
            Record {
                typ: inner,
                start,
                end: start + t,
                protected: true,
            },
            raw_end,
        )))
    }
}

pub(crate) struct RecordOut {
    pub out: Vec<u8>,
    pub key: Option<Sealer>,
    /// Version written in the header of unprotected records: 0x0301 for the first
    /// ClientHello (as RFC 8446 section 5.1 permits, for old middleboxes), else 0x0303.
    pub plain_version: u16,
    /// Tests: a protected record's buffer moved after its plaintext was copied in, before it
    /// was sealed (the plaintext left in the freed block).
    #[cfg(test)]
    pub moved_before_seal: bool,
    /// Tests: ... or at all before the record was complete.
    #[cfg(test)]
    pub moved_after_copy: bool,
}

impl RecordOut {
    pub fn new() -> RecordOut {
        RecordOut {
            out: Vec::new(),
            key: None,
            plain_version: 0x0301,
            #[cfg(test)]
            moved_before_seal: false,
            #[cfg(test)]
            moved_after_copy: false,
        }
    }

    /// Appends `data` as records of type `typ` (protected if a key is in place).
    pub fn push(&mut self, typ: u8, mut data: &[u8]) -> Result<()> {
        loop {
            let n = data.len().min(MAX_PLAINTEXT);
            let (chunk, rest) = data.split_at(n);
            self.push_one(typ, chunk)?;
            data = rest;
            if data.is_empty() {
                return Ok(());
            }
        }
    }

    fn push_one(&mut self, typ: u8, chunk: &[u8]) -> Result<()> {
        let Some(key) = self.key.as_mut() else {
            let v = self.plain_version.to_be_bytes();
            let l = (chunk.len() as u16).to_be_bytes();
            self.out.extend_from_slice(&[typ, v[0], v[1], l[0], l[1]]);
            self.out.extend_from_slice(chunk);
            return Ok(());
        };
        let len = chunk.len() + 1 + TAG;
        let l = (len as u16).to_be_bytes();
        let header = [APPLICATION_DATA, 0x03, 0x03, l[0], l[1]];
        let at = self.out.len();
        // The whole record before any plaintext: no reallocation until it is sealed. A block
        // that is about to be freed by growing, and the block's spare capacity afterwards,
        // may hold stale bytes of earlier secrets (the allocator hands blocks out unscrubbed):
        // they are cleared too.
        if self.out.capacity() - at < HEADER + len {
            scrub_spare(&mut self.out);
        }
        self.out.reserve(HEADER + len);
        self.out.extend_from_slice(&header);
        self.out.extend_from_slice(chunk);
        #[cfg(test)]
        let copied_at = self.out.as_ptr();
        self.out.push(typ);
        #[cfg(test)]
        {
            self.moved_before_seal |= copied_at != self.out.as_ptr();
        }
        let r = match key.seal(&header, &mut self.out[at + HEADER..]) {
            Ok(tag) => {
                self.out.extend_from_slice(tag.as_bytes());
                Ok(())
            }
            Err(e) => {
                // Never leave plaintext in the output, nor in its spare capacity.
                self.out[at..].zeroize();
                self.out.truncate(at);
                Err(e)
            }
        };
        #[cfg(test)]
        {
            self.moved_after_copy |= copied_at != self.out.as_ptr();
        }
        scrub_spare(&mut self.out);
        r
    }
}

/// Overwrites the spare capacity of `v` (after its length) with zeros.
fn scrub_spare(v: &mut Vec<u8>) {
    for b in v.spare_capacity_mut() {
        b.write(0);
    }
}
