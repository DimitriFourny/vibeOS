//! Pure library for the Broadcom BCM4345 FullMAC PCIe protocol (phase 1).
//!
//! No syscalls, no MMIO, and no heap allocations on hot paths (`msgbuf`, `ioctl`, `shared`).
//! Heap allocation (`alloc`) is used only for firmware/NVRAM blob preparation.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod chip;
pub mod ioctl;
pub mod join;
pub mod msgbuf;
pub mod nvram;
pub mod scan;
pub mod shared;
pub mod wifi_conf;

/// Errors returned by `vibe-brcm` parsers, encoders, and state machines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// Input or output slice is shorter than required by the protocol structure.
    BufferTooShort,
    /// Declared length or count exceeds buffer or protocol maximums.
    InvalidLength,
    /// Address or offset falls outside valid chip RAM or buffer bounds.
    OutOfBounds,
    /// Protocol or structure version is not supported.
    UnsupportedVersion(u32),
    /// Magic number, signature, or fixed header field mismatch.
    InvalidHeader,
    /// Malformed text or encoding (e.g., NVRAM line without `=`).
    InvalidFormat,
    /// Required backplane core was not found in EROM.
    MissingCore(u16),
    /// Firmware image, NVRAM, and footer exceed available chip RAM.
    FirmwareTooLarge,
    /// Operation exceeded its configured timeout budget.
    Timeout,
    /// State machine stepped in an invalid state (e.g., already finished or failed).
    InvalidState,
    /// Ring buffer has no free slots.
    RingFull,
    /// Ring buffer has no pending items.
    RingEmpty,
    /// Item or entry count exceeds the supported limit.
    TooManyEntries,
    /// WPA3/SAE joins are not attempted: the firmware supplicant for this chip speaks
    /// WPA2-PSK only.
    UnsupportedSecurity,
}

pub(crate) fn read_u16_le(buf: &[u8], offset: usize) -> Result<u16, Error> {
    let bytes = buf.get(offset..offset + 2).ok_or(Error::BufferTooShort)?;
    Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
}

pub(crate) fn read_u32_le(buf: &[u8], offset: usize) -> Result<u32, Error> {
    let bytes = buf.get(offset..offset + 4).ok_or(Error::BufferTooShort)?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

pub(crate) fn read_u64_le(buf: &[u8], offset: usize) -> Result<u64, Error> {
    let bytes = buf.get(offset..offset + 8).ok_or(Error::BufferTooShort)?;
    Ok(u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]))
}

pub(crate) fn read_u16_be(buf: &[u8], offset: usize) -> Result<u16, Error> {
    let bytes = buf.get(offset..offset + 2).ok_or(Error::BufferTooShort)?;
    Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
}

pub(crate) fn read_u32_be(buf: &[u8], offset: usize) -> Result<u32, Error> {
    let bytes = buf.get(offset..offset + 4).ok_or(Error::BufferTooShort)?;
    Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

pub(crate) fn write_u16_le(buf: &mut [u8], offset: usize, val: u16) -> Result<(), Error> {
    let dst = buf
        .get_mut(offset..offset + 2)
        .ok_or(Error::BufferTooShort)?;
    dst.copy_from_slice(&val.to_le_bytes());
    Ok(())
}

pub(crate) fn write_u32_le(buf: &mut [u8], offset: usize, val: u32) -> Result<(), Error> {
    let dst = buf
        .get_mut(offset..offset + 4)
        .ok_or(Error::BufferTooShort)?;
    dst.copy_from_slice(&val.to_le_bytes());
    Ok(())
}

pub(crate) fn write_u64_le(buf: &mut [u8], offset: usize, val: u64) -> Result<(), Error> {
    let dst = buf
        .get_mut(offset..offset + 8)
        .ok_or(Error::BufferTooShort)?;
    dst.copy_from_slice(&val.to_le_bytes());
    Ok(())
}
