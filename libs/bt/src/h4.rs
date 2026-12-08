//! HCI UART Transport Layer (H4) framing and streaming decoder.
//!
//! Reference: Bluetooth Core Specification v5.4, Vol 4, Part A, Section 2 (Protocol)
//! and Vol 4, Part E, Section 5.4 (Exchange of HCI-specific Information).
//!
//! Every H4 frame consists of a 1-byte packet indicator followed by an HCI packet whose
//! fixed-size header declares its payload length:
//! - `0x01` Command: 3-byte header (`opcode: u16`, `param_len: u8`), payload `0..=255`
//! - `0x02` ACL Data: 4-byte header (`handle_flags: u16`, `data_len: u16`), payload bounded
//! - `0x03` SCO Data: 3-byte header (`handle_flags: u16`, `data_len: u8`), payload `0..=255`
//! - `0x04` Event: 2-byte header (`event_code: u8`, `param_len: u8`), payload `0..=255`

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use crate::Error;

/// Default upper bound for an HCI ACL data payload accepted by [`H4Decoder`].
pub const DEFAULT_MAX_ACL_LEN: usize = 1024;

/// Hard ceiling for `max_acl_len` to guarantee bounded memory use even with custom limits.
pub const HARD_MAX_ACL_LEN: usize = 4096;

/// Maximum queued complete frames kept inside [`H4Decoder`] before oldest-free rejection.
pub const MAX_QUEUED_FRAMES: usize = 64;

/// H4 UART packet indicator byte (Bluetooth Core Spec v5.4, Vol 4, Part A, Sec 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PacketType {
    /// HCI Command packet (`0x01`, Host -> Controller).
    Command = 0x01,
    /// HCI ACL Data packet (`0x02`, Bidirectional).
    Acl = 0x02,
    /// HCI Synchronous (SCO) Data packet (`0x03`, Bidirectional).
    Sco = 0x03,
    /// HCI Event packet (`0x04`, Controller -> Host).
    Event = 0x04,
}

impl PacketType {
    /// Converts a wire indicator byte into a [`PacketType`].
    pub const fn from_byte(b: u8) -> Option<Self> {
        match b {
            0x01 => Some(Self::Command),
            0x02 => Some(Self::Acl),
            0x03 => Some(Self::Sco),
            0x04 => Some(Self::Event),
            _ => None,
        }
    }

    /// Fixed header length in bytes (excluding the 1-byte H4 packet indicator).
    ///
    /// Reference: Vol 4, Part E, Sec 5.4.1–5.4.4.
    pub const fn header_len(self) -> usize {
        match self {
            Self::Command => 3,
            Self::Acl => 4,
            Self::Sco => 3,
            Self::Event => 2,
        }
    }
}

/// A framed HCI packet without its leading H4 indicator byte.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct H4Frame {
    pub packet_type: PacketType,
    /// Complete HCI packet bytes (header + payload, without the leading H4 indicator).
    pub payload: Vec<u8>,
}

/// Encodes an HCI packet with its leading H4 indicator byte into `out`.
///
/// Validates that `hci_packet` matches the H4 header and declared payload length.
pub fn encode_frame(
    packet_type: PacketType,
    hci_packet: &[u8],
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    let hdr_len = packet_type.header_len();
    if hci_packet.len() < hdr_len {
        return Err(Error::BufferTooShort);
    }
    let declared = declared_payload_len(packet_type, &hci_packet[..hdr_len]);
    if declared > HARD_MAX_ACL_LEN || hdr_len + declared != hci_packet.len() {
        return Err(Error::InvalidLength);
    }
    out.reserve(1 + hci_packet.len());
    out.push(packet_type as u8);
    out.extend_from_slice(hci_packet);
    Ok(())
}

/// Convenience helper returning an owned H4-framed byte vector.
pub fn frame_bytes(packet_type: PacketType, hci_packet: &[u8]) -> Result<Vec<u8>, Error> {
    let mut out = Vec::with_capacity(1 + hci_packet.len());
    encode_frame(packet_type, hci_packet, &mut out)?;
    Ok(out)
}

fn declared_payload_len(packet_type: PacketType, header: &[u8]) -> usize {
    match packet_type {
        // Vol 4, Part E, Sec 5.4.1: Parameter Total Length at offset 2 (1 octet)
        PacketType::Command => header[2] as usize,
        // Vol 4, Part E, Sec 5.4.2: Data Total Length at offsets 2..4 (u16 LE)
        PacketType::Acl => u16::from_le_bytes([header[2], header[3]]) as usize,
        // Vol 4, Part E, Sec 5.4.3: Data Total Length at offset 2 (1 octet)
        PacketType::Sco => header[2] as usize,
        // Vol 4, Part E, Sec 5.4.4: Parameter Total Length at offset 1 (1 octet)
        PacketType::Event => header[1] as usize,
    }
}

