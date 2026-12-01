//! virtio-mmio transport, modern interface (version 2) only.
//!
//! QEMU defaults its virtio-mmio proxies to the legacy interface; boot it with
//! `-global virtio-mmio.force-legacy=false`. Every register access below is a trap into the
//! hypervisor (~2 us under HVF), so the hot paths (notify, interrupt ack) touch one or two
//! registers and nothing else.

use core::sync::atomic::{Ordering, fence};

use crate::dtb::IrqSpec;
use crate::mm::{self, mmio::MmioRegion};

use super::VirtioError;
use super::queue::Virtqueue;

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
pub(super) const QUEUE_NOTIFY: usize = 0x050;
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

pub mod status {
    pub const ACKNOWLEDGE: u32 = 1;
    pub const DRIVER: u32 = 2;
    pub const DRIVER_OK: u32 = 4;
    pub const FEATURES_OK: u32 = 8;
    pub const NEEDS_RESET: u32 = 64;
    pub const FAILED: u32 = 128;
}

/// Device-independent feature bits.
pub mod feature {
    pub const RING_INDIRECT_DESC: u64 = 1 << 28;
    pub const RING_EVENT_IDX: u64 = 1 << 29;
    pub const VERSION_1: u64 = 1 << 32;
}

/// Interrupt status bits.
pub const INT_USED_BUFFER: u32 = 1;
pub const INT_CONFIG_CHANGE: u32 = 2;

/// One virtio-mmio device slot.
pub struct Transport {
    regs: MmioRegion,
    irq: IrqSpec,
    pa: u64,
    device_id: u32,
    features: u64,
}

impl Transport {
    /// Maps the slot at `pa` and checks it holds a modern virtio device. `Ok(None)` for an empty
    /// slot (device ID 0).
    pub fn probe(pa: u64, len: u64, irq: IrqSpec) -> Result<Option<Transport>, VirtioError> {
        let regs = mm::ioremap(pa as usize, (len as usize).max(0x200))
            .map_err(|_| VirtioError::NoMemory)?;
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
        Ok(Some(Transport {
            regs,
            irq,
            pa,
            device_id,
            features: 0,
        }))
    }

