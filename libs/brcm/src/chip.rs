//! Broadcom backplane enumeration and BCM4345 ARM CR4 bring-up state machine.
//!
//! Protocol facts (from Linux `brcmfmac/chip.c`, `chipcommon.h`, and `pcie.c`, ISC):
//! - Backplane enumeration starts at `SI_ENUM_BASE = 0x1800_0000` (ChipCommon ID + EROM pointer).
//! - AI (AXI) EROM descriptors describe cores (`0x800` ChipCommon, `0x83E` ARM CR4, `0x83C` PCIe2,
//!   `0x812` D11), their register windows, and their AI wrapper base addresses.
//! - CR4 TCM size is computed by iterating banks `0..n_banks` via `ARMCR4_CAP`, `ARMCR4_BANKIDX`,
//!   and `ARMCR4_BANKINFO`; for BCM4345 (`0x4345`), RAM base is `0x0019_8000`.
//! - Bring-up halts/resets CR4, writes firmware at `ram_base` (and the 4-byte reset vector at
//!   TCM address `0`), writes NVRAM at `ram_base + ram_size - nvram.len()`, optionally writes the
//!   random-seed footer (`BRCMF_RANDOM_SEED_MAGIC = 0xfeedc0de`) immediately below NVRAM, releases
//!   CR4, and polls `ram_base + ram_size - 4` for the firmware's shared-area pointer.

use alloc::vec::Vec;

use crate::Error;

/// Base backplane address of ChipCommon / enumeration block.
pub const SI_ENUM_BASE: u32 = 0x1800_0000;
/// ChipCommon chip ID register offset.
pub const CC_CHIPID: u32 = 0x0000;
/// ChipCommon EROM pointer register offset.
pub const CC_EROMPTR: u32 = 0x00FC;

/// Chip ID for BCM4345.
pub const CHIP_ID_BCM4345: u16 = 0x4345;
/// CR4 TCM RAM base address for BCM4345.
pub const BCM4345_CR4_RAM_BASE: u32 = 0x0019_8000;

/// Core IDs in the Broadcom EROM table.
pub const CORE_CC: u16 = 0x800;
pub const CORE_SOCRAM: u16 = 0x80E;
pub const CORE_D11: u16 = 0x812;
pub const CORE_PCIE2: u16 = 0x83C;
pub const CORE_ARM_CR4: u16 = 0x83E;

/// AI wrapper register offsets (relative to core `wrap_base`).
pub const AI_IOCTRL: u32 = 0x0408;
pub const AI_RESETCTRL: u32 = 0x0800;
pub const AI_RESETSTATUS: u32 = 0x0804;

pub const SICF_CPUHALT: u32 = 0x0020;
pub const SICF_FGC: u32 = 0x0002;
pub const SICF_CLOCK_EN: u32 = 0x0001;
pub const AIRC_RESET: u32 = 0x0001;

/// ARM CR4 core register offsets (relative to CR4 `core_base`).
pub const ARMCR4_CAP: u32 = 0x0004;
pub const ARMCR4_BANKIDX: u32 = 0x0040;
pub const ARMCR4_BANKINFO: u32 = 0x0044;
pub const ARMCR4_BANKPDA: u32 = 0x004C;

pub const ARMCR4_TCB_MASK: u32 = 0x0000_000F;
pub const ARMCR4_BSZ_MASK: u32 = 0x0000_007F;
pub const ARMCR4_BSZ_MULT: u32 = 8192;

/// Random seed footer magic (`0xfeedc0de`) and standard seed byte length (`256`).
pub const RANDOM_SEED_MAGIC: u32 = 0xFEED_C0DE;
pub const RANDOM_SEED_LENGTH: usize = 0x100;

