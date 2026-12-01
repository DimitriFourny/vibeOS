//! virtio-pci transport, modern interface (virtio 1.x) only.
//!
//! A function with vendor 0x1AF4 is a modern device (IDs 0x1040 + type) or a transitional
//! one (0x1000..0x103f, type in the subsystem ID: QEMU's default on a conventional bus). Both
//! carry vendor capabilities pointing into memory BARs: common configuration, notification
//! area, ISR byte and device configuration; a function without them is legacy-only and
//! skipped. The legacy I/O BAR of a transitional device is never touched.
//!
//! Interrupts: two MSI-X vectors when the platform has an MSI frame we drive (0 =
//! configuration change, 1 = every queue), otherwise the function's INTx line, shared and
//! level-triggered, where the trampoline reads (and so clears and deasserts) the ISR byte and
//! returns early when the interrupt was another device's. Either way the trampoline records
//! the cause for the driver's [`Transport::ack_interrupt`], so drivers are bus-agnostic.

use core::sync::atomic::{AtomicU32, Ordering};

use crate::drivers::pci::{self, PciDevice, config::cap};
use crate::dtb::IrqSpec;
use crate::irq::Handler;
use crate::mm::mmio::MmioRegion;
use crate::{bootargs, warn};

use super::VirtioError;
use super::queue::Notify;
use super::transport::{Bus, INT_CONFIG_CHANGE, INT_USED_BUFFER, Transport};

const VENDOR_VIRTIO: u16 = 0x1af4;

// Common configuration structure.
const DEVICE_FEATURE_SELECT: usize = 0x00;
const DEVICE_FEATURE: usize = 0x04;
const DRIVER_FEATURE_SELECT: usize = 0x08;
const DRIVER_FEATURE: usize = 0x0c;
const CONFIG_MSIX_VECTOR: usize = 0x10;
const NUM_QUEUES: usize = 0x12;
const DEVICE_STATUS: usize = 0x14;
const CONFIG_GENERATION: usize = 0x15;
const QUEUE_SELECT: usize = 0x16;
const QUEUE_SIZE: usize = 0x18;
const QUEUE_MSIX_VECTOR: usize = 0x1a;
const QUEUE_ENABLE: usize = 0x1c;
const QUEUE_NOTIFY_OFF: usize = 0x1e;
const QUEUE_DESC: usize = 0x20;
const QUEUE_DRIVER: usize = 0x28;
const QUEUE_DEVICE: usize = 0x30;
const COMMON_LEN: usize = 0x38;

// `cfg_type` of the vendor capabilities.
const CAP_COMMON: u8 = 1;
const CAP_NOTIFY: u8 = 2;
const CAP_ISR: u8 = 3;
const CAP_DEVICE: u8 = 4;

const NO_VECTOR: u16 = 0xffff;
const CONFIG_VECTOR: u16 = 0;
const QUEUE_VECTOR: u16 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IrqMode {
    /// First INTID of the two MSI-X vectors.
    Msix(u32),
    Intx(IrqSpec),
}

pub struct PciTransport {
    /// `None` only for self-tests over fake registers.
    dev: Option<&'static PciDevice>,
    common: MmioRegion,
    notify: MmioRegion,
    notify_mul: u32,
    isr: MmioRegion,
    mode: IrqMode,
    /// Interrupt causes recorded by the trampoline, taken by `take_interrupt`.
    pending: AtomicU32,
}

/// The virtio device type of a PCI function, if it is a virtio device.
pub fn device_type(d: &PciDevice) -> Option<u32> {
    if d.ids.vendor != VENDOR_VIRTIO {
        return None;
    }
    match d.ids.device {
        0x1040..=0x107f => Some((d.ids.device - 0x1040) as u32),
        0x1000..=0x103f => Some(d.ids.subsys_device as u32),
        _ => None,
    }
}

/// A virtio structure: (BAR, offset, length[, notify multiplier]).
#[derive(Clone, Copy)]
struct Region {
    bar: u8,
    off: u32,
    len: u32,
}

impl Region {
    fn map(&self, d: &PciDevice, min: usize) -> Option<MmioRegion> {
        let len = self.len as usize;
        if len < min {
            return None;
        }
        d.map_bar_range(self.bar as usize, self.off as u64, len)
            .ok()
    }
}

