//! The binary packet protocol (RFC 4253 section 6) with `chacha20-poly1305@openssh.com`.
//!
//! [`Receiver`] owns one fixed buffer the glue reads the socket into ([`Receiver::space`]),
//! holding at most one packet beyond what was processed: a peer cannot make it grow. Each
//! packet's length is checked against the current maximum before anything waits for its body,
//! the tag is checked over the whole ciphertext before anything is decrypted, and a bad tag is
//! final ([`Error::Mac`]). [`Sender`] appends finished packets to an output buffer the glue
//! drains. Padding is zero: under this cipher it is encrypted like the payload, so its contents
//! carry nothing (and no random-number call is spent per packet).
//!
//! Sequence numbers count every packet; with strict key exchange (always, here) they restart at
//! zero after each `NEWKEYS` ([`Receiver::switch_key`], [`Sender::switch_key`]).
//!
//! Keys live in two boxed cipher slots per direction, allocated unkeyed with the [`Receiver`]
//! or [`Sender`]: the current one and the next one. A key exchange writes the derived key
//! straight into the next slot ([`Receiver::stage_key`]); `NEWKEYS` swaps the two boxes (the
//! pointers, not the keys) and erases the old key. So a direction key exists in one heap
//! place only, however the [`crate::Server`] holding the transport moves. A sequence number
//! that would wrap ends the connection: the rekey limits ([`crate::Limits`]) start a new key
//! exchange long before.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;
use core::ops::Range;

use vibe_crypto::aead::ChaCha20Poly1305OpenSsh;

use crate::error::{Error, Result};

/// Cipher block size the packet length is aligned to.
const BLOCK: usize = 8;
const TAG: usize = 16;
/// Largest `packet_length` ever accepted (RFC 4253 section 6.1: 35000 bytes in all is what
/// every implementation must handle; channel packets are bounded by the 32 KiB maximum this
/// server advertises).
pub const MAX_PACKET: usize = 35000;
/// Largest `packet_length` before authentication.
pub const MAX_PACKET_PREAUTH: usize = 16 * 1024;
/// The longest identification line (RFC 4253 section 4.2: 255 bytes with CR LF).
const MAX_LINE: usize = 255;

/// Traffic under the current keys, for the rekey limits.
#[derive(Clone, Copy, Debug, Default)]
pub struct Counters {
    pub packets: u64,
    pub bytes: u64,
}

impl Default for Receiver {
    fn default() -> Self {
        Self::new()
    }
}

pub struct Receiver {
    pub(crate) buf: Box<[u8]>,
    /// Unprocessed bytes are `buf[rd..wr]`.
    rd: usize,
    wr: usize,
    /// Where `rd` moves when the packet handed out last is released.
    release_to: usize,
    /// Decrypted length of the packet at `rd`, once known.
    cur_len: Option<usize>,
    seq: u32,
    /// The current key (unkeyed: clear text) and the next one, staged by a key exchange.
    key: Box<ChaCha20Poly1305OpenSsh>,
    next: Box<ChaCha20Poly1305OpenSsh>,
    max_len: usize,
    pub counters: Counters,
}

impl Receiver {
    pub fn new() -> Receiver {
        Receiver {
            buf: vec![0u8; 4 + MAX_PACKET + TAG].into_boxed_slice(),
            rd: 0,
            wr: 0,
            release_to: 0,
            cur_len: None,
            seq: 0,
            key: Box::new(ChaCha20Poly1305OpenSsh::unkeyed()),
            next: Box::new(ChaCha20Poly1305OpenSsh::unkeyed()),
            max_len: MAX_PACKET_PREAUTH,
            counters: Counters::default(),
        }
    }

    /// Where the next bytes from the socket go (empty while a whole packet waits to be
    /// processed, or after an error).
    pub fn space(&mut self) -> &mut [u8] {
        self.release();
        if self.rd > 0 {
            self.buf.copy_within(self.rd..self.wr, 0);
            self.wr -= self.rd;
            self.rd = 0;
            self.release_to = 0;
        }
        let need = match self.cur_len {
            Some(l) => 4 + l + if self.key.is_keyed() { TAG } else { 0 },
            None => self.buf.len(),
        };
        let end = need.min(self.buf.len());
        if self.wr >= end {
            return &mut [];
        }
        &mut self.buf[self.wr..end]
    }