// EROM descriptor tags and masks.
const EROM_VALID: u32 = 0x01;
const EROM_END: u32 = 0x0F;
const EROM_TAG_MASK: u32 = 0x0E;
const EROM_TAG_CI: u32 = 0x00;
const EROM_TAG_MP: u32 = 0x02;
const EROM_TAG_ADDR: u32 = 0x04;
const EROM_ADDR_TYPE_MASK: u32 = 0x0000_00C0;
const EROM_ADDR_TYPE_SLAVE: u32 = 0x0000_0000;
const EROM_ADDR_TYPE_SWRAP: u32 = 0x0000_0080;
const EROM_ADDR_SZ_MASK: u32 = 0x0000_0030;
const EROM_ADDR_SZ_SZD: u32 = 0x0000_0030;
const EROM_ADDR_AG32: u32 = 0x0000_0008;
const EROM_SZ_AG32: u32 = 0x0000_0008;
const EROM_MAX_WORDS: usize = 512;

/// Backplane 32-bit register access (implemented by the kernel PCIe BAR0 window glue).
pub trait Backplane {
    fn read32(&mut self, addr: u32) -> u32;
    fn write32(&mut self, addr: u32, v: u32);
}

/// Accessor for chip Tightly Coupled Memory (TCM) / RAM (implemented by PCIe BAR2 window glue).
pub trait TcmWriter {
    fn write_tcm(&mut self, addr: u32, data: &[u8]) -> Result<(), Error>;
    fn read_tcm(&mut self, addr: u32, out: &mut [u8]) -> Result<(), Error>;
}

/// Discovered core from EROM enumeration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoreInfo {
    pub id: u16,
    pub rev: u8,
    pub core_base: u32,
    pub wrap_base: u32,
}

/// Summary of the discovered chip and its cores.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChipInfo {
    pub chip_id: u16,
    pub chip_rev: u8,
    pub socitype: u8,
    pub cores: Vec<CoreInfo>,
}

impl ChipInfo {
    pub fn find_core(&self, id: u16) -> Option<CoreInfo> {
        self.cores.iter().copied().find(|c| c.id == id)
    }
}

/// Enumerates chip ID and AI EROM cores from the backplane.
pub fn enumerate_chip<B: Backplane>(bp: &mut B) -> Result<ChipInfo, Error> {
    let reg = bp.read32(SI_ENUM_BASE + CC_CHIPID);
    let chip_id = (reg & 0xFFFF) as u16;
    let chip_rev = ((reg >> 16) & 0x0F) as u8;
    let socitype = ((reg >> 28) & 0x0F) as u8;
    if chip_id == 0 || chip_id == 0xFFFF {
        return Err(Error::InvalidHeader);
    }

    let erom_ptr = bp.read32(SI_ENUM_BASE + CC_EROMPTR);
    if erom_ptr == 0 || erom_ptr == 0xFFFF_FFFF {
        return Err(Error::InvalidHeader);
    }

    let mut cores = Vec::new();
    let mut addr = erom_ptr;
    let mut current: Option<CoreInfo> = None;

    for _ in 0..EROM_MAX_WORDS {
        let w = bp.read32(addr);
        addr = addr.wrapping_add(4);

        if (w & EROM_END) == EROM_END {
            if let Some(c) = current.take() {
                cores.push(c);
            }
            return Ok(ChipInfo {
                chip_id,
                chip_rev,
                socitype,
                cores,
            });
        }

        if (w & EROM_VALID) == 0 {
            continue;
        }

        match w & EROM_TAG_MASK {
            EROM_TAG_CI => {
                if let Some(c) = current.take() {
                    cores.push(c);
                }
                let w1 = bp.read32(addr);
                addr = addr.wrapping_add(4);
                let id = ((w >> 8) & 0x0FFF) as u16;
                let rev = ((w1 >> 24) & 0xFF) as u8;
                current = Some(CoreInfo {
                    id,
                    rev,
                    core_base: 0,
                    wrap_base: 0,
                });
            }
            EROM_TAG_MP => {}
            EROM_TAG_ADDR => {
                let addr_type = w & EROM_ADDR_TYPE_MASK;
                let base = w & 0xFFFF_F000;
                if (w & EROM_ADDR_AG32) != 0 {
                    addr = addr.wrapping_add(4);
                }
                if (w & EROM_ADDR_SZ_MASK) == EROM_ADDR_SZ_SZD {
                    let sz = bp.read32(addr);
                    addr = addr.wrapping_add(4);
                    if (sz & EROM_SZ_AG32) != 0 {
                        addr = addr.wrapping_add(4);
                    }
                }
                if let Some(ref mut c) = current {
                    if addr_type == EROM_ADDR_TYPE_SLAVE && c.core_base == 0 {
                        c.core_base = base;
                    } else if addr_type == EROM_ADDR_TYPE_SWRAP && c.wrap_base == 0 {
                        c.wrap_base = base;
                    }
                }
            }
            _ => {}
        }
    }

    Err(Error::TooManyEntries)
}