impl PciTransport {
    /// Sets up the transport of a (claimed) virtio function: finds and maps its structures,
    /// enables it and picks the interrupt mode. Leaves the device itself alone (the driver's
    /// `negotiate` resets it).
    pub fn probe(d: &'static PciDevice, device_id: u32) -> Result<Transport, VirtioError> {
        // The first usable structure of each type wins (virtio 1.2, 4.1.4.1).
        let mut found: [Option<Region>; 5] = [None; 5];
        let mut mul = 0;
        for (id, off) in d.capabilities() {
            if id != cap::VENDOR {
                continue;
            }
            let ty = (d.read32(off) >> 24) as u8;
            let bar = d.read32(off + 4) as u8;
            let usable = bar < 6 && d.bar(bar as usize).is_some_and(|b| b.assigned);
            if !(CAP_COMMON..=CAP_DEVICE).contains(&ty) || !usable || found[ty as usize].is_some() {
                continue;
            }
            found[ty as usize] = Some(Region {
                bar,
                off: d.read32(off + 8),
                len: d.read32(off + 12),
            });
            if ty == CAP_NOTIFY {
                mul = d.read32(off + 16);
            }
        }
        let Some(common) = found[CAP_COMMON as usize] else {
            return Err(VirtioError::Legacy);
        };
        d.enable().map_err(|_| VirtioError::NoMemory)?;
        let (Some(common), Some(notify), Some(isr)) = (
            common.map(d, COMMON_LEN),
            found[CAP_NOTIFY as usize].and_then(|r| r.map(d, 2)),
            found[CAP_ISR as usize].and_then(|r| r.map(d, 1)),
        ) else {
            d.disable_bus_master();
            return Err(VirtioError::DeviceError);
        };
        let cfg = found[CAP_DEVICE as usize].and_then(|r| r.map(d, 1));
        let msix = !matches!(bootargs::value("pci"), Some("nomsi"))
            && d.msix_vectors().is_some_and(|n| n > QUEUE_VECTOR);
        let mode = match msix.then(|| d.enable_msix(QUEUE_VECTOR + 1)) {
            Some(Ok(first)) => IrqMode::Msix(first),
            _ => match d.intx() {
                Some(s) => IrqMode::Intx(s),
                None => {
                    d.disable_bus_master();
                    return Err(VirtioError::Irq);
                }
            },
        };
        let p = PciTransport {
            dev: Some(d),
            common,
            notify,
            notify_mul: mul,
            isr,
            mode,
            pending: AtomicU32::new(0),
        };
        Ok(Transport::new(Bus::Pci(p), device_id, cfg))
    }

    /// A transport over already mapped structures, interrupts on `intx` (self-tests).
    #[cfg(feature = "selftest")]
    pub(super) fn from_regions(
        common: MmioRegion,
        notify: MmioRegion,
        notify_mul: u32,
        isr: MmioRegion,
        cfg: Option<MmioRegion>,
        device_id: u32,
        intx: IrqSpec,
    ) -> Transport {
        let p = PciTransport {
            dev: None,
            common,
            notify,
            notify_mul,
            isr,
            mode: IrqMode::Intx(intx),
            pending: AtomicU32::new(0),
        };
        Transport::new(Bus::Pci(p), device_id, cfg)
    }

    pub fn address(&self) -> pci::Address {
        self.dev.map_or(
            pci::Address {
                bus: 0xff,
                dev: 0,
                func: 0,
            },
            |d| d.address,
        )
    }

    /// Whether the device interrupts through MSI-X (else INTx).
    pub fn uses_msix(&self) -> bool {
        matches!(self.mode, IrqMode::Msix(_))
    }

    pub(super) fn status(&self) -> u32 {
        self.common.read8(DEVICE_STATUS) as u32
    }

    pub(super) fn set_status(&self, v: u32) {
        self.common.write8(DEVICE_STATUS, v as u8);
    }

    pub(super) fn device_features(&self, sel: u32) -> u32 {
        self.common.write32(DEVICE_FEATURE_SELECT, sel);
        self.common.read32(DEVICE_FEATURE)
    }

    pub(super) fn set_driver_features(&self, sel: u32, v: u32) {
        self.common.write32(DRIVER_FEATURE_SELECT, sel);
        self.common.write32(DRIVER_FEATURE, v);
    }