    /// `n` bytes were written at the start of [`Receiver::space`].
    pub fn filled(&mut self, n: usize) {
        self.wr = (self.wr + n).min(self.buf.len());
    }

    /// Bytes received and not processed yet.
    pub fn buffered(&self) -> usize {
        self.wr - self.release_to.max(self.rd)
    }

    pub fn release(&mut self) {
        if self.release_to > self.rd {
            self.rd = self.release_to;
        }
        if self.rd == self.wr {
            self.rd = 0;
            self.wr = 0;
            self.release_to = 0;
        }
    }

    pub fn set_max_len(&mut self, n: usize) {
        self.max_len = n.min(MAX_PACKET);
    }

    /// The peer's identification line (without CR LF), before any packet.
    pub fn line(&mut self) -> Result<Option<Range<usize>>> {
        self.release();
        let data = &self.buf[self.rd..self.wr];
        let Some(nl) = data.iter().position(|&b| b == b'\n') else {
            if data.len() >= MAX_LINE {
                return Err(Error::Protocol {
                    reason: crate::error::reason::PROTOCOL_VERSION_NOT_SUPPORTED,
                    what: "identification line too long",
                });
            }
            return Ok(None);
        };
        if nl + 1 > MAX_LINE {
            return Err(Error::Protocol {
                reason: crate::error::reason::PROTOCOL_VERSION_NOT_SUPPORTED,
                what: "identification line too long",
            });
        }
        let end = if nl > 0 && data[nl - 1] == b'\r' {
            nl - 1
        } else {
            nl
        };
        let r = self.rd..self.rd + end;
        self.release_to = self.rd + nl + 1;
        Ok(Some(r))
    }

    /// The next complete packet: its payload's range in `buf`, valid until the next call or
    /// [`Receiver::space`]. `None` until enough bytes have arrived.
    pub fn next_packet(&mut self) -> Result<Option<Range<usize>>> {
        self.release();
        let avail = self.wr - self.rd;
        let len = match self.cur_len {
            Some(l) => l,
            None => {
                if avail < 4 {
                    return Ok(None);
                }
                let head: [u8; 4] = self.buf[self.rd..self.rd + 4].try_into().unwrap();
                let encrypted = self.key.is_keyed();
                let l = if encrypted {
                    self.key
                        .decrypt_length(self.seq, &head)
                        .map_err(|_| Error::Mac)?
                } else {
                    u32::from_be_bytes(head)
                } as usize;
                // With an AEAD the length field is outside the alignment (OpenSSH's rule
                // for this cipher); in the clear the whole packet is aligned.
                let aligned = if encrypted { l } else { l + 4 };
                if l > self.max_len {
                    return Err(Error::proto("packet too large"));
                }
                if l < 8 || aligned % BLOCK != 0 {
                    return Err(Error::proto("bad packet length"));
                }
                self.cur_len = Some(l);
                l
            }
        };
        let encrypted = self.key.is_keyed();
        let tag = if encrypted { TAG } else { 0 };
        let total = 4 + len + tag;
        if avail < total {
            return Ok(None);
        }
        let start = self.rd;
        if encrypted {
            let (packet, rest) = self.buf[start..start + total].split_at_mut(4 + len);
            let tag: &[u8; 16] = (&rest[..TAG]).try_into().unwrap();
            self.key
                .open_in_place(self.seq, packet, tag)
                .map_err(|_| Error::Mac)?;
        }
        self.cur_len = None;
        self.release_to = start + total;
        self.seq = self
            .seq
            .checked_add(1)
            .ok_or(Error::proto("sequence number wrapped"))?;
        self.counters.packets += 1;
        self.counters.bytes += total as u64;
        let pad = self.buf[start + 4] as usize;
        if pad < 4 || pad + 1 >= len {
            return Err(Error::proto("bad padding length"));
        }
        Ok(Some(start + 5..start + 4 + len - pad))
    }

