//! virtio-mmio transport, modern interface (version 2) only.
//!
//! QEMU defaults its virtio-mmio proxies to the legacy interface; boot it with
//! `-global virtio-mmio.force-legacy=false`. Every register access below is a trap into the
//! hypervisor (~2 us under HVF), so the hot paths (notify, interrupt ack) touch one or two
//! registers and nothing else.

use crate::dtb::IrqSpec;
use crate::mm::{self, mmio::MmioRegion};

use super::VirtioError;
use super::queue::Notify;
use super::transport::{Bus, Transport};

// The drivers name these through `mmio::` (they predate virtio-pci).
pub use super::transport::{INT_CONFIG_CHANGE, feature};

const MAGIC: usize = 0x000;
const VERSION: usize = 0x004;
const DEVICE_ID: usize = 0x008;
const VENDOR_ID: usize = 0x00c;
const DEVICE_FEATURES: usize = 0x010;
const DEVICE_FEATURES_SEL: usize = 0x014;
const DRIVER_FEATURES: usize = 0x020;
const DRIVER_FEATURES_SEL: usize = 0x024;
const QUEUE_SEL: usize = 0x030;
const QUEUE_NUM_MAX: usize = 0x034;
const QUEUE_NUM: usize = 0x038;
const QUEUE_READY: usize = 0x044;
const QUEUE_NOTIFY: usize = 0x050;
const INTERRUPT_STATUS: usize = 0x060;
const INTERRUPT_ACK: usize = 0x064;
const STATUS: usize = 0x070;
const QUEUE_DESC_LOW: usize = 0x080;
const QUEUE_DESC_HIGH: usize = 0x084;
const QUEUE_DRIVER_LOW: usize = 0x090;
const QUEUE_DRIVER_HIGH: usize = 0x094;
const QUEUE_DEVICE_LOW: usize = 0x0a0;
const QUEUE_DEVICE_HIGH: usize = 0x0a4;
const CONFIG_GENERATION: usize = 0x0fc;
const CONFIG: usize = 0x100;

const MMIO_MAGIC: u32 = 0x7472_6976; // "virt"

/// One virtio-mmio device slot.
pub struct MmioTransport {
    regs: MmioRegion,
    irq: IrqSpec,
    pa: u64,
}

impl MmioTransport {
    /// Maps the slot at `pa` and checks it holds a modern virtio device. `Ok(None)` for an empty
    /// slot (device ID 0).
    pub fn probe(pa: u64, len: u64, irq: IrqSpec) -> Result<Option<Transport>, VirtioError> {
        let regs = mm::ioremap(pa as usize, (len as usize).max(0x200))
            .map_err(|_| VirtioError::NoMemory)?;
        Self::from_regs(regs, irq, pa)
    }

    /// [`probe`](Self::probe) over an already mapped window (self-tests use plain memory).
    pub(super) fn from_regs(
        regs: MmioRegion,
        irq: IrqSpec,
        pa: u64,
    ) -> Result<Option<Transport>, VirtioError> {
        if regs.read32(MAGIC) != MMIO_MAGIC {
            return Err(VirtioError::NotVirtio);
        }
        let device_id = regs.read32(DEVICE_ID);
        if device_id == 0 {
            return Ok(None);
        }
        match regs.read32(VERSION) {
            2 => {}
            1 => return Err(VirtioError::Legacy),
            _ => return Err(VirtioError::NotVirtio),
        }
        let cfg = regs.subregion(CONFIG, regs.len() - CONFIG);
        let m = MmioTransport { regs, irq, pa };
        Ok(Some(Transport::new(Bus::Mmio(m), device_id, Some(cfg))))
    }

    pub fn vendor_id(&self) -> u32 {
        self.regs.read32(VENDOR_ID)
    }

    pub fn irq(&self) -> IrqSpec {
        self.irq
    }

    /// Physical base of the register window (identifies the slot in logs).
    pub fn base_pa(&self) -> u64 {
        self.pa
    }

    pub(super) fn status(&self) -> u32 {
        self.regs.read32(STATUS)
    }

    pub(super) fn set_status(&self, v: u32) {
        self.regs.write32(STATUS, v);
    }

    pub(super) fn device_features(&self, sel: u32) -> u32 {
        self.regs.write32(DEVICE_FEATURES_SEL, sel);
        self.regs.read32(DEVICE_FEATURES)
    }

    pub(super) fn set_driver_features(&self, sel: u32, v: u32) {
        self.regs.write32(DRIVER_FEATURES_SEL, sel);
        self.regs.write32(DRIVER_FEATURES, v);
    }

    /// Selects queue `index`: (already live, device maximum size, notification register).
    pub(super) fn select_queue(&self, index: u16) -> (bool, u16, Option<Notify>) {
        self.regs.write32(QUEUE_SEL, index as u32);
        (
            self.regs.read32(QUEUE_READY) != 0,
            self.regs.read32(QUEUE_NUM_MAX).min(u16::MAX as u32) as u16,
            Some(Notify::new(self.regs.subregion(QUEUE_NOTIFY, 4), true)),
        )
    }

    /// Size and ring addresses (descriptor table, driver area, device area) of the selected
    /// queue.
    pub(super) fn set_queue(&self, size: u16, (d, a, u): (u64, u64, u64)) {
        self.regs.write32(QUEUE_NUM, size as u32);
        self.regs.write32(QUEUE_DESC_LOW, d as u32);
        self.regs.write32(QUEUE_DESC_HIGH, (d >> 32) as u32);
        self.regs.write32(QUEUE_DRIVER_LOW, a as u32);
        self.regs.write32(QUEUE_DRIVER_HIGH, (a >> 32) as u32);
        self.regs.write32(QUEUE_DEVICE_LOW, u as u32);
        self.regs.write32(QUEUE_DEVICE_HIGH, (u >> 32) as u32);
    }

    pub(super) fn enable_queue(&self) {
        self.regs.write32(QUEUE_READY, 1);
    }

    /// Reads and acknowledges the interrupt status (2 register accesses).
    #[inline]
    pub(super) fn ack_interrupt(&self) -> u32 {
        let s = self.regs.read32(INTERRUPT_STATUS);
        if s != 0 {
            self.regs.write32(INTERRUPT_ACK, s);
        }
        s
    }

    pub(super) fn config_generation(&self) -> u32 {
        self.regs.read32(CONFIG_GENERATION)
    }
}
