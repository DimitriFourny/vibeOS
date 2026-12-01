//! Device drivers and the kernel-internal device APIs built on them.
//!
//! * [`display`] — the primary display ([`display::DisplayDevice`]: mode, framebuffer pages,
//!   `present(rects)`, hardware cursor). Backed by virtio-gpu, else a linear framebuffer
//!   ([`lfb`]: firmware `simple-framebuffer`, QEMU `ramfb` through [`fw_cfg`]).
//! * [`input`] — unified, timestamped evdev-style event stream ([`input::InputQueue`]).
//!   Backed by virtio-input (keyboard, tablet, mouse).
//! * [`block`] — [`block::BlockDevice`] trait + registry. Backed by virtio-blk, and by
//!   [`partition`] for vibeOS GPT partitions (the data volume of a UEFI boot disk).
//! * [`entropy`] — random bytes from the host (virtio-rng), when present.
//! * [`rtc`] — wall-clock time from the PL031 real-time clock, when present.
//! * [`virtio`] — the virtio-mmio transport, split virtqueues and the per-device drivers.
//!
//! Everything here is brought up by the `virtio` late-init stage ([`virtio::init`]), then the
//! `display` stage ([`display::init`]) picks a framebuffer fallback if virtio-gpu is absent.

pub mod block;
pub mod display;
pub mod entropy;
pub mod fw_cfg;
#[cfg(feature = "selftest")]
mod gfxdemo;
pub mod input;
pub mod lfb;
pub mod net;
pub mod observer;
pub mod partition;
pub mod rtc;
pub mod virtio;