    /// Writes the next key (a key exchange's result) into its slot; [`Receiver::switch_key`]
    /// takes it into use.
    pub fn stage_key(&mut self, key: &[u8; 64]) {
        self.next.set_key(key);
    }

    /// Takes the staged key into use after the peer's NEWKEYS (sequence numbers restart:
    /// strict KEX) and erases the previous one. Fails if nothing was staged.
    pub fn switch_key(&mut self) -> Result<()> {
        if !self.next.is_keyed() {
            return Err(Error::kex("no key staged"));
        }
        core::mem::swap(&mut self.key, &mut self.next);
        self.next.clear();
        self.seq = 0;
        self.counters = Counters::default();
        Ok(())
    }

    /// Stages `key` and takes it into use at once (tests).
    #[cfg(test)]
    pub(crate) fn set_key(&mut self, key: &[u8; 64]) {
        self.stage_key(key);
        self.switch_key().unwrap();
    }

    pub fn encrypted(&self) -> bool {
        self.key.is_keyed()
    }

    /// A key is staged (testing: after a switch, the freed slot must hold none).
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn has_staged_key(&self) -> bool {
        self.next.is_keyed()
    }

    #[cfg(test)]
    pub(crate) fn set_seq(&mut self, seq: u32) {
        self.seq = seq;
    }

    pub fn seq(&self) -> u32 {
        self.seq
    }
}

impl Default for Sender {
    fn default() -> Self {
        Self::new()
    }
}

pub struct Sender {
    out: Vec<u8>,
    /// Bytes before this were handed to the socket.
    pos: usize,
    seq: u32,
    /// A send failed: nothing more is sealed (a nonce is never used twice, a packet never
    /// skipped).
    failed: bool,
    /// The current key (unkeyed: clear text) and the next one, staged by a key exchange.
    key: Box<ChaCha20Poly1305OpenSsh>,
    next: Box<ChaCha20Poly1305OpenSsh>,
    pub counters: Counters,
}

impl Sender {
    pub fn new() -> Sender {
        Sender {
            out: Vec::new(),
            pos: 0,
            seq: 0,
            failed: false,
            key: Box::new(ChaCha20Poly1305OpenSsh::unkeyed()),
            next: Box::new(ChaCha20Poly1305OpenSsh::unkeyed()),
            counters: Counters::default(),
        }
    }

    /// Raw bytes (the identification line).
    pub fn raw(&mut self, b: &[u8]) {
        self.out.extend_from_slice(b);
    }

