//! virtio over MMIO: device discovery, the transport, split virtqueues and device drivers.
//!
//! Adding a device type = one file with a `DRIVER: Driver` entry (device ID + probe function)
//! and one line in [`DRIVERS`]. A probe function receives a [`Transport`] for its slot and
//! typically: `negotiate` features, `setup_queue`s, register the slot's IRQ, `driver_ok`, then
//! publish the device through the matching kernel API (`display`, `input`, `block`, ...).
//! Drivers live for the lifetime of the kernel (`Box::leak`), which keeps IRQ contexts simple.

pub mod blk;
pub mod dma;
pub mod gpu;
pub mod input;
pub mod mmio;
pub mod net;
pub mod queue;
pub mod rng;
#[cfg(feature = "selftest")]
mod tests;

use alloc::boxed::Box;
use alloc::vec::Vec;

pub use mmio::Transport;
pub use queue::{Buf, Virtqueue};

use crate::time::Instant;
use crate::{bootargs, dtb, info, irq, warn};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VirtioError {
    NotVirtio,
    /// Legacy (version 1) interface: QEMU needs `-global virtio-mmio.force-legacy=false`.
    Legacy,
    FeaturesRejected,
    QueueUnavailable,
    NoMemory,
    /// The device returned an error or behaved out of spec.
    DeviceError,
    Irq,
}

/// A device driver: virtio device ID and probe function (each driver file exports a `const DRIVER`).
pub struct Driver {
    pub device_id: u32,
    pub name: &'static str,
    pub probe: fn(Transport) -> Result<(), VirtioError>,
}

/// Every virtio driver in the kernel.
static DRIVERS: &[Driver] = &[
    blk::DRIVER,
    gpu::DRIVER,
    input::DRIVER,
    net::DRIVER,
    rng::DRIVER,
];

pub mod device_id {
    pub const NET: u32 = 1;
    pub const BLOCK: u32 = 2;
    pub const CONSOLE: u32 = 3;
    pub const RNG: u32 = 4;
    pub const GPU: u32 = 16;
    pub const INPUT: u32 = 18;
    pub const SOUND: u32 = 25;
}

/// Registers `handler` for the device's interrupt with `dev` (a leaked, `'static` driver
/// object) as context.
pub fn register_irq<T>(
    t: &Transport,
    handler: irq::Handler,
    dev: &'static T,
) -> Result<(), VirtioError> {
    irq::register_spec(t.irq(), handler, dev as *const T as usize).map_err(|_| VirtioError::Irq)
}

/// Recovers the driver object registered by [`register_irq`].
///
/// # Safety
/// `ctx` must be the context passed to `register_irq` for a `T`.
pub unsafe fn irq_ctx<T>(ctx: usize) -> &'static T {
    // SAFETY: guaranteed by the caller: `ctx` is a pointer to a leaked (permanent) `T`.
    unsafe { &*(ctx as *const T) }
}

/// Leaks a driver object so it can serve as a `'static` IRQ context.
pub fn leak<T>(v: T) -> &'static T {
    Box::leak(Box::new(v))
}

/// Late-init stage: probes every virtio-mmio slot in the device tree.
pub fn init() {
    let t0 = Instant::now();
    let fdt = dtb::get();
    let mut found = 0;
    // QEMU fills slots from the highest address down, in command-line order: probing in
    // descending address order makes discovery order match the command line (vda = first
    // -drive, ...).
    let mut slots: Vec<_> = fdt
        .find_compatible("virtio,mmio")
        .filter_map(|n| Some((n.reg().next()?, n.interrupts().next()?)))
        .collect();
    slots.sort_unstable_by_key(|&((pa, _), _)| core::cmp::Reverse(pa));
    for ((pa, len), irq) in slots {
        let t = match Transport::probe(pa, len, irq) {
            Ok(Some(t)) => t,
            Ok(None) => continue,
            Err(VirtioError::Legacy) => {
                warn!(
                    "virtio: legacy device at {:#x} ignored (QEMU: -global virtio-mmio.force-legacy=false)",
                    pa
                );
                continue;
            }
            Err(e) => {
                warn!("virtio: {:#x}: {:?}", pa, e);
                continue;
            }
        };
        found += 1;
        let id = t.device_id();
        match DRIVERS.iter().find(|d| d.device_id == id) {
            Some(d) => {
                let ts = Instant::now();
                match (d.probe)(t) {
                    Ok(()) => crate::debug!(
                        "virtio: {} at {:#x} ready in {} us",
                        d.name,
                        pa,
                        ts.elapsed().as_micros()
                    ),
                    Err(e) => warn!("virtio: {} at {:#x} failed: {:?}", d.name, pa, e),
                }
            }
            None => info!("virtio: no driver for device type {} at {:#x}", id, pa),
        }
    }
    info!(
        "virtio: {} device(s) probed in {} us",
        found,
        t0.elapsed().as_micros()
    );
    if bootargs::has("gfxdemo") {
        #[cfg(feature = "selftest")]
        super::gfxdemo::start();
        #[cfg(not(feature = "selftest"))]
        warn!("gfxdemo: not built into this kernel (built without the `selftest` feature)");
    }
}
