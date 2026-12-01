//! The transport a virtio device sits behind (virtio-mmio or virtio-pci), as one type for the
//! drivers.
//!
//! A struct around a two-variant enum rather than a trait: the device drivers stay
//! non-generic (one copy of each in the kernel, no vtables), the per-variant `match` only runs
//! on set-up and config paths, and the two hot paths never dispatch at all: a queue's
//! notification register is resolved once into a [`Notify`] the [`Virtqueue`] owns, and an
//! interrupt is acknowledged with one MMIO read+write (virtio-mmio) or an atomic swap of what
//! the PCI interrupt trampoline recorded. Status/feature negotiation and queue set-up are
//! written once here, over a handful of per-transport register accessors.

use core::fmt;
use core::sync::atomic::{Ordering, fence};

use crate::drivers::pci;
use crate::irq;
use crate::mm::mmio::MmioRegion;

use super::VirtioError;
use super::mmio::MmioTransport;
use super::pci::PciTransport;
use super::queue::{Notify, Virtqueue};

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

/// Interrupt status bits (what [`Transport::ack_interrupt`] returns).
pub const INT_USED_BUFFER: u32 = 1;
pub const INT_CONFIG_CHANGE: u32 = 2;

pub(super) enum Bus {
    Mmio(MmioTransport),
    Pci(PciTransport),
}

/// Where a device is, for logs.
#[derive(Clone, Copy, Debug)]
pub enum Location {
    Mmio(u64),
    Pci(pci::Address),
}

impl fmt::Display for Location {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Location::Mmio(pa) => write!(f, "{pa:#x}"),
            Location::Pci(a) => write!(f, "pci {a}"),
        }
    }
}

/// One virtio device, whatever its transport.
pub struct Transport {
    pub(super) bus: Bus,
    device_id: u32,
    features: u64,
    /// Device-specific configuration (absent for devices without one).
    cfg: Option<MmioRegion>,
}

impl Transport {
    pub(super) fn new(bus: Bus, device_id: u32, cfg: Option<MmioRegion>) -> Transport {
        Transport {
            bus,
            device_id,
            features: 0,
            cfg,
        }
    }

    pub fn device_id(&self) -> u32 {
        self.device_id
    }

    pub fn location(&self) -> Location {
        match &self.bus {
            Bus::Mmio(m) => Location::Mmio(m.base_pa()),
            Bus::Pci(p) => Location::Pci(p.address()),
        }
    }

    /// Features accepted by both sides after [`negotiate`](Self::negotiate).
    pub fn features(&self) -> u64 {
        self.features
    }

    pub fn has_feature(&self, f: u64) -> bool {
        self.features & f == f
    }

    fn status(&self) -> u32 {
        match &self.bus {
            Bus::Mmio(m) => m.status(),
            Bus::Pci(p) => p.status(),
        }
    }

    fn set_status(&self, v: u32) {
        match &self.bus {
            Bus::Mmio(m) => m.set_status(v),
            Bus::Pci(p) => p.set_status(v),
        }
    }

    fn add_status(&self, bits: u32) {
        self.set_status(self.status() | bits);
    }

    /// Marks the device as failed (the driver gave up on it).
    pub fn fail(&self) {
        self.add_status(status::FAILED);
    }

    /// Resets the device: it forgets its queues, features and (PCI) MSI-X vectors and stops
    /// DMA. The device reads back 0 once the reset is complete; QEMU resets synchronously, so
    /// this is a single check rather than a wait loop.
    pub fn reset(&self) -> Result<(), VirtioError> {
        self.set_status(0);
        if self.status() != 0 {
            return Err(VirtioError::DeviceError);
        }
        Ok(())
    }

    /// Resets the device, then ACKNOWLEDGE/DRIVER, feature negotiation and FEATURES_OK.
    /// `wanted` are the optional device-specific/transport features the driver supports;
    /// VERSION_1 is always required. Returns the accepted set.
    pub fn negotiate(&mut self, wanted: u64) -> Result<u64, VirtioError> {
        self.reset()?;
        self.add_status(status::ACKNOWLEDGE);
        self.add_status(status::DRIVER);
        let mut dev = 0u64;
        for sel in 0..2u32 {
            let f = match &self.bus {
                Bus::Mmio(m) => m.device_features(sel),
                Bus::Pci(p) => p.device_features(sel),
            };
            dev |= (f as u64) << (32 * sel);
        }
        if dev & feature::VERSION_1 == 0 {
            self.fail();
            return Err(VirtioError::Legacy);
        }
        let accepted = dev & (wanted | feature::VERSION_1);
        for sel in 0..2u32 {
            let v = (accepted >> (32 * sel)) as u32;
            match &self.bus {
                Bus::Mmio(m) => m.set_driver_features(sel, v),
                Bus::Pci(p) => p.set_driver_features(sel, v),
            }
        }
        self.add_status(status::FEATURES_OK);
        if self.status() & status::FEATURES_OK == 0 {
            self.fail();
            return Err(VirtioError::FeaturesRejected);
        }
        if let Bus::Pci(p) = &mut self.bus {
            // The reset cleared the configuration-change vector.
            p.set_config_vector();
        }
        self.features = accepted;
        Ok(accepted)
    }

