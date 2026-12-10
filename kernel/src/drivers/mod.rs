//! Device drivers and the kernel-internal device APIs built on them.
//!
//! * [`display`] — the primary display ([`display::DisplayDevice`]: mode, framebuffer pages,
//!   `present(rects)`, hardware cursor). Backed by virtio-gpu, else a linear framebuffer
//!   ([`lfb`]: firmware `simple-framebuffer`, QEMU `ramfb` through [`fw_cfg`]).
//! * [`input`] — unified, timestamped evdev-style event stream ([`input::InputQueue`]).
//!   Backed by virtio-input (keyboard, tablet, mouse).
//! * [`block`] — [`block::BlockDevice`] trait + registry. Backed by virtio-blk, and by
//!   [`partition`] for vibeOS GPT partitions (the data volume of a UEFI boot disk).
//! * [`ramdisk`] — volatile RAM block device for `/data` on machines without a disk
//!   (`ramdata=<MiB>`).
//! * [`nbd`] — block device whose storage is an NBD export at the far end of a TCP
//!   connection, for `/data` (`nbd=<ip>:<port>[/<export>]`).
//! * [`entropy`] — random bytes from the host (virtio-rng), when present.
//! * [`rtc`] — wall-clock time from the PL031 real-time clock, when present.
//! * [`pci`] — PCI host bridges (ECAM), enumeration, BAR assignment, INTx and MSI-X.
//! * [`virtio`] — the virtio-mmio and virtio-pci transports, split virtqueues and the
//!   per-device drivers.
//!
//! Everything here is brought up by the `pci` late-init stage ([`pci::init`]: scan and resource
//! assignment, no drivers), then the `virtio` stage ([`virtio::init`]: devices on both buses),
//! then the `display` stage ([`display::init`]) picks a framebuffer fallback if virtio-gpu is
//! absent.

pub mod apple;
pub mod block;
pub mod display;
pub mod entropy;
pub mod fw_cfg;
#[cfg(feature = "selftest")]
mod gfxdemo;
pub mod input;
pub mod lfb;
pub mod nbd;
pub mod net;
pub mod observer;
pub mod partition;
pub mod pci;
pub mod ramdisk;
pub mod rtc;
pub mod virtio;