/// Computes total ARM CR4 TCM RAM size in bytes from `ARMCR4_CAP`/`BANKIDX`/`BANKINFO`.
pub fn cr4_ram_size<B: Backplane>(bp: &mut B, cr4_base: u32) -> Result<u32, Error> {
    let cap = bp.read32(cr4_base + ARMCR4_CAP);
    let n_banks = cap & ARMCR4_TCB_MASK;
    if n_banks == 0 {
        return Err(Error::InvalidLength);
    }
    let mut total: u32 = 0;
    for bank in 0..n_banks {
        bp.write32(cr4_base + ARMCR4_BANKIDX, bank);
        let info = bp.read32(cr4_base + ARMCR4_BANKINFO);
        let bank_sz = ((info & ARMCR4_BSZ_MASK) + 1)
            .checked_mul(ARMCR4_BSZ_MULT)
            .ok_or(Error::InvalidLength)?;
        total = total.checked_add(bank_sz).ok_or(Error::InvalidLength)?;
    }
    Ok(total)
}

/// Halts and resets a core via its AI wrapper, leaving `CPUHALT` asserted if `halt` is true.
pub fn reset_core<B: Backplane>(bp: &mut B, wrap_base: u32, halt: bool) {
    let halt_bit = if halt { SICF_CPUHALT } else { 0 };
    bp.write32(wrap_base + AI_IOCTRL, halt_bit | SICF_FGC | SICF_CLOCK_EN);
    let _ = bp.read32(wrap_base + AI_IOCTRL);
    bp.write32(wrap_base + AI_RESETCTRL, AIRC_RESET);
    let _ = bp.read32(wrap_base + AI_RESETSTATUS);
    bp.write32(wrap_base + AI_RESETCTRL, 0);
    let _ = bp.read32(wrap_base + AI_RESETSTATUS);
    bp.write32(wrap_base + AI_IOCTRL, halt_bit | SICF_CLOCK_EN);
    let _ = bp.read32(wrap_base + AI_IOCTRL);
}

/// Result of one step of the [`BringUp`] state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BringUpStep {
    /// Caller should wait `ms` milliseconds and call [`BringUp::step`] again with `elapsed_ms += ms`.
    PollAfterMs(u32),
    /// Firmware booted and published the PCIe shared-area pointer inside chip RAM.
    Ready {
        shared_addr: u32,
        ram_base: u32,
        ram_size: u32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Init,
    PollingShared {
        ram_base: u32,
        ram_size: u32,
        nvram_token: u32,
        waited_ms: u32,
    },
    Done,
    Failed,
}

/// Non-blocking bring-up state machine for BCM4345 PCIe firmware + NVRAM load.
pub struct BringUp<'a> {
    fw: &'a [u8],
    nvram: &'a [u8],
    random_seed: Option<&'a [u8]>,
    poll_interval_ms: u32,
    timeout_ms: u32,
    state: State,
}

