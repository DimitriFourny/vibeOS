//! QEMU firmware configuration device (`fw_cfg`), MMIO flavour (`qemu,fw-cfg-mmio` in the
//! device tree), through its DMA interface only.
//!
//! Registers (big-endian device): data at +0, selector (16-bit) at +8, DMA address (64-bit) at
//! +16. A DMA transfer is described by a 16-byte `FWCfgDmaAccess` in guest RAM (control,
//! length, address — big-endian); writing its physical address to the DMA register (high word,
//! then low word, which triggers) runs it. QEMU completes the transfer inside that register
//! write, so no waiting is needed: the control word is checked once afterwards.
//!
//! Used for `etc/ramfb` (the guest-configured framebuffer); [`FwCfg::find`] looks up any file.

use crate::drivers::virtio::dma::DmaBuf;
use crate::mm::ioremap;
use crate::mm::mmio::MmioRegion;
use crate::sync::{Mutex, Once};
use crate::{dtb, warn};

const REG_SELECTOR: usize = 8;
const REG_DMA: usize = 16;

const SEL_SIGNATURE: u16 = 0x0000;
const SEL_ID: u16 = 0x0001;
const SEL_FILE_DIR: u16 = 0x0019;
const ID_DMA: u32 = 1 << 1;
/// What the DMA address register reads as when DMA is supported ("QEMU CFG").
const DMA_SIGNATURE: u64 = 0x5145_4d55_2043_4647;

const CTL_ERROR: u32 = 1 << 0;
const CTL_READ: u32 = 1 << 1;
const CTL_SKIP: u32 = 1 << 2;
const CTL_SELECT: u32 = 1 << 3;
const CTL_WRITE: u32 = 1 << 4;

/// The DMA page: the access descriptor at 0, a bounce buffer after it.
const BOUNCE: usize = 64;
const BOUNCE_LEN: usize = 4096 - BOUNCE;
/// Directory entry: size (BE32), select (BE16), reserved (16), name[56].
const DIR_ENTRY: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FwCfgError {
    /// The device reported an error (unknown selector, read-only file...).
    Device,
    /// The transfer was not complete when the register write returned.
    Incomplete,
    TooLarge,
}

pub struct FwCfg {
    regs: MmioRegion,
    dma: Mutex<DmaBuf>,
}

/// A file in the fw_cfg directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FwFile {
    pub select: u16,
    pub size: u32,
}

static DEV: Once<Option<FwCfg>> = Once::new();

/// The fw_cfg device, probed from the device tree on first use (`None`: absent, or without DMA).
pub fn get() -> Option<&'static FwCfg> {
    DEV.call_once(probe).as_ref()
}

fn probe() -> Option<FwCfg> {
    let node = dtb::get().find_compatible("qemu,fw-cfg-mmio").next()?;
    let (pa, len) = node.reg().next()?;
    if len < 0x18 {
        warn!("fw_cfg: register window too small ({:#x})", len);
        return None;
    }
    let regs = ioremap(pa as usize, len as usize).ok()?;
    let f = FwCfg {
        regs,
        dma: Mutex::new(DmaBuf::new(4096)?),
    };
    // Legacy port reads are enough for the identification, the rest needs DMA.
    let mut sig = [0u8; 4];
    f.legacy_read(SEL_SIGNATURE, &mut sig);
    let mut id = [0u8; 4];
    f.legacy_read(SEL_ID, &mut id);
    if &sig != b"QEMU" {
        warn!("fw_cfg: bad signature {:x?}", sig);
        return None;
    }
    if u32::from_le_bytes(id) & ID_DMA == 0 || u64::from_be(f.regs.read64(REG_DMA)) != DMA_SIGNATURE
    {
        warn!("fw_cfg: no DMA interface, not used");
        return None;
    }
    Some(f)
}

impl FwCfg {
    /// Selects `sel` and reads `buf.len()` bytes through the (slow, byte-wide) data port.
    fn legacy_read(&self, sel: u16, buf: &mut [u8]) {
        self.regs.write16(REG_SELECTOR, sel.to_be());
        for b in buf {
            *b = self.regs.read8(0);
        }
    }

