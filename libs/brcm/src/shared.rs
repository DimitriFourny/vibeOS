//! PCIe shared-RAM area, ring-info block, and firmware console parsers.
//!
//! Protocol facts (from Linux `brcmfmac/pcie.c`, ISC):
//! - Shared area header begins at `shared_addr` (read from `ram_base + ram_size - 4`).
//! - `flags` low byte (`flags & 0x00FF`) carries the shared protocol version (`5..=7`).
//! - Offsets: `console_addr` at 20, `max_rxbufpost` (u16) at 34, `rx_dataoffset` at 36,
//!   `h2d_mb_data_addr` at 40, `d2h_mb_data_addr` at 44, `ring_info_addr` at 48.
//! - Console header: `buf_addr` at 8, `buf_size` at 12, `write_idx` at 16.
//! - Every non-zero chip RAM pointer is bounds-checked against `[ram_base, ram_base + ram_size)`.

use crate::{Error, read_u16_le, read_u32_le, read_u64_le};

/// Minimum and maximum supported PCIe shared-interface versions.
pub const MIN_SHARED_VERSION: u8 = 5;
pub const MAX_SHARED_VERSION: u8 = 7;

pub const SHARED_VERSION_MASK: u32 = 0x0000_00FF;
pub const SHARED_DMA_INDEX: u32 = 0x0001_0000;
pub const SHARED_DMA_2B_IDX: u32 = 0x0010_0000;

/// Minimum byte length of the PCIe shared-info header (up through `ring_info_addr` + scratch/ringupd).
pub const SHARED_HEADER_MIN_LEN: usize = 52;
/// Minimum byte length of the `brcmf_pcie_dhi_ringinfo` block.
pub const RING_INFO_MIN_LEN: usize = 58;
/// Minimum byte length of the firmware console descriptor (`struct rte_console` subset).
pub const CONSOLE_INFO_MIN_LEN: usize = 20;

/// Parsed PCIe shared-RAM descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SharedInfo {
    pub version: u8,
    pub flags: u32,
    pub trap_addr: u32,
    pub assert_exp_addr: u32,
    pub assert_file_addr: u32,
    pub assert_line: u32,
    pub console_addr: u32,
    pub msgtrace_addr: u32,
    pub fwid: u32,
    pub dma_idx_sz: u8,
    pub max_rxbufpost: u16,
    pub rx_dataoffset: u32,
    pub h2d_mb_data_addr: u32,
    pub d2h_mb_data_addr: u32,
    pub ring_info_addr: u32,
}

impl SharedInfo {
    /// Parses the PCIe shared area from `bytes` and validates all RAM addresses against
    /// `[ram_base, ram_base + ram_size)`.
    pub fn parse(bytes: &[u8], ram_base: u32, ram_size: u32) -> Result<Self, Error> {
        if bytes.len() < SHARED_HEADER_MIN_LEN {
            return Err(Error::BufferTooShort);
        }

        let flags = read_u32_le(bytes, 0)?;
        let version = (flags & SHARED_VERSION_MASK) as u8;
        if !(MIN_SHARED_VERSION..=MAX_SHARED_VERSION).contains(&version) {
            return Err(Error::UnsupportedVersion(u32::from(version)));
        }

        let trap_addr = read_u32_le(bytes, 4)?;
        let assert_exp_addr = read_u32_le(bytes, 8)?;
        let assert_file_addr = read_u32_le(bytes, 12)?;
        let assert_line = read_u32_le(bytes, 16)?;
        let console_addr = read_u32_le(bytes, 20)?;
        let msgtrace_addr = read_u32_le(bytes, 24)?;
        let fwid = read_u32_le(bytes, 28)?;
        let max_rxbufpost = read_u16_le(bytes, 34)?;
        let rx_dataoffset = read_u32_le(bytes, 36)?;
        let h2d_mb_data_addr = read_u32_le(bytes, 40)?;
        let d2h_mb_data_addr = read_u32_le(bytes, 44)?;
        let ring_info_addr = read_u32_le(bytes, 48)?;

        check_ram_ptr_nonzero(trap_addr, ram_base, ram_size)?;
        check_ram_ptr_nonzero(assert_exp_addr, ram_base, ram_size)?;
        check_ram_ptr_nonzero(assert_file_addr, ram_base, ram_size)?;
        check_ram_ptr_nonzero(console_addr, ram_base, ram_size)?;
        check_ram_ptr_nonzero(msgtrace_addr, ram_base, ram_size)?;
        check_ram_ptr_nonzero(h2d_mb_data_addr, ram_base, ram_size)?;
        check_ram_ptr_nonzero(d2h_mb_data_addr, ram_base, ram_size)?;
        // ring_info_addr is mandatory in valid PCIe shared areas.
        check_ram_ptr_required(ring_info_addr, ram_base, ram_size)?;

        let dma_idx_sz = if (flags & SHARED_DMA_2B_IDX) != 0 {
            2
        } else if (flags & SHARED_DMA_INDEX) != 0 {
            4
        } else {
            0
        };

        Ok(Self {
            version,
            flags,
            trap_addr,
            assert_exp_addr,
            assert_file_addr,
            assert_line,
            console_addr,
            msgtrace_addr,
            fwid,
            dma_idx_sz,
            max_rxbufpost,
            rx_dataoffset,
            h2d_mb_data_addr,
            d2h_mb_data_addr,
            ring_info_addr,
        })
    }
}

