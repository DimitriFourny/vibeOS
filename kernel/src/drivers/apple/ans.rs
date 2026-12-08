//! Read-only ANS1 command geometry for the S5L8960X/T7000.
//!
//! Protocol layouts are ported from Hoolock Linux `drivers/block/asp.c` (SPDX: GPL-2.0 OR MIT;
//! MIT side) and Hoolock m1n1 `src/akf.c` (MIT). GPL-only linux-on-iphone6 patches are used only
//! for facts, cited beside the affected policy below. The controller is not activated until a
//! DART DMA mapping API is available; direct physical addresses are not assumed to be safe.

#[path = "akf.rs"]
mod akf;

const COMMAND_HEADER_SIZE: usize = 0x30;
const COMMAND_SLOT_SIZE: usize = 128;
const USER_BLOCK_SIZE: usize = 4096;
const IDENTIFY: u8 = 0x00;
// Keep the iOS installation area immutable (linux-on-iphone6 patch 0036, lines 7–8).
const READ_USER_AREA: u8 = 0x10;
const NO_ENCRYPTION: u16 = 1 << 3;
const DMA_ADDRESS_LIMIT: u64 = 1 << 40;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ProtocolError {
    Truncated,
    InvalidGeometry,
    OutOfRange,
    Unaligned,
    AddressTooLarge,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Geometry {
    pub blocks: u32,
    pub block_size: u32,
}

/// IDENTIFY payload prefix. The source's geometry fields are little-endian at offsets 0 and 4.
pub(super) fn parse_identify(payload: &[u8]) -> Result<Geometry, ProtocolError> {
    if payload.len() < COMMAND_HEADER_SIZE {
        return Err(ProtocolError::Truncated);
    }
    let blocks = u32::from_le_bytes(
        payload[0..4]
            .try_into()
            .map_err(|_| ProtocolError::Truncated)?,
    );
    let block_size = u32::from_le_bytes(
        payload[4..8]
            .try_into()
            .map_err(|_| ProtocolError::Truncated)?,
    );
    let util_formatted = payload[16];
    if blocks == 0 || block_size != USER_BLOCK_SIZE as u32 || util_formatted != 1 {
        return Err(ProtocolError::InvalidGeometry);
    }
    Ok(Geometry { blocks, block_size })
}

/// Encodes the harmless controller IDENTIFY request in its fixed-size command slot.
pub(super) fn encode_identify() -> [u8; COMMAND_SLOT_SIZE] {
    let mut slot = [0; COMMAND_SLOT_SIZE];
    slot[0] = IDENTIFY;
    slot
}

/// Encodes exactly one bounded user-area read into a one-page, physically contiguous bounce page.
pub(super) fn encode_user_read(
    lba: u64,
    geometry: Geometry,
    dma_address: u64,
) -> Result<[u8; COMMAND_SLOT_SIZE], ProtocolError> {
    if geometry.block_size != USER_BLOCK_SIZE as u32 || geometry.blocks == 0 {
        return Err(ProtocolError::InvalidGeometry);
    }
    if lba >= u64::from(geometry.blocks) || lba > u64::from(u32::MAX) {
        return Err(ProtocolError::OutOfRange);
    }
    if !dma_address.is_multiple_of(USER_BLOCK_SIZE as u64) {
        return Err(ProtocolError::Unaligned);
    }
    if dma_address
        .checked_add(USER_BLOCK_SIZE as u64)
        .is_none_or(|end| end > DMA_ADDRESS_LIMIT)
    {
        return Err(ProtocolError::AddressTooLarge);
    }

    let mut slot = [0; COMMAND_SLOT_SIZE];
    slot[0] = READ_USER_AREA;
    slot[2..4].copy_from_slice(&NO_ENCRYPTION.to_le_bytes());
    slot[4..8].copy_from_slice(&(lba as u32).to_le_bytes());
    slot[8..12].copy_from_slice(&1u32.to_le_bytes());
    let page_number =
        u32::try_from(dma_address >> 12).map_err(|_| ProtocolError::AddressTooLarge)?;
    slot[COMMAND_HEADER_SIZE..COMMAND_HEADER_SIZE + 4].copy_from_slice(&page_number.to_le_bytes());
    Ok(slot)
}

#[cfg(target_arch = "aarch64")]
pub fn init() {
    use crate::{bootargs, dtb, info, warn};

    if bootargs::value("ans") != Some("ro") {
        return;
    }
    let fdt = dtb::get();
    let Some(device) = fdt
        .find_compatible("apple,t7000-ans")
        .next()
        .or_else(|| fdt.find_compatible("apple,s5l8960x-ans").next())
    else {
        warn!("apple-ans: ans=ro requested, but no ANS1 node is present");
        return;
    };
    let Some(mailbox) = fdt
        .find_compatible("apple,t7000-akf-mailbox-v1")
        .next()
        .or_else(|| fdt.find_compatible("apple,akf-mailbox-v1").next())
    else {
        warn!("apple-ans: ans=ro requested, but no AKF v1 mailbox is present");
        return;
    };
    let Some((firmware_base, firmware_len)) = preloaded_firmware_region(device) else {
        warn!("apple-ans: preloaded firmware region is absent or empty; no mailbox message sent");
        return;
    };

    info!(
        "apple-ans: ANS1 and AKF v1 discovered; preloaded firmware region {:#x}+{:#x}",
        firmware_base, firmware_len
    );
    let _ = mailbox;
    // `dart::get()` exposes register inspection only; it has no mapping function. Keep the
    // controller untouched until callers can obtain device-visible addresses safely.
    warn!("apple-ans: DART DMA mapping API unavailable; no storage request issued");
}

#[cfg(target_arch = "aarch64")]
fn preloaded_firmware_region(device: crate::dtb::Node<'static>) -> Option<(u64, u64)> {
    let names: alloc::vec::Vec<_> = device.prop_strs("memory-region-names").collect();
    let index = names.iter().position(|name| *name == "firmware")?;
    let phandle = device
        .prop("memory-region")?
        .as_chunks::<4>()
        .0
        .get(index)
        .map(|b| u32::from_be_bytes(*b))?;
    let region = crate::dtb::get().find_phandle(phandle)?;
    region.prop("no-map")?;
    let (base, size) = region.reg().next()?;
    (base != 0 && size != 0).then_some((base, size))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identify(blocks: u32, block_size: u32) -> [u8; COMMAND_HEADER_SIZE] {
        let mut bytes = [0; COMMAND_HEADER_SIZE];
        bytes[0..4].copy_from_slice(&blocks.to_le_bytes());
        bytes[4..8].copy_from_slice(&block_size.to_le_bytes());
        bytes[16] = 1;
        bytes
    }

    #[test]
    fn identify_geometry_is_checked() {
        assert_eq!(
            parse_identify(&identify(0x1000, 4096)),
            Ok(Geometry {
                blocks: 0x1000,
                block_size: 4096
            })
        );
        assert_eq!(
            parse_identify(&identify(0, 4096)),
            Err(ProtocolError::InvalidGeometry)
        );
        assert_eq!(
            parse_identify(&identify(4, 512)),
            Err(ProtocolError::InvalidGeometry)
        );
        assert_eq!(parse_identify(&[0; 12]), Err(ProtocolError::Truncated));
    }

    #[test]
    fn one_block_read_has_bounded_lba_and_dma_page() {
        let geometry = Geometry {
            blocks: 0x100,
            block_size: 4096,
        };
        let slot = encode_user_read(7, geometry, 0x1234_5000).unwrap();
        assert_eq!(slot[0], READ_USER_AREA);
        assert_eq!(u32::from_le_bytes(slot[4..8].try_into().unwrap()), 7);
        assert_eq!(u32::from_le_bytes(slot[8..12].try_into().unwrap()), 1);
        assert_eq!(
            u32::from_le_bytes(
                slot[COMMAND_HEADER_SIZE..COMMAND_HEADER_SIZE + 4]
                    .try_into()
                    .unwrap()
            ),
            0x12345
        );
        assert_eq!(
            encode_user_read(0x100, geometry, 0x1000),
            Err(ProtocolError::OutOfRange)
        );
        assert_eq!(
            encode_user_read(1, geometry, 0x1001),
            Err(ProtocolError::Unaligned)
        );
        assert_eq!(
            encode_user_read(1, geometry, DMA_ADDRESS_LIMIT),
            Err(ProtocolError::AddressTooLarge)
        );
    }

    #[test]
    fn identify_command_is_only_the_read_only_probe() {
        let slot = encode_identify();
        assert_eq!(slot[0], IDENTIFY);
        assert!(slot[1..].iter().all(|byte| *byte == 0));
    }
}