    /// Runs one DMA transfer of `len` bytes between the bounce buffer and the item `sel`
    /// (`None`: continue at the current offset of the selected item).
    fn dma(&self, d: &DmaBuf, sel: Option<u16>, ctl: u32, len: usize) -> Result<(), FwCfgError> {
        let ctl = ctl | sel.map_or(0, |s| (s as u32) << 16 | CTL_SELECT);
        d.write::<u32>(0, ctl.to_be());
        d.write::<u32>(4, (len as u32).to_be());
        d.write::<u64>(8, (d.pa(BOUNCE).as_u64()).to_be());
        let pa = d.pa(0).as_u64();
        // The descriptor and data must be in memory before the device looks (QEMU reads guest
        // RAM directly; on hardware-accelerated guests that is coherent, the barrier orders).
        // SAFETY: barrier only.
        unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)) };
        self.regs.write32(REG_DMA, ((pa >> 32) as u32).to_be());
        self.regs.write32(REG_DMA + 4, (pa as u32).to_be());
        // SAFETY: barrier only.
        unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)) };
        match u32::from_be(d.read::<u32>(0)) {
            0 => Ok(()),
            c if c & CTL_ERROR != 0 => Err(FwCfgError::Device),
            _ => Err(FwCfgError::Incomplete),
        }
    }

    /// Reads the start of item `sel` into `buf` (at most a bounce buffer per transfer).
    pub fn read(&self, sel: u16, buf: &mut [u8]) -> Result<(), FwCfgError> {
        let d = self.dma.lock();
        let mut first = Some(sel);
        for chunk in buf.chunks_mut(BOUNCE_LEN) {
            self.dma(&d, first.take(), CTL_READ, chunk.len())?;
            d.read_bytes(BOUNCE, chunk);
        }
        if first.is_some() {
            // Empty read: still select, so later reads see a consistent state.
            self.dma(&d, Some(sel), CTL_SKIP, 0)?;
        }
        Ok(())
    }

    /// Writes `data` to the start of item `sel` (one transfer: the device applies writes such
    /// as the ramfb configuration as a whole).
    pub fn write(&self, sel: u16, data: &[u8]) -> Result<(), FwCfgError> {
        if data.len() > BOUNCE_LEN {
            return Err(FwCfgError::TooLarge);
        }
        let d = self.dma.lock();
        d.write_bytes(BOUNCE, data);
        self.dma(&d, Some(sel), CTL_WRITE, data.len())
    }

    /// Looks `name` up in the file directory.
    pub fn find(&self, name: &str) -> Option<FwFile> {
        let d = self.dma.lock();
        self.dma(&d, Some(SEL_FILE_DIR), CTL_READ, 4).ok()?;
        let mut cnt = [0u8; 4];
        d.read_bytes(BOUNCE, &mut cnt);
        let count = u32::from_be_bytes(cnt) as usize;
        let per = BOUNCE_LEN / DIR_ENTRY;
        let mut left = count.min(4096);
        let mut e = [0u8; DIR_ENTRY];
        while left > 0 {
            let n = left.min(per);
            self.dma(&d, None, CTL_READ, n * DIR_ENTRY).ok()?;
            for i in 0..n {
                d.read_bytes(BOUNCE + i * DIR_ENTRY, &mut e);
                let nlen = e[8..].iter().position(|&c| c == 0).unwrap_or(56);
                if &e[8..8 + nlen] == name.as_bytes() {
                    return Some(FwFile {
                        size: u32::from_be_bytes([e[0], e[1], e[2], e[3]]),
                        select: u16::from_be_bytes([e[4], e[5]]),
                    });
                }
            }
            left -= n;
        }
        None
    }
}

crate::ktest!(
    fn fw_cfg_directory_and_reads() {
        let Some(f) = get() else {
            crate::kprint!("  no fw_cfg device, skipped\n");
            return;
        };
        // Signature through DMA matches the legacy port.
        let mut sig = [0u8; 4];
        f.read(SEL_SIGNATURE, &mut sig).unwrap();
        assert_eq!(&sig, b"QEMU");
        // Reading more than one bounce buffer works chunk by chunk (the directory itself).
        let mut dir = alloc::vec![0u8; 2 * BOUNCE_LEN];
        f.read(SEL_FILE_DIR, &mut dir).unwrap();
        let count = u32::from_be_bytes([dir[0], dir[1], dir[2], dir[3]]) as usize;
        assert!(count >= 1);
        // Every directory entry in the first buffer is found by name, with its select/size.
        for i in 0..count.min((dir.len() - 4) / DIR_ENTRY) {
            let e = &dir[4 + i * DIR_ENTRY..4 + (i + 1) * DIR_ENTRY];
            let nlen = e[8..].iter().position(|&c| c == 0).unwrap_or(56);
            let name = core::str::from_utf8(&e[8..8 + nlen]).unwrap();
            let want = FwFile {
                size: u32::from_be_bytes([e[0], e[1], e[2], e[3]]),
                select: u16::from_be_bytes([e[4], e[5]]),
            };
            assert_eq!(f.find(name), Some(want), "{}", name);
        }
        assert_eq!(f.find("vibeos/no-such-file"), None);
        // Writing a read-only item is refused by the device, not ignored.
        assert_eq!(f.write(SEL_SIGNATURE, b"XXXX"), Err(FwCfgError::Device));
    }
);