/// Parsed `brcmf_pcie_dhi_ringinfo` structure located at [`SharedInfo::ring_info_addr`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RingInfo {
    pub ringmem_ptr: u32,
    pub h2d_w_idx_ptr: u32,
    pub h2d_r_idx_ptr: u32,
    pub d2h_w_idx_ptr: u32,
    pub d2h_r_idx_ptr: u32,
    pub h2d_w_idx_hostaddr: u64,
    pub h2d_r_idx_hostaddr: u64,
    pub d2h_w_idx_hostaddr: u64,
    pub d2h_r_idx_hostaddr: u64,
    pub max_flowrings: u16,
    pub max_submissionrings: u16,
    pub max_completionrings: u16,
}

impl RingInfo {
    /// Parses the ring-info block and bounds-checks every chip RAM pointer against
    /// `[ram_base, ram_base + ram_size)`.
    pub fn parse(bytes: &[u8], ram_base: u32, ram_size: u32) -> Result<Self, Error> {
        if bytes.len() < RING_INFO_MIN_LEN {
            return Err(Error::BufferTooShort);
        }

        let ringmem_ptr = read_u32_le(bytes, 0)?;
        let h2d_w_idx_ptr = read_u32_le(bytes, 4)?;
        let h2d_r_idx_ptr = read_u32_le(bytes, 8)?;
        let d2h_w_idx_ptr = read_u32_le(bytes, 12)?;
        let d2h_r_idx_ptr = read_u32_le(bytes, 16)?;
        let h2d_w_idx_hostaddr = read_u64_le(bytes, 20)?;
        let h2d_r_idx_hostaddr = read_u64_le(bytes, 28)?;
        let d2h_w_idx_hostaddr = read_u64_le(bytes, 36)?;
        let d2h_r_idx_hostaddr = read_u64_le(bytes, 44)?;
        let max_flowrings = read_u16_le(bytes, 52)?;
        let max_submissionrings = read_u16_le(bytes, 54)?;
        let max_completionrings = read_u16_le(bytes, 56)?;

        check_ram_ptr_required(ringmem_ptr, ram_base, ram_size)?;
        check_ram_ptr_nonzero(h2d_w_idx_ptr, ram_base, ram_size)?;
        check_ram_ptr_nonzero(h2d_r_idx_ptr, ram_base, ram_size)?;
        check_ram_ptr_nonzero(d2h_w_idx_ptr, ram_base, ram_size)?;
        check_ram_ptr_nonzero(d2h_r_idx_ptr, ram_base, ram_size)?;

        Ok(Self {
            ringmem_ptr,
            h2d_w_idx_ptr,
            h2d_r_idx_ptr,
            d2h_w_idx_ptr,
            d2h_r_idx_ptr,
            h2d_w_idx_hostaddr,
            h2d_r_idx_hostaddr,
            d2h_w_idx_hostaddr,
            d2h_r_idx_hostaddr,
            max_flowrings,
            max_submissionrings,
            max_completionrings,
        })
    }
}