impl<'a> BringUp<'a> {
    /// Creates a new bring-up state machine.
    ///
    /// `nvram` must be a serialized NVRAM blob produced by `nvram::parse_nvram`.
    /// `random_seed`, when `Some`, is written with its length + `RANDOM_SEED_MAGIC` footer
    /// immediately below NVRAM.
    pub const fn new(
        fw: &'a [u8],
        nvram: &'a [u8],
        random_seed: Option<&'a [u8]>,
        timeout_ms: u32,
    ) -> Self {
        Self {
            fw,
            nvram,
            random_seed,
            poll_interval_ms: 10,
            timeout_ms,
            state: State::Init,
        }
    }

    /// Advances the bring-up state machine by one step.
    ///
    /// `elapsed_ms` is the time elapsed since the previous `PollAfterMs` return (0 on the first call).
    pub fn step<B: Backplane, T: TcmWriter>(
        &mut self,
        bp: &mut B,
        tcm: &mut T,
        elapsed_ms: u32,
    ) -> Result<BringUpStep, Error> {
        match self.state {
            State::Init => self.do_init(bp, tcm),
            State::PollingShared {
                ram_base,
                ram_size,
                nvram_token,
                waited_ms,
            } => self.do_poll(tcm, ram_base, ram_size, nvram_token, waited_ms, elapsed_ms),
            State::Done | State::Failed => Err(Error::InvalidState),
        }
    }

    fn do_init<B: Backplane, T: TcmWriter>(
        &mut self,
        bp: &mut B,
        tcm: &mut T,
    ) -> Result<BringUpStep, Error> {
        let res = self.do_init_inner(bp, tcm);
        if res.is_err() {
            self.state = State::Failed;
        }
        res
    }

    fn do_init_inner<B: Backplane, T: TcmWriter>(
        &mut self,
        bp: &mut B,
        tcm: &mut T,
    ) -> Result<BringUpStep, Error> {
        if self.fw.len() < 4 || self.nvram.len() < 4 || !self.nvram.len().is_multiple_of(4) {
            return Err(Error::InvalidLength);
        }

        let chip = enumerate_chip(bp)?;
        let cr4 = chip
            .find_core(CORE_ARM_CR4)
            .ok_or(Error::MissingCore(CORE_ARM_CR4))?;

        let ram_base = match chip.chip_id {
            CHIP_ID_BCM4345 => BCM4345_CR4_RAM_BASE,
            _ => BCM4345_CR4_RAM_BASE,
        };
        let ram_size = cr4_ram_size(bp, cr4.core_base)?;

        let seed_total = match self.random_seed {
            Some(seed) => {
                let padded = (seed.len() + 3) & !3;
                padded.checked_add(8).ok_or(Error::FirmwareTooLarge)?
            }
            None => 0,
        };

        let needed = self
            .fw
            .len()
            .checked_add(self.nvram.len())
            .and_then(|n| n.checked_add(seed_total))
            .ok_or(Error::FirmwareTooLarge)?;
        if needed > ram_size as usize {
            return Err(Error::FirmwareTooLarge);
        }

        // Put D11 in reset if present, then halt & reset CR4 and power up all TCM banks.
        if let Some(d11) = chip.find_core(CORE_D11) {
            reset_core(bp, d11.wrap_base, false);
        }
        reset_core(bp, cr4.wrap_base, true);

        let n_banks = bp.read32(cr4.core_base + ARMCR4_CAP) & ARMCR4_TCB_MASK;
        for bank in 0..n_banks {
            bp.write32(cr4.core_base + ARMCR4_BANKIDX, bank);
            bp.write32(cr4.core_base + ARMCR4_BANKPDA, 0);
        }

        // Download firmware to ram_base, and write the 4-byte reset vector to TCM offset 0.
        tcm.write_tcm(ram_base, self.fw)?;
        if ram_base != 0 {
            tcm.write_tcm(0, &self.fw[..4])?;
        }

        // Place NVRAM at the top of chip RAM; firmware overwrites the last word with shared_addr.
        let nvram_addr = ram_base + ram_size - (self.nvram.len() as u32);
        tcm.write_tcm(nvram_addr, self.nvram)?;

        if let Some(seed) = self.random_seed {
            let padded = (seed.len() + 3) & !3;
            let footer_addr = nvram_addr - ((padded + 8) as u32);
            let mut block = Vec::with_capacity(padded + 8);
            block.extend_from_slice(seed);
            block.resize(padded, 0);
            block.extend_from_slice(&(seed.len() as u32).to_le_bytes());
            block.extend_from_slice(&RANDOM_SEED_MAGIC.to_le_bytes());
            tcm.write_tcm(footer_addr, &block)?;
        }

        let nvram_token = crate::read_u32_le(self.nvram, self.nvram.len() - 4)?;

        // Release CPUHALT so CR4 starts executing.
        bp.write32(cr4.wrap_base + AI_IOCTRL, SICF_CLOCK_EN);
        let _ = bp.read32(cr4.wrap_base + AI_IOCTRL);

        self.state = State::PollingShared {
            ram_base,
            ram_size,
            nvram_token,
            waited_ms: 0,
        };
        Ok(BringUpStep::PollAfterMs(self.poll_interval_ms))
    }

