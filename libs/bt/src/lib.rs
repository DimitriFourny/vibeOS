//! Pure Bluetooth host library for vibeOS (`no_std` + `alloc`, zero dependencies).
//!
//! Designed for the iPhone 6 Broadcom BCM4345B0 controller over UART H4, with no syscalls,
//! no MMIO, and no global state. Callers feed raw UART bytes and monotonic timestamps (`ms`)
//! in and drain encoded UART bytes and high-level host/HID events out.
//!
//! # Modules
//! - [`h4`]: HCI UART Transport Layer (H4) framing and resynchronizing streaming decoder
//!   (Bluetooth Core Spec v5.4, Vol 4, Part A).
//! - [`hci`]: HCI command encoding and event decoding (Vol 4, Part E).
//! - [`hcd`]: Broadcom PatchRAM `.hcd` parser, validator, download state machine, and
//!   vendor baud-rate command encoding.
//! - [`pairing`]: Secure Simple Pairing ("Just Works" and Numeric Comparison) and
//!   [`pairing::LinkKeyStore`] persistence trait.
//! - [`host`]: Host controller state machine (power-on, PatchRAM, inquiry, connection table,
//!   HCI/ACL flow control).
//! - [`l2cap`]: Bounded ACL fragmentation/reassembly, L2CAP Basic mode, and signaling channel
//!   (Vol 3, Part A).
//! - [`hid`]: Classic Bluetooth HID Boot Protocol keyboard/mouse report decoding mapped to
//!   Linux evdev scan codes matching `vibe-wm` and `vibe-abi`.
//! - [`sdp`]: Service Discovery Protocol (SDP) client/server for A2DP Audio Sink/Source.
//! - [`avdtp`]: AVDTP 1.3 signalling state machine, capability negotiation, and RTP framing.
//! - [`sbc`]: A2DP SBC encoder, payload framing, and test-verification decoder.
//! - [`a2dp`]: High-level A2DP Source glue state machine with sample-exact packet pacing.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod a2dp;
pub mod avdtp;
pub mod h4;
pub mod hcd;
pub mod hci;
pub mod hid;
pub mod host;
pub mod l2cap;
pub mod pairing;
pub mod sbc;
pub mod sdp;

use core::fmt;

/// Errors returned by `vibe-bt` parsers, encoders, and state machines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// Input buffer is shorter than required by the protocol structure.
    BufferTooShort,
    /// Declared length or parameter count violates protocol bounds or mismatches remaining bytes.
    InvalidLength,
    /// Packet type, opcode, event code, or field value is invalid or malformed.
    InvalidFormat,
    /// Value exceeds a protocol limit (e.g., 12-bit handle, 255-byte HCI command payload, MTU).
    OutOfRange,
    /// Continuing ACL fragment arrived with no active first fragment for that handle.
    UnexpectedContinuation,
    /// Operation cannot be performed in the current state machine state.
    InvalidState,
    /// Controller did not answer within the configured timeout window.
    Timeout,
    /// Controller returned a non-zero HCI error status code.
    HciStatus(u8),
    /// Fixed-capacity table or queue is full.
    CapacityExceeded,
    /// Requested channel, connection, or module was not found.
    NotFound,
}

/// 48-bit Bluetooth Device Address (`BD_ADDR`), stored in over-the-air little-endian byte order
/// (`bytes[0]` is LSB, `bytes[5]` is MSB; Bluetooth Core Spec v5.4, Vol 2, Part B, Sec 1.2).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct BdAddr(pub [u8; 6]);

impl BdAddr {
    /// All-zero address.
    pub const ZERO: Self = Self([0; 6]);

    /// Creates a `BdAddr` from wire-order (little-endian) bytes.
    pub const fn from_le_bytes(bytes: [u8; 6]) -> Self {
        Self(bytes)
    }

    /// Creates a `BdAddr` from human-readable big-endian octets (`AA:BB:CC:DD:EE:FF`).
    pub const fn from_be_bytes(bytes: [u8; 6]) -> Self {
        Self([bytes[5], bytes[4], bytes[3], bytes[2], bytes[1], bytes[0]])
    }

    /// Returns the wire-order (little-endian) bytes.
    pub const fn to_le_bytes(self) -> [u8; 6] {
        self.0
    }

    /// Returns the human-readable big-endian bytes (`[AA, BB, CC, DD, EE, FF]`).
    pub const fn to_be_bytes(self) -> [u8; 6] {
        let b = self.0;
        [b[5], b[4], b[3], b[2], b[1], b[0]]
    }
}

impl fmt::Debug for BdAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "BdAddr({:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X})",
            self.0[5], self.0[4], self.0[3], self.0[2], self.0[1], self.0[0]
        )
    }
}

impl fmt::Display for BdAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
            self.0[5], self.0[4], self.0[3], self.0[2], self.0[1], self.0[0]
        )
    }
}

pub(crate) fn read_u16_le(buf: &[u8], off: usize) -> Result<u16, Error> {
    let b = buf.get(off..off + 2).ok_or(Error::BufferTooShort)?;
    Ok(u16::from_le_bytes([b[0], b[1]]))
}

pub(crate) fn read_u32_le(buf: &[u8], off: usize) -> Result<u32, Error> {
    let b = buf.get(off..off + 4).ok_or(Error::BufferTooShort)?;
    Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

pub(crate) fn read_addr_le(buf: &[u8], off: usize) -> Result<BdAddr, Error> {
    let b = buf.get(off..off + 6).ok_or(Error::BufferTooShort)?;
    Ok(BdAddr([b[0], b[1], b[2], b[3], b[4], b[5]]))
}