/// Diagnostic counters maintained by [`H4Decoder`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DecoderStats {
    /// Bytes discarded while hunting for a valid H4 indicator or after a bogus length.
    pub dropped_bytes: u64,
    /// Frames rejected because their declared length exceeded the configured bound.
    pub length_errors: u64,
    /// Complete frames dropped because the internal output queue reached [`MAX_QUEUED_FRAMES`].
    pub queue_overflows: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Waiting for a valid packet indicator byte (`0x01..=0x04`).
    Idle,
    /// Collecting the fixed-size HCI header for `packet_type`.
    Header { packet_type: PacketType },
    /// Collecting the remaining payload bytes until `buf.len() == expected_total`.
    Payload {
        packet_type: PacketType,
        expected_total: usize,
    },
}

/// Streaming H4 UART decoder with bounded buffers and resynchronization on garbage.
///
/// Unrecognized indicator bytes are discarded while idle. If a spurious indicator byte in
/// line noise is followed by a header whose declared payload length exceeds `max_acl_len`
/// (for ACL packets) or fails structural bounds, the decoder counts a length error, drops
/// the bogus indicator byte, and replays the collected header bytes so a valid packet
/// starting inside those bytes is not missed.
#[derive(Debug)]
pub struct H4Decoder {
    state: State,
    max_acl_len: usize,
    buf: Vec<u8>,
    ready: VecDeque<H4Frame>,
    stats: DecoderStats,
}

impl Default for H4Decoder {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_ACL_LEN)
    }
}

impl H4Decoder {
    /// Creates a decoder accepting ACL payloads up to `max_acl_len` (clamped to [`HARD_MAX_ACL_LEN`]).
    pub fn new(max_acl_len: usize) -> Self {
        Self {
            state: State::Idle,
            max_acl_len: max_acl_len.min(HARD_MAX_ACL_LEN),
            buf: Vec::new(),
            ready: VecDeque::new(),
            stats: DecoderStats::default(),
        }
    }

    /// Returns diagnostic counters (dropped bytes, length errors, queue overflows).
    pub fn stats(&self) -> DecoderStats {
        self.stats
    }

    /// Clears partial frame state without resetting stats or already-queued frames.
    pub fn reset_partial(&mut self) {
        self.state = State::Idle;
        self.buf.clear();
    }

    /// Number of complete frames waiting in the output queue.
    pub fn pending_frames(&self) -> usize {
        self.ready.len()
    }

    /// Pops the next complete decoded [`H4Frame`], if any.
    pub fn next_frame(&mut self) -> Option<H4Frame> {
        self.ready.pop_front()
    }

    /// Feeds raw UART bytes into the decoder.
    ///
    /// Complete frames become available via [`next_frame`](Self::next_frame).
    pub fn push(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.push_byte(b);
        }
    }

    fn push_byte(&mut self, b: u8) {
        match self.state {
            State::Idle => {
                if let Some(packet_type) = PacketType::from_byte(b) {
                    self.buf.clear();
                    self.state = State::Header { packet_type };
                } else {
                    self.stats.dropped_bytes = self.stats.dropped_bytes.saturating_add(1);
                }
            }
            State::Header { packet_type } => {
                self.buf.push(b);
                let hdr_len = packet_type.header_len();
                if self.buf.len() == hdr_len {
                    let payload_len = declared_payload_len(packet_type, &self.buf);
                    let max_len = match packet_type {
                        PacketType::Acl => self.max_acl_len,
                        PacketType::Command | PacketType::Sco | PacketType::Event => 255,
                    };
                    if payload_len > max_len {
                        // Bogus header (likely line noise that started with 0x02): count error,
                        // discard the fake indicator byte, and replay header bytes to resync.
                        self.stats.length_errors = self.stats.length_errors.saturating_add(1);
                        self.stats.dropped_bytes = self.stats.dropped_bytes.saturating_add(1);
                        let mut replay = [0u8; 4];
                        let n = self.buf.len().min(replay.len());
                        replay[..n].copy_from_slice(&self.buf[..n]);
                        self.buf.clear();
                        self.state = State::Idle;
                        for &rb in &replay[..n] {
                            self.push_byte(rb);
                        }
                        return;
                    }
                    let expected_total = hdr_len + payload_len;
                    if payload_len == 0 {
                        self.finish_frame(packet_type);
                    } else {
                        self.state = State::Payload {
                            packet_type,
                            expected_total,
                        };
                    }
                }
            }
            State::Payload {
                packet_type,
                expected_total,
            } => {
                self.buf.push(b);
                if self.buf.len() == expected_total {
                    self.finish_frame(packet_type);
                }
            }
        }
    }

    fn finish_frame(&mut self, packet_type: PacketType) {
        let payload = core::mem::take(&mut self.buf);
        self.state = State::Idle;
        if self.ready.len() >= MAX_QUEUED_FRAMES {
            self.stats.queue_overflows = self.stats.queue_overflows.saturating_add(1);
            return;
        }
        self.ready.push_back(H4Frame {
            packet_type,
            payload,
        });
    }
}
