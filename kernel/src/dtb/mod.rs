//! The boot device tree. The parser itself is `vibe-fdt` (shared with the UEFI loader and host
//! tests): zero-allocation, bounds-checked; a malformed blob ends iteration instead of
//! panicking. This module owns the global instance.
//!
//! Typical driver use:
//! ```ignore
//! for node in dtb::get().find_compatible("virtio,mmio") {
//!     let (pa, len) = node.reg().next().unwrap();
//!     let irq = node.interrupts().next().unwrap(); // IrqSpec { intid, trigger }
//! }
//! ```

use crate::sync::Once;

pub use vibe_fdt::{DtbError, IrqSpec, Node, Trigger};

/// The boot device tree (it lives as long as the kernel).
pub type Fdt = vibe_fdt::Fdt<'static>;

static FDT: Once<Fdt> = Once::new();

/// The boot device tree; panics if called before [`init`].
pub fn get() -> &'static Fdt {
    FDT.get().expect("device tree not initialised")
}

/// Parses the blob at `virt` and publishes it as the global device tree.
///
/// # Safety
/// `virt` must point to a device tree blob that stays mapped and unmodified forever.
pub unsafe fn init(virt: *const u8) -> Result<&'static Fdt, DtbError> {
    // SAFETY: forwarded from the caller.
    let fdt = unsafe { from_ptr(virt)? };
    FDT.set(fdt).map_err(|_| DtbError::BadVersion)
}

/// Validates the blob at `ptr`.
///
/// # Safety
/// `ptr` must point to readable memory holding a DTB (at least its header, and then
/// `totalsize` bytes) that stays valid and unmodified forever.
pub unsafe fn from_ptr(ptr: *const u8) -> Result<Fdt, DtbError> {
    // SAFETY: the caller guarantees the header is readable.
    let hdr = unsafe { core::slice::from_raw_parts(ptr, vibe_fdt::HEADER_SIZE) };
    let total = vibe_fdt::total_size(hdr)?.max(vibe_fdt::HEADER_SIZE);
    // SAFETY: the caller guarantees `totalsize` bytes are readable for the kernel's lifetime.
    let data = unsafe { core::slice::from_raw_parts(ptr, total) };
    vibe_fdt::Fdt::new(data)
}