    /// Creates virtqueue `index` with at most `max_size` entries (rounded down to a power of
    /// two and to what the device supports) and hands it to the device.
    pub fn setup_queue(&self, index: u16, max_size: u16) -> Result<Virtqueue, VirtioError> {
        let (enabled, dev_max, notify) = match &self.bus {
            Bus::Mmio(m) => m.select_queue(index),
            Bus::Pci(p) => p.select_queue(index),
        };
        if enabled {
            return Err(VirtioError::QueueUnavailable);
        }
        let n = dev_max.min(max_size);
        let notify: Notify = notify.ok_or(VirtioError::QueueUnavailable)?;
        if n == 0 {
            return Err(VirtioError::QueueUnavailable);
        }
        // Split rings must be a power of two in size.
        let size = 1u16 << (15 - n.leading_zeros() as u16);
        let vq = Virtqueue::new(
            index,
            size,
            self.has_feature(feature::RING_EVENT_IDX),
            Some(notify),
        )
        .ok_or(VirtioError::NoMemory)?;
        let rings = (vq.desc_pa(), vq.avail_pa(), vq.used_pa());
        match &self.bus {
            Bus::Mmio(m) => m.set_queue(size, rings),
            Bus::Pci(p) => p.set_queue(size, rings)?,
        }
        // Ring memory was zeroed before the device learns about it.
        fence(Ordering::SeqCst);
        match &self.bus {
            Bus::Mmio(m) => m.enable_queue(),
            Bus::Pci(p) => p.enable_queue(),
        }
        Ok(vq)
    }

    /// Final step of initialisation: the device may now use its queues and raise interrupts.
    pub fn driver_ok(&self) {
        fence(Ordering::SeqCst);
        self.add_status(status::DRIVER_OK);
    }

    /// Installs the device's interrupt handler (`ctx` passed back verbatim): the GIC line of a
    /// virtio-mmio slot, or the PCI function's MSI-X vectors / shared INTx line.
    pub(super) fn register_irq(
        &'static self,
        handler: irq::Handler,
        ctx: usize,
    ) -> Result<(), VirtioError> {
        match &self.bus {
            Bus::Mmio(m) => irq::register_spec(m.irq(), handler, ctx).map_err(|_| VirtioError::Irq),
            Bus::Pci(p) => p.register_irq(handler, ctx),
        }
    }

    /// Reads and acknowledges the interrupt status ([`INT_USED_BUFFER`],
    /// [`INT_CONFIG_CHANGE`]). Must run before the queues are drained: anything the device
    /// signals after the ack raises a new interrupt.
    #[inline]
    pub fn ack_interrupt(&self) -> u32 {
        let s = match &self.bus {
            Bus::Mmio(m) => m.ack_interrupt(),
            Bus::Pci(p) => p.take_interrupt(),
        };
        // Order the ack before the reads of ring memory that follow.
        fence(Ordering::SeqCst);
        s
    }

    pub fn config_generation(&self) -> u32 {
        match &self.bus {
            Bus::Mmio(m) => m.config_generation(),
            Bus::Pci(p) => p.config_generation(),
        }
    }

    /// The config window if `[off, off + size)` lies inside it. A device with a shorter
    /// configuration than the driver expects reads as zeros instead of faulting.
    fn cfg_at(&self, off: usize, size: usize) -> Option<MmioRegion> {
        self.cfg.filter(|r| off + size <= r.len())
    }

    pub fn config_read8(&self, off: usize) -> u8 {
        self.cfg_at(off, 1).map_or(0, |r| r.read8(off))
    }

    pub fn config_read16(&self, off: usize) -> u16 {
        self.cfg_at(off, 2).map_or(0, |r| r.read16(off))
    }

    pub fn config_read32(&self, off: usize) -> u32 {
        self.cfg_at(off, 4).map_or(0, |r| r.read32(off))
    }

    /// 64-bit config fields are read as two 32-bit halves; use inside [`read_config`].
    pub fn config_read64(&self, off: usize) -> u64 {
        self.config_read32(off) as u64 | (self.config_read32(off + 4) as u64) << 32
    }

    pub fn config_write8(&self, off: usize, v: u8) {
        if let Some(r) = self.cfg_at(off, 1) {
            r.write8(off, v);
        }
    }

    pub fn config_write32(&self, off: usize, v: u32) {
        if let Some(r) = self.cfg_at(off, 4) {
            r.write32(off, v);
        }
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

impl Drop for Transport {
    /// Only reached when a probe gives up (working devices are leaked): stop the device before
    /// the queue memory it may still write is freed and reused.
    fn drop(&mut self) {
        let _ = self.reset();
        if let Bus::Pci(p) = &self.bus {
            p.shutdown();
        }
    }
}
