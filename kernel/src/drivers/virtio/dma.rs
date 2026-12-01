//! Device-visible memory: a zeroed run of physically contiguous pages with bounds-checked,
//! volatile typed access. Used for virtqueue rings, request headers and command buffers.
//!
//! The device (QEMU) accesses this memory concurrently, so we never form Rust references into
//! it: every access is a volatile read/write through a raw pointer of a plain-data type.

use crate::mm::PhysAddr;
use crate::mm::frame::{PAGE_SIZE, PhysPages};

/// Plain old data: every bit pattern is a valid value and there is no padding with meaning.
///
/// # Safety
/// Implementors must be `repr(C)`/primitive types valid for any bit pattern.
pub unsafe trait Pod: Copy {}

// SAFETY: primitive integers accept every bit pattern.
unsafe impl Pod for u8 {}
// SAFETY: as above.
unsafe impl Pod for u16 {}
// SAFETY: as above.
unsafe impl Pod for u32 {}
// SAFETY: as above.
unsafe impl Pod for u64 {}

pub struct DmaBuf {
    pages: PhysPages,
}

impl DmaBuf {
    /// Zeroed buffer of at least `bytes` bytes (whole pages).
    pub fn new(bytes: usize) -> Option<Self> {
        PhysPages::zeroed(bytes.div_ceil(PAGE_SIZE).max(1)).map(|pages| Self { pages })
    }

    pub fn len(&self) -> usize {
        self.pages.len()
    }

    /// Bus address of byte `off` (QEMU `virt` has no IOMMU: bus address = physical address).
    pub fn pa(&self, off: usize) -> PhysAddr {
        assert!(off <= self.len(), "DMA offset out of bounds");
        self.pages.pa().add(off)
    }

    /// Kernel virtual address of byte `off`.
    pub fn va(&self, off: usize) -> usize {
        assert!(off <= self.len(), "DMA offset out of bounds");
        self.pages.as_mut_ptr() as usize + off
    }

    #[inline]
    fn ptr<T>(&self, off: usize) -> *mut T {
        let size = core::mem::size_of::<T>();
        assert!(
            off.checked_add(size).is_some_and(|e| e <= self.len())
                && off.is_multiple_of(core::mem::align_of::<T>()),
            "DMA access out of bounds/misaligned"
        );
        (self.pages.as_mut_ptr() as usize + off) as *mut T
    }

    #[inline]
    pub fn write<T: Pod>(&self, off: usize, v: T) {
        let p = self.ptr::<T>(off);
        // SAFETY: in bounds and aligned (checked); the pages are owned by `self` and mapped
        // through the direct map; `T: Pod`.
        unsafe { p.write_volatile(v) };
    }

    #[inline]
    pub fn read<T: Pod>(&self, off: usize) -> T {
        let p = self.ptr::<T>(off);
        // SAFETY: as in `write`; any bit pattern is a valid `T`.
        unsafe { p.read_volatile() }
    }

    pub fn write_bytes(&self, off: usize, src: &[u8]) {
        assert!(
            off.checked_add(src.len()).is_some_and(|e| e <= self.len()),
            "DMA copy out of bounds"
        );
        // SAFETY: destination range checked above and owned by `self`; source is a valid slice
        // that cannot overlap device memory we own exclusively.
        unsafe {
            core::ptr::copy_nonoverlapping(
                src.as_ptr(),
                self.pages.as_mut_ptr().add(off),
                src.len(),
            )
        };
    }

    pub fn read_bytes(&self, off: usize, dst: &mut [u8]) {
        assert!(
            off.checked_add(dst.len()).is_some_and(|e| e <= self.len()),
            "DMA copy out of bounds"
        );
        // SAFETY: as in `write_bytes`, reversed.
        unsafe {
            core::ptr::copy_nonoverlapping(
                self.pages.as_mut_ptr().add(off),
                dst.as_mut_ptr(),
                dst.len(),
            )
        };
    }
}