    /// After a reset: route configuration changes to their vector. A device that refuses
    /// the vector gets INTx instead.
    pub(super) fn set_config_vector(&mut self) {
        if let IrqMode::Msix(_) = self.mode {
            self.common.write16(CONFIG_MSIX_VECTOR, CONFIG_VECTOR);
            if self.common.read16(CONFIG_MSIX_VECTOR) != CONFIG_VECTOR
                && let Some(d) = self.dev
            {
                warn!(
                    "virtio: pci {}: MSI-X vector refused, using INTx",
                    d.address
                );
                d.disable_msix();
                if let Some(s) = d.intx() {
                    self.mode = IrqMode::Intx(s);
                }
            }
        }
    }

    /// Selects queue `index`: (already live, device maximum size, notification register).
    pub(super) fn select_queue(&self, index: u16) -> (bool, u16, Option<Notify>) {
        if index >= self.common.read16(NUM_QUEUES) {
            return (false, 0, None);
        }
        self.common.write16(QUEUE_SELECT, index);
        let off = self.common.read16(QUEUE_NOTIFY_OFF) as usize * self.notify_mul as usize;
        let notify = (off + 2 <= self.notify.len())
            .then(|| Notify::new(self.notify.subregion(off, 2), false));
        (
            self.common.read16(QUEUE_ENABLE) != 0,
            self.common.read16(QUEUE_SIZE),
            notify,
        )
    }

    pub(super) fn set_queue(&self, size: u16, rings: (u64, u64, u64)) -> Result<(), VirtioError> {
        self.common.write16(QUEUE_SIZE, size);
        if let IrqMode::Msix(_) = self.mode {
            self.common.write16(QUEUE_MSIX_VECTOR, QUEUE_VECTOR);
            if self.common.read16(QUEUE_MSIX_VECTOR) == NO_VECTOR {
                return Err(VirtioError::Irq);
            }
        }
        // 64-bit fields as two 32-bit halves (QEMU's common window takes at most 4 bytes).
        for (off, v) in [
            (QUEUE_DESC, rings.0),
            (QUEUE_DRIVER, rings.1),
            (QUEUE_DEVICE, rings.2),
        ] {
            self.common.write32(off, v as u32);
            self.common.write32(off + 4, (v >> 32) as u32);
        }
        Ok(())
    }

    pub(super) fn enable_queue(&self) {
        self.common.write16(QUEUE_ENABLE, 1);
    }

    pub(super) fn config_generation(&self) -> u32 {
        self.common.read8(CONFIG_GENERATION) as u32
    }

    #[inline]
    pub(super) fn take_interrupt(&self) -> u32 {
        self.pending.swap(0, Ordering::AcqRel)
    }

    pub(super) fn register_irq(
        &'static self,
        handler: Handler,
        ctx: usize,
    ) -> Result<(), VirtioError> {
        let tramp = |cause| {
            super::leak(Trampoline {
                t: self,
                handler,
                ctx,
                cause,
            }) as *const Trampoline as usize
        };
        let r = match self.mode {
            IrqMode::Msix(first) => pci::register_msi(
                first + CONFIG_VECTOR as u32,
                trampoline,
                tramp(INT_CONFIG_CHANGE),
            )
            .and_then(|_| {
                pci::register_msi(
                    first + QUEUE_VECTOR as u32,
                    trampoline,
                    tramp(INT_USED_BUFFER),
                )
            }),
            IrqMode::Intx(spec) => pci::register_intx(spec, trampoline, tramp(0)),
        };
        r.map_err(|_| VirtioError::Irq)
    }

    /// The device gave up: no more DMA or interrupts from it.
    pub(super) fn shutdown(&self) {
        if let Some(d) = self.dev {
            d.disable_bus_master();
        }
    }
}

pub(super) struct Trampoline {
    pub(super) t: &'static PciTransport,
    pub(super) handler: Handler,
    pub(super) ctx: usize,
    /// What the vector means; 0: INTx, read the ISR byte to find out (and whether it is ours).
    pub(super) cause: u32,
}

pub(super) fn trampoline(intid: u32, ctx: usize) {
    // SAFETY: `ctx` is a leaked `Trampoline` (see `register_irq`).
    let tr = unsafe { &*(ctx as *const Trampoline) };
    let cause = if tr.cause == 0 {
        // Reading the ISR clears it and deasserts the line.
        let isr = tr.t.isr.read8(0) as u32 & (INT_USED_BUFFER | INT_CONFIG_CHANGE);
        if isr == 0 {
            return; // another device on the shared line
        }
        isr
    } else {
        tr.cause
    };
    tr.t.pending.fetch_or(cause, Ordering::AcqRel);
    (tr.handler)(intid, tr.ctx);
}