/// Firmware console circular buffer header located at [`SharedInfo::console_addr`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConsoleInfo {
    pub buf_addr: u32,
    pub buf_size: u32,
    pub write_idx: u32,
}

impl ConsoleInfo {
    /// Parses the console header and bounds-checks the console buffer range against chip RAM.
    pub fn parse(bytes: &[u8], ram_base: u32, ram_size: u32) -> Result<Self, Error> {
        if bytes.len() < CONSOLE_INFO_MIN_LEN {
            return Err(Error::BufferTooShort);
        }

        let buf_addr = read_u32_le(bytes, 8)?;
        let buf_size = read_u32_le(bytes, 12)?;
        let write_idx = read_u32_le(bytes, 16)?;

        if buf_size == 0 || buf_size > ram_size {
            return Err(Error::OutOfBounds);
        }
        check_ram_range(buf_addr, buf_size, ram_base, ram_size)?;
        if write_idx > buf_size {
            return Err(Error::OutOfBounds);
        }

        Ok(Self {
            buf_addr,
            buf_size,
            write_idx,
        })
    }
}

fn check_ram_ptr_nonzero(addr: u32, ram_base: u32, ram_size: u32) -> Result<(), Error> {
    if addr == 0 {
        return Ok(());
    }
    check_ram_ptr_required(addr, ram_base, ram_size)
}

fn check_ram_ptr_required(addr: u32, ram_base: u32, ram_size: u32) -> Result<(), Error> {
    check_ram_range(addr, 4, ram_base, ram_size)
}