    pub fn device_id(&self) -> u32 {
        self.device_id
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

    /// Features accepted by both sides after [`negotiate`](Self::negotiate).
    pub fn features(&self) -> u64 {
        self.features
    }

    pub fn has_feature(&self, f: u64) -> bool {
        self.features & f == f
    }

    fn status(&self) -> u32 {
        self.regs.read32(STATUS)
    }

    fn add_status(&self, bits: u32) {
        let s = self.status();
        self.regs.write32(STATUS, s | bits);
    }

    /// Marks the device as failed (the driver gave up on it).
    pub fn fail(&self) {
        self.add_status(status::FAILED);
    }

    /// Resets the device, then ACKNOWLEDGE/DRIVER, feature negotiation and FEATURES_OK.
    /// `wanted` are the optional device-specific/transport features the driver supports;
    /// VERSION_1 is always required. Returns the accepted set.
    pub fn negotiate(&mut self, wanted: u64) -> Result<u64, VirtioError> {
        // Writing 0 resets; the device reads back 0 once the reset is complete (QEMU resets
        // synchronously, so this is a single check rather than a wait loop).
        self.regs.write32(STATUS, 0);
        if self.status() != 0 {
            return Err(VirtioError::DeviceError);
        }
        self.add_status(status::ACKNOWLEDGE);
        self.add_status(status::DRIVER);
        let mut dev = 0u64;
        for sel in 0..2u32 {
            self.regs.write32(DEVICE_FEATURES_SEL, sel);
            dev |= (self.regs.read32(DEVICE_FEATURES) as u64) << (32 * sel);
        }
        if dev & feature::VERSION_1 == 0 {
            self.fail();
            return Err(VirtioError::Legacy);
        }
        let accepted = dev & (wanted | feature::VERSION_1);
        for sel in 0..2u32 {
            self.regs.write32(DRIVER_FEATURES_SEL, sel);
            self.regs
                .write32(DRIVER_FEATURES, (accepted >> (32 * sel)) as u32);
        }
        self.add_status(status::FEATURES_OK);
        if self.status() & status::FEATURES_OK == 0 {
            self.fail();
            return Err(VirtioError::FeaturesRejected);
        }
        self.features = accepted;
        Ok(accepted)
    }

    /// Creates virtqueue `index` with at most `max_size` entries (rounded down to a power of
    /// two and to what the device supports) and hands it to the device.
    pub fn setup_queue(&self, index: u16, max_size: u16) -> Result<Virtqueue, VirtioError> {
        self.regs.write32(QUEUE_SEL, index as u32);
        if self.regs.read32(QUEUE_READY) != 0 {
            return Err(VirtioError::QueueUnavailable);
        }
        let dev_max = self.regs.read32(QUEUE_NUM_MAX).min(u16::MAX as u32) as u16;
        let n = dev_max.min(max_size);
        if n == 0 {
            return Err(VirtioError::QueueUnavailable);
        }
        // Split rings must be a power of two in size.
        let size = 1u16 << (15 - n.leading_zeros() as u16);
        let vq = Virtqueue::new(
            index,
            size,
            self.has_feature(feature::RING_EVENT_IDX),
            Some(self.regs),
        )
        .ok_or(VirtioError::NoMemory)?;
        self.regs.write32(QUEUE_NUM, size as u32);
        let (d, a, u) = (vq.desc_pa(), vq.avail_pa(), vq.used_pa());
        self.regs.write32(QUEUE_DESC_LOW, d as u32);
        self.regs.write32(QUEUE_DESC_HIGH, (d >> 32) as u32);
        self.regs.write32(QUEUE_DRIVER_LOW, a as u32);
        self.regs.write32(QUEUE_DRIVER_HIGH, (a >> 32) as u32);
        self.regs.write32(QUEUE_DEVICE_LOW, u as u32);
        self.regs.write32(QUEUE_DEVICE_HIGH, (u >> 32) as u32);
        // Ring memory was zeroed before the device learns about it.
        fence(Ordering::SeqCst);
        self.regs.write32(QUEUE_READY, 1);
        Ok(vq)
    }

    /// Final step of initialisation: the device may now use its queues and raise interrupts.
    pub fn driver_ok(&self) {
        fence(Ordering::SeqCst);
        self.add_status(status::DRIVER_OK);
    }

    /// Reads and acknowledges the interrupt status (2 register accesses). Must run before the
    /// queues are drained: anything the device signals after the ack raises a new edge.
    #[inline]
    pub fn ack_interrupt(&self) -> u32 {
        let s = self.regs.read32(INTERRUPT_STATUS);
        if s != 0 {
            self.regs.write32(INTERRUPT_ACK, s);
        }
        // Order the ack before the reads of ring memory that follow.
        fence(Ordering::SeqCst);
        s
    }

    pub fn config_generation(&self) -> u32 {
        self.regs.read32(CONFIG_GENERATION)
    }

    pub fn config_read8(&self, off: usize) -> u8 {
        self.regs.read8(CONFIG + off)
    }

    pub fn config_read16(&self, off: usize) -> u16 {
        self.regs.read16(CONFIG + off)
    }

    pub fn config_read32(&self, off: usize) -> u32 {
        self.regs.read32(CONFIG + off)
    }

    /// 64-bit config fields are read as two 32-bit halves; use inside [`read_config`].
    pub fn config_read64(&self, off: usize) -> u64 {
        self.config_read32(off) as u64 | (self.config_read32(off + 4) as u64) << 32
    }

    pub fn config_write8(&self, off: usize, v: u8) {
        self.regs.write8(CONFIG + off, v);
    }

    pub fn config_write32(&self, off: usize, v: u32) {
        self.regs.write32(CONFIG + off, v);
    }

    /// Runs `f` until it observed a consistent snapshot of the config space (the generation
    /// counter did not change underneath it). The device changes config rarely, so this
    /// normally runs `f` once.
    pub fn read_config<T>(&self, mut f: impl FnMut(&Self) -> T) -> T {
        loop {
            let g = self.config_generation();
            let v = f(self);
            if self.config_generation() == g {
                return v;
            }
        }
    }
}