    fn do_poll<T: TcmWriter>(
        &mut self,
        tcm: &mut T,
        ram_base: u32,
        ram_size: u32,
        nvram_token: u32,
        waited_ms: u32,
        elapsed_ms: u32,
    ) -> Result<BringUpStep, Error> {
        let mut word = [0u8; 4];
        tcm.read_tcm(ram_base + ram_size - 4, &mut word)?;
        let shared_addr = u32::from_le_bytes(word);

        let ram_end = ram_base.saturating_add(ram_size);
        if shared_addr != nvram_token && shared_addr >= ram_base && shared_addr < ram_end - 4 {
            self.state = State::Done;
            return Ok(BringUpStep::Ready {
                shared_addr,
                ram_base,
                ram_size,
            });
        }

        let next_waited = waited_ms.saturating_add(elapsed_ms);
        if next_waited >= self.timeout_ms {
            self.state = State::Failed;
            return Err(Error::Timeout);
        }

        self.state = State::PollingShared {
            ram_base,
            ram_size,
            nvram_token,
            waited_ms: next_waited,
        };
        Ok(BringUpStep::PollAfterMs(self.poll_interval_ms))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeMap;

    const TEST_RAM_SIZE: usize = 64 * 1024;
    const TEST_EROM_ADDR: u32 = 0x1810_0000;
    const TEST_CC_BASE: u32 = 0x1800_0000;
    const TEST_CR4_BASE: u32 = 0x1800_2000;
    const TEST_CR4_WRAP: u32 = 0x1810_2000;
    const TEST_PCIE_BASE: u32 = 0x1800_3000;
    const TEST_PCIE_WRAP: u32 = 0x1810_3000;

    struct FakeBackplane {
        regs: BTreeMap<u32, u32>,
        tcm_zero: [u8; 4],
        ram: Vec<u8>,
        ram_base: u32,
        publish_shared_on_poll: Option<(u32, u32)>, // (polls_until_ready, shared_addr)
        poll_reads: u32,
        cr4_released: bool,
    }

    impl FakeBackplane {
        fn new(include_cr4: bool) -> Self {
            let mut regs = BTreeMap::new();
            // ChipID: BCM4345 rev 6, AI (socitype = 1)
            regs.insert(
                SI_ENUM_BASE + CC_CHIPID,
                (1 << 28) | (6 << 16) | u32::from(CHIP_ID_BCM4345),
            );
            regs.insert(SI_ENUM_BASE + CC_EROMPTR, TEST_EROM_ADDR);

            // EROM table
            let mut a = TEST_EROM_ADDR;
            let mut push_erom = |val: u32| {
                regs.insert(a, val);
                a += 4;
            };
            // ChipCommon CI + SLAVE
            push_erom(EROM_VALID | EROM_TAG_CI | (u32::from(CORE_CC) << 8));
            push_erom(EROM_VALID | (1 << 24));
            push_erom(EROM_VALID | EROM_TAG_ADDR | EROM_ADDR_TYPE_SLAVE | TEST_CC_BASE);

            if include_cr4 {
                push_erom(EROM_VALID | EROM_TAG_CI | (u32::from(CORE_ARM_CR4) << 8));
                push_erom(EROM_VALID | (7 << 24));
                push_erom(EROM_VALID | EROM_TAG_ADDR | EROM_ADDR_TYPE_SLAVE | TEST_CR4_BASE);
                push_erom(EROM_VALID | EROM_TAG_ADDR | EROM_ADDR_TYPE_SWRAP | TEST_CR4_WRAP);
            }

            // PCIe2 CI + SLAVE + SWRAP
            push_erom(EROM_VALID | EROM_TAG_CI | (u32::from(CORE_PCIE2) << 8));
            push_erom(EROM_VALID | (9 << 24));
            push_erom(EROM_VALID | EROM_TAG_ADDR | EROM_ADDR_TYPE_SLAVE | TEST_PCIE_BASE);
            push_erom(EROM_VALID | EROM_TAG_ADDR | EROM_ADDR_TYPE_SWRAP | TEST_PCIE_WRAP);

            push_erom(EROM_END);

            // CR4: 4 banks of 16 KiB (bsz=1 -> (1+1)*8192 = 16384 => 64 KiB total)
            regs.insert(TEST_CR4_BASE + ARMCR4_CAP, 4);
            regs.insert(TEST_CR4_BASE + ARMCR4_BANKINFO, 1);

            Self {
                regs,
                tcm_zero: [0; 4],
                ram: alloc::vec![0u8; TEST_RAM_SIZE],
                ram_base: BCM4345_CR4_RAM_BASE,
                publish_shared_on_poll: None,
                poll_reads: 0,
                cr4_released: false,
            }
        }
    }

    impl Backplane for FakeBackplane {
        fn read32(&mut self, addr: u32) -> u32 {
            *self.regs.get(&addr).unwrap_or(&0)
        }

        fn write32(&mut self, addr: u32, v: u32) {
            self.regs.insert(addr, v);
            if addr == TEST_CR4_WRAP + AI_IOCTRL
                && (v & SICF_CPUHALT) == 0
                && (v & SICF_CLOCK_EN) != 0
            {
                self.cr4_released = true;
            }
        }
    }

    impl TcmWriter for FakeBackplane {
        fn write_tcm(&mut self, addr: u32, data: &[u8]) -> Result<(), Error> {
            if addr == 0 && data.len() == 4 {
                self.tcm_zero.copy_from_slice(data);
                return Ok(());
            }
            let off = addr.checked_sub(self.ram_base).ok_or(Error::OutOfBounds)? as usize;
            let dst = self
                .ram
                .get_mut(off..off + data.len())
                .ok_or(Error::OutOfBounds)?;
            dst.copy_from_slice(data);
            Ok(())
        }

        fn read_tcm(&mut self, addr: u32, out: &mut [u8]) -> Result<(), Error> {
            if addr == self.ram_base + (TEST_RAM_SIZE as u32) - 4 && out.len() == 4 {
                self.poll_reads += 1;
                if let Some((target_poll, shared_addr)) = self.publish_shared_on_poll
                    && self.cr4_released
                    && self.poll_reads >= target_poll
                {
                    let off = TEST_RAM_SIZE - 4;
                    self.ram[off..off + 4].copy_from_slice(&shared_addr.to_le_bytes());
                }
            }
            let off = addr.checked_sub(self.ram_base).ok_or(Error::OutOfBounds)? as usize;
            let src = self
                .ram
                .get(off..off + out.len())
                .ok_or(Error::OutOfBounds)?;
            out.copy_from_slice(src);
            Ok(())
        }
    }

    #[test]
    fn bringup_happy_path_with_seed() {
        let mut fake = FakeBackplane::new(true);
        let expected_shared = BCM4345_CR4_RAM_BASE + 0x4000;
        fake.publish_shared_on_poll = Some((2, expected_shared));

        let fw = [0x12u8, 0x34, 0x56, 0x78, 0xAA, 0xBB, 0xCC, 0xDD];
        let nvram = crate::nvram::parse_nvram(b"ccode=XZ\n").unwrap();
        let seed = [0x5Au8; 16];

        let mut bu = BringUp::new(&fw, &nvram.bytes, Some(&seed), 100);
        // Split via core::cell::RefCell without any unsafe.
        let cell = core::cell::RefCell::new(fake);
        struct BpRef<'r>(&'r core::cell::RefCell<FakeBackplane>);
        impl Backplane for BpRef<'_> {
            fn read32(&mut self, addr: u32) -> u32 {
                self.0.borrow_mut().read32(addr)
            }
            fn write32(&mut self, addr: u32, v: u32) {
                self.0.borrow_mut().write32(addr, v);
            }
        }
        impl TcmWriter for BpRef<'_> {
            fn write_tcm(&mut self, addr: u32, data: &[u8]) -> Result<(), Error> {
                self.0.borrow_mut().write_tcm(addr, data)
            }
            fn read_tcm(&mut self, addr: u32, out: &mut [u8]) -> Result<(), Error> {
                self.0.borrow_mut().read_tcm(addr, out)
            }
        }

        let mut bp_ref = BpRef(&cell);
        let mut tcm_ref = BpRef(&cell);

        assert_eq!(
            bu.step(&mut bp_ref, &mut tcm_ref, 0).unwrap(),
            BringUpStep::PollAfterMs(10)
        );
        assert_eq!(
            bu.step(&mut bp_ref, &mut tcm_ref, 10).unwrap(),
            BringUpStep::PollAfterMs(10)
        );
        assert_eq!(
            bu.step(&mut bp_ref, &mut tcm_ref, 10).unwrap(),
            BringUpStep::Ready {
                shared_addr: expected_shared,
                ram_base: BCM4345_CR4_RAM_BASE,
                ram_size: TEST_RAM_SIZE as u32,
            }
        );

        let inner = cell.borrow();
        assert!(inner.cr4_released);
        assert_eq!(inner.tcm_zero, fw[..4]);
        assert_eq!(&inner.ram[..fw.len()], &fw);
        // Check seed footer immediately before NVRAM.
        let nvram_off = TEST_RAM_SIZE - nvram.bytes.len();
        let footer_off = nvram_off - (seed.len() + 8);
        assert_eq!(&inner.ram[footer_off..footer_off + 16], &seed);
        assert_eq!(crate::read_u32_le(&inner.ram, footer_off + 16).unwrap(), 16);
        assert_eq!(
            crate::read_u32_le(&inner.ram, footer_off + 20).unwrap(),
            RANDOM_SEED_MAGIC
        );
    }

    #[test]
    fn bringup_missing_cr4_core() {
        let cell = core::cell::RefCell::new(FakeBackplane::new(false));
        struct BpRef<'r>(&'r core::cell::RefCell<FakeBackplane>);
        impl Backplane for BpRef<'_> {
            fn read32(&mut self, addr: u32) -> u32 {
                self.0.borrow_mut().read32(addr)
            }
            fn write32(&mut self, addr: u32, v: u32) {
                self.0.borrow_mut().write32(addr, v);
            }
        }
        impl TcmWriter for BpRef<'_> {
            fn write_tcm(&mut self, addr: u32, data: &[u8]) -> Result<(), Error> {
                self.0.borrow_mut().write_tcm(addr, data)
            }
            fn read_tcm(&mut self, addr: u32, out: &mut [u8]) -> Result<(), Error> {
                self.0.borrow_mut().read_tcm(addr, out)
            }
        }
        let mut bp_ref = BpRef(&cell);
        let mut tcm_ref = BpRef(&cell);
        let fw = [0u8; 16];
        let nvram = [0u8; 8];
        let mut bu = BringUp::new(&fw, &nvram, None, 100);
        assert_eq!(
            bu.step(&mut bp_ref, &mut tcm_ref, 0).unwrap_err(),
            Error::MissingCore(CORE_ARM_CR4)
        );
    }

    #[test]
    fn bringup_firmware_too_large() {
        let cell = core::cell::RefCell::new(FakeBackplane::new(true));
        struct BpRef<'r>(&'r core::cell::RefCell<FakeBackplane>);
        impl Backplane for BpRef<'_> {
            fn read32(&mut self, addr: u32) -> u32 {
                self.0.borrow_mut().read32(addr)
            }
            fn write32(&mut self, addr: u32, v: u32) {
                self.0.borrow_mut().write32(addr, v);
            }
        }
        impl TcmWriter for BpRef<'_> {
            fn write_tcm(&mut self, addr: u32, data: &[u8]) -> Result<(), Error> {
                self.0.borrow_mut().write_tcm(addr, data)
            }
            fn read_tcm(&mut self, addr: u32, out: &mut [u8]) -> Result<(), Error> {
                self.0.borrow_mut().read_tcm(addr, out)
            }
        }
        let mut bp_ref = BpRef(&cell);
        let mut tcm_ref = BpRef(&cell);
        let fw = alloc::vec![0u8; TEST_RAM_SIZE];
        let nvram = [0u8; 8];
        let mut bu = BringUp::new(&fw, &nvram, None, 100);
        assert_eq!(
            bu.step(&mut bp_ref, &mut tcm_ref, 0).unwrap_err(),
            Error::FirmwareTooLarge
        );
    }

    #[test]
    fn bringup_timeout_when_shared_never_appears() {
        let cell = core::cell::RefCell::new(FakeBackplane::new(true));
        struct BpRef<'r>(&'r core::cell::RefCell<FakeBackplane>);
        impl Backplane for BpRef<'_> {
            fn read32(&mut self, addr: u32) -> u32 {
                self.0.borrow_mut().read32(addr)
            }
            fn write32(&mut self, addr: u32, v: u32) {
                self.0.borrow_mut().write32(addr, v);
            }
        }
        impl TcmWriter for BpRef<'_> {
            fn write_tcm(&mut self, addr: u32, data: &[u8]) -> Result<(), Error> {
                self.0.borrow_mut().write_tcm(addr, data)
            }
            fn read_tcm(&mut self, addr: u32, out: &mut [u8]) -> Result<(), Error> {
                self.0.borrow_mut().read_tcm(addr, out)
            }
        }
        let mut bp_ref = BpRef(&cell);
        let mut tcm_ref = BpRef(&cell);
        let fw = [0x11u8; 16];
        let nvram = crate::nvram::parse_nvram(b"a=1\n").unwrap();
        let mut bu = BringUp::new(&fw, &nvram.bytes, None, 30);

        assert_eq!(
            bu.step(&mut bp_ref, &mut tcm_ref, 0).unwrap(),
            BringUpStep::PollAfterMs(10)
        );
        assert_eq!(
            bu.step(&mut bp_ref, &mut tcm_ref, 15).unwrap(),
            BringUpStep::PollAfterMs(10)
        );
        assert_eq!(
            bu.step(&mut bp_ref, &mut tcm_ref, 15).unwrap_err(),
            Error::Timeout
        );
    }
}