    /// One packet whose payload is the concatenation of `parts`. Any failure is permanent:
    /// the packet is not queued and every later call fails too.
    pub fn send(&mut self, parts: &[&[u8]]) -> Result<()> {
        if self.failed {
            return Err(Error::Closed("sender failed earlier"));
        }
        // The sequence number this packet uses must have a successor: the last one is never
        // used, so a nonce cannot repeat even if a caller ignored an error.
        let Some(next) = self.seq.checked_add(1) else {
            self.failed = true;
            return Err(Error::Closed("sequence number would wrap"));
        };
        let payload: usize = parts.iter().map(|p| p.len()).sum();
        let encrypted = self.key.is_keyed();
        let aligned = if encrypted { 1 } else { 5 } + payload;
        let mut pad = BLOCK - aligned % BLOCK;
        if pad < 4 {
            pad += BLOCK;
        }
        let len = 1 + payload + pad;
        let at = self.out.len();
        self.out.reserve(4 + len + TAG);
        self.out.extend_from_slice(&(len as u32).to_be_bytes());
        self.out.push(pad as u8);
        for p in parts {
            self.out.extend_from_slice(p);
        }
        self.out.resize(at + 4 + len, 0);
        if encrypted {
            match self.key.seal_in_place(self.seq, &mut self.out[at..]) {
                Ok(tag) => self.out.extend_from_slice(tag.as_bytes()),
                Err(_) => {
                    self.out.truncate(at);
                    self.failed = true;
                    return Err(Error::Closed("packet encryption failed"));
                }
            }
        }
        self.seq = next;
        self.counters.packets += 1;
        self.counters.bytes += (self.out.len() - at) as u64;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn set_seq(&mut self, seq: u32) {
        self.seq = seq;
    }

    /// Writes the next key (a key exchange's result) into its slot; [`Sender::switch_key`]
    /// takes it into use.
    pub fn stage_key(&mut self, key: &[u8; 64]) {
        self.next.set_key(key);
    }

    /// Takes the staged key into use right after sending NEWKEYS (sequence numbers restart:
    /// strict KEX) and erases the previous one. Fails if nothing was staged.
    pub fn switch_key(&mut self) -> Result<()> {
        if !self.next.is_keyed() {
            return Err(Error::kex("no key staged"));
        }
        core::mem::swap(&mut self.key, &mut self.next);
        self.next.clear();
        self.seq = 0;
        self.counters = Counters::default();
        Ok(())
    }

    /// Stages `key` and takes it into use at once (tests).
    #[cfg(test)]
    pub(crate) fn set_key(&mut self, key: &[u8; 64]) {
        self.stage_key(key);
        self.switch_key().unwrap();
    }

    pub fn encrypted(&self) -> bool {
        self.key.is_keyed()
    }

    /// A key is staged (testing: after a switch, the freed slot must hold none).
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn has_staged_key(&self) -> bool {
        self.next.is_keyed()
    }

    /// Bytes waiting for the socket.
    pub fn pending(&self) -> &[u8] {
        &self.out[self.pos..]
    }

    pub fn pending_len(&self) -> usize {
        self.out.len() - self.pos
    }

    /// `n` bytes of [`Sender::pending`] went out.
    pub fn sent(&mut self, n: usize) {
        self.pos = (self.pos + n).min(self.out.len());
        if self.pos == self.out.len() {
            self.out.clear();
            self.pos = 0;
        } else if self.pos >= 64 * 1024 && self.pos * 2 >= self.out.len() {
            self.out.drain(..self.pos);
            self.pos = 0;
        }
    }

    /// Drops everything not sent yet (the connection is going away).
    pub fn discard(&mut self) {
        self.out.clear();
        self.pos = 0;
    }

    /// Frees memory held by a buffer that grew during a burst.
    pub fn shrink(&mut self) {
        if self.out.is_empty() && self.out.capacity() > 128 * 1024 {
            self.out = Vec::new();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// The crypto crate's `chacha20-poly1305@openssh.com` vectors (key, sequence number,
    /// plaintext packet, ciphertext || tag) through the receiver: the tag authenticates at
    /// the right sequence number and nowhere else, and a flipped bit anywhere is a MAC
    /// failure (never a decrypted packet).
    #[test]
    fn crypto_crate_vectors_through_the_receiver() {
        let text = include_str!("../../crypto/tests/vectors/oracle/vectors.txt");
        let mut n = 0;
        for line in text
            .lines()
            .filter(|l| l.starts_with("openssh_chachapoly "))
        {
            let f: Vec<&str> = line.split_whitespace().collect();
            let key: [u8; 64] = hex(f[1]).try_into().unwrap();
            let seq = u32::from_str_radix(f[2], 16).unwrap();
            let plain = hex(f[3]);
            let ct = hex(f[4]);
            let len = u32::from_be_bytes(plain[..4].try_into().unwrap()) as usize;
            if len < 8 || !len.is_multiple_of(8) || len > MAX_PACKET_PREAUTH {
                continue;
            }
            let run = |seq_rx: u32, ct: &[u8]| {
                let mut r = Receiver::new();
                r.set_key(&key);
                r.set_seq(seq_rx);
                let sp = r.space();
                sp[..ct.len()].copy_from_slice(ct);
                r.filled(ct.len());
                let res = r.next_packet().map(|o| o.map(|rg| r.buf[rg].to_vec()));
                (res, r.buf[..4 + len].to_vec())
            };
            let (res, buf) = run(seq, &ct);
            // Authenticated: decrypted in place to the vector's plaintext (the vectors are
            // not all valid SSH packets, so padding may then be refused).
            assert_ne!(res.as_ref().err(), Some(&Error::Mac), "{line}");
            assert_eq!(buf, plain);
            if let Ok(Some(payload)) = res {
                let pad = plain[4] as usize;
                assert_eq!(payload, &plain[5..4 + len - pad]);
            }
            let (res, _) = run(seq.wrapping_add(1), &ct);
            assert!(res.is_err(), "wrong sequence number accepted");
            for bit in [0, 4 * 8, ct.len() * 8 - 1] {
                let mut bad = ct.clone();
                bad[bit / 8] ^= 1 << (bit % 8);
                let (res, buf) = run(seq, &bad);
                assert!(res.is_err());
                if res == Err(Error::Mac) {
                    assert_eq!(
                        &buf[4..],
                        &bad[4..4 + len],
                        "nothing decrypted on a bad tag"
                    );
                }
            }
            n += 1;
        }
        assert!(n >= 5, "{n} usable vectors");
    }

    /// The reviewer's proof of concept, inverted: at the end of the sequence space the
    /// sender refuses (queues nothing) and stays refused, so no nonce is ever reused.
    #[test]
    fn sender_never_reuses_a_nonce_at_wrap() {
        let mut tx = Sender::new();
        tx.set_key(&[0x42; 64]);
        tx.seq = u32::MAX - 1;
        tx.send(&[&[0xaa; 40]]).unwrap();
        let first = tx.pending().len();
        assert!(tx.send(&[&[0x55; 40]]).is_err());
        assert!(tx.send(&[&[0x55; 40]]).is_err());
        assert_eq!(
            tx.pending().len(),
            first,
            "nothing queued after the failure"
        );
        assert_eq!(tx.seq, u32::MAX);
    }

    /// Keys are staged then switched: a switch needs a staged key, and erases the key it
    /// replaces (the slot it leaves is unkeyed), in both directions.
    #[test]
    fn switching_keys_needs_a_staged_key_and_erases_the_old_one() {
        let mut tx = Sender::new();
        let mut rx = Receiver::new();
        assert!(tx.switch_key().is_err() && rx.switch_key().is_err());
        for k in [[1u8; 64], [2u8; 64]] {
            tx.stage_key(&k);
            rx.stage_key(&k);
            assert!(tx.next.is_keyed() && rx.next.is_keyed());
            tx.switch_key().unwrap();
            rx.switch_key().unwrap();
            assert!(tx.encrypted() && rx.encrypted());
            assert!(!tx.next.is_keyed() && !rx.next.is_keyed(), "old key erased");
            assert!(tx.switch_key().is_err() && rx.switch_key().is_err());
        }
        // The second key is the one in use.
        tx.send(&[b"hello"]).unwrap();
        let wire = tx.pending().to_vec();
        let sp = rx.space();
        sp[..wire.len()].copy_from_slice(&wire);
        rx.filled(wire.len());
        let r = rx.next_packet().unwrap().unwrap();
        assert_eq!(&rx.buf[r], b"hello");
    }

    #[test]
    fn sender_receiver_round_trip_at_every_size() {
        let key = [0x42u8; 64];
        let mut tx = Sender::new();
        let mut rx = Receiver::new();
        rx.set_max_len(MAX_PACKET);
        tx.set_key(&key);
        rx.set_key(&key);
        for n in 1..300usize {
            let payload: Vec<u8> = (0..n).map(|i| (i * 13 + n) as u8).collect();
            tx.send(&[&payload[..n / 2], &payload[n / 2..]]).unwrap();
            let wire = tx.pending().to_vec();
            tx.sent(wire.len());
            // Delivered one byte at a time.
            let mut got = None;
            for b in &wire {
                let sp = rx.space();
                assert!(!sp.is_empty());
                sp[0] = *b;
                rx.filled(1);
                if let Some(r) = rx.next_packet().unwrap() {
                    got = Some(rx.buf[r].to_vec());
                }
            }
            assert_eq!(got.unwrap(), payload);
            assert_eq!((wire.len() - 4 - 16) % 8, 0);
        }
        // Clear text: whole packet aligned.
        let mut tx = Sender::new();
        tx.send(&[b"abc"]).unwrap();
        assert_eq!(tx.pending().len() % 8, 0);
    }
}