fn check_ram_range(addr: u32, len: u32, ram_base: u32, ram_size: u32) -> Result<(), Error> {
    let ram_end = ram_base.checked_add(ram_size).ok_or(Error::OutOfBounds)?;
    let end = addr.checked_add(len).ok_or(Error::OutOfBounds)?;
    if addr < ram_base || end > ram_end {
        return Err(Error::OutOfBounds);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{write_u16_le, write_u32_le, write_u64_le};

    const RAM_BASE: u32 = 0x0019_8000;
    const RAM_SIZE: u32 = 0x000C_8000; // 800 KiB

    fn build_valid_shared(version: u8) -> [u8; SHARED_HEADER_MIN_LEN] {
        let mut buf = [0u8; SHARED_HEADER_MIN_LEN];
        write_u32_le(&mut buf, 0, u32::from(version) | SHARED_DMA_2B_IDX).unwrap();
        write_u32_le(&mut buf, 4, RAM_BASE + 0x100).unwrap(); // trap_addr
        write_u32_le(&mut buf, 20, RAM_BASE + 0x200).unwrap(); // console_addr
        write_u32_le(&mut buf, 28, 0x4345_0001).unwrap(); // fwid
        write_u16_le(&mut buf, 34, 256).unwrap(); // max_rxbufpost
        write_u32_le(&mut buf, 36, 4).unwrap(); // rx_dataoffset
        write_u32_le(&mut buf, 40, RAM_BASE + 0x300).unwrap(); // h2d_mb_data_addr
        write_u32_le(&mut buf, 44, RAM_BASE + 0x304).unwrap(); // d2h_mb_data_addr
        write_u32_le(&mut buf, 48, RAM_BASE + 0x400).unwrap(); // ring_info_addr
        buf
    }

    #[test]
    fn shared_parse_valid_versions() {
        for v in [5u8, 6, 7] {
            let buf = build_valid_shared(v);
            let info = SharedInfo::parse(&buf, RAM_BASE, RAM_SIZE).unwrap();
            assert_eq!(info.version, v);
            assert_eq!(info.dma_idx_sz, 2);
            assert_eq!(info.max_rxbufpost, 256);
            assert_eq!(info.rx_dataoffset, 4);
            assert_eq!(info.h2d_mb_data_addr, RAM_BASE + 0x300);
            assert_eq!(info.d2h_mb_data_addr, RAM_BASE + 0x304);
            assert_eq!(info.ring_info_addr, RAM_BASE + 0x400);
            assert_eq!(info.console_addr, RAM_BASE + 0x200);
        }
    }

    #[test]
    fn shared_rejects_unsupported_version() {
        let mut buf = build_valid_shared(4);
        assert_eq!(
            SharedInfo::parse(&buf, RAM_BASE, RAM_SIZE).unwrap_err(),
            Error::UnsupportedVersion(4)
        );
        write_u32_le(&mut buf, 0, 8).unwrap();
        assert_eq!(
            SharedInfo::parse(&buf, RAM_BASE, RAM_SIZE).unwrap_err(),
            Error::UnsupportedVersion(8)
        );
    }

    #[test]
    fn shared_rejects_out_of_bounds_pointer() {
        let mut buf = build_valid_shared(6);
        write_u32_le(&mut buf, 48, RAM_BASE + RAM_SIZE).unwrap();
        assert_eq!(
            SharedInfo::parse(&buf, RAM_BASE, RAM_SIZE).unwrap_err(),
            Error::OutOfBounds
        );
    }

    #[test]
    fn ring_info_parse_valid_and_bounds_check() {
        let mut buf = [0u8; RING_INFO_MIN_LEN];
        write_u32_le(&mut buf, 0, RAM_BASE + 0x1000).unwrap();
        write_u32_le(&mut buf, 4, RAM_BASE + 0x1100).unwrap();
        write_u32_le(&mut buf, 8, RAM_BASE + 0x1200).unwrap();
        write_u32_le(&mut buf, 12, RAM_BASE + 0x1300).unwrap();
        write_u32_le(&mut buf, 16, RAM_BASE + 0x1400).unwrap();
        write_u64_le(&mut buf, 20, 0x8000_1000).unwrap();
        write_u16_le(&mut buf, 52, 64).unwrap();
        write_u16_le(&mut buf, 54, 66).unwrap();
        write_u16_le(&mut buf, 56, 3).unwrap();

        let ri = RingInfo::parse(&buf, RAM_BASE, RAM_SIZE).unwrap();
        assert_eq!(ri.max_flowrings, 64);
        assert_eq!(ri.max_submissionrings, 66);
        assert_eq!(ri.max_completionrings, 3);
        assert_eq!(ri.h2d_w_idx_hostaddr, 0x8000_1000);

        write_u32_le(&mut buf, 0, RAM_BASE - 4).unwrap();
        assert_eq!(
            RingInfo::parse(&buf, RAM_BASE, RAM_SIZE).unwrap_err(),
            Error::OutOfBounds
        );
    }

    #[test]
    fn console_parse_valid_and_bounds_check() {
        let mut buf = [0u8; CONSOLE_INFO_MIN_LEN];
        write_u32_le(&mut buf, 8, RAM_BASE + 0x2000).unwrap();
        write_u32_le(&mut buf, 12, 2048).unwrap();
        write_u32_le(&mut buf, 16, 120).unwrap();

        let ci = ConsoleInfo::parse(&buf, RAM_BASE, RAM_SIZE).unwrap();
        assert_eq!(ci.buf_addr, RAM_BASE + 0x2000);
        assert_eq!(ci.buf_size, 2048);
        assert_eq!(ci.write_idx, 120);

        // write_idx past buf_size -> OutOfBounds
        write_u32_le(&mut buf, 16, 2049).unwrap();
        assert_eq!(
            ConsoleInfo::parse(&buf, RAM_BASE, RAM_SIZE).unwrap_err(),
            Error::OutOfBounds
        );
    }
}
