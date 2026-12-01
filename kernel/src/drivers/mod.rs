//! Device drivers and the kernel-internal device APIs built on them.
//!
//! * [`display`] — the primary display ([`display::DisplayDevice`]: mode, framebuffer pages,
//!   `present(rects)`, hardware cursor). Backed by virtio-gpu.
//! * [`input`] — unified, timestamped evdev-style event stream ([`input::InputQueue`]).
//!   Backed by virtio-input (keyboard, tablet, mouse).
//! * [`block`] — [`block::BlockDevice`] trait + registry. Backed by virtio-blk.
//! * [`entropy`] — random bytes from the host (virtio-rng), when present.
//! * [`rtc`] — wall-clock time from the PL031 real-time clock, when present.
//! * [`virtio`] — the virtio-mmio transport, split virtqueues and the per-device drivers.
//!
//! Everything here is brought up by the `virtio` late-init stage ([`virtio::init`]).

pub mod block;
pub mod display;
pub mod entropy;
#[cfg(feature = "selftest")]
mod gfxdemo;
pub mod input;
pub mod net;
pub mod observer;
pub mod rtc;
pub mod virtio;
