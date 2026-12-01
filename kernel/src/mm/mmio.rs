//! Typed access to memory-mapped device registers.
//!
//! All accessors compile to a single `ldr`/`str` with an immediate-free base register, so the
//! hypervisor always gets a valid syndrome (ISV=1) when it has to emulate the access (HVF cannot
//! emulate e.g. post-indexed or pair accesses to MMIO).

use core::arch::asm;

use crate::mm::addr::VirtAddr;

/// A mapped MMIO window. Cheap to copy; bounds-checked accessors.
#[derive(Clone, Copy, Debug)]
pub struct MmioRegion {
    base: usize,
    len: usize,
}

impl MmioRegion {
    /// # Safety
    /// `[base, base+len)` must be mapped as device memory for the lifetime of the kernel (or of
    /// every copy of the returned value).
    pub const unsafe fn from_raw(base: usize, len: usize) -> Self {
        Self { base, len }
    }

    pub fn base(&self) -> VirtAddr {
        VirtAddr::new(self.base)
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Sub-window `[off, off+len)`.
    pub fn subregion(&self, off: usize, len: usize) -> MmioRegion {
        assert!(
            off.checked_add(len).is_some_and(|e| e <= self.len),
            "MMIO subregion out of bounds"
        );
        MmioRegion {
            base: self.base + off,
            len,
        }
    }

    #[inline(always)]
    fn addr(&self, off: usize, size: usize) -> usize {
        assert!(
            off + size <= self.len && off.is_multiple_of(size),
            "MMIO access out of bounds/misaligned"
        );
        self.base + off
    }

    #[inline]
    pub fn read8(&self, off: usize) -> u8 {
        let a = self.addr(off, 1);
        let v: u32;
        // SAFETY: `a` is inside the mapped device window (checked above).
        unsafe {
            asm!("ldrb {0:w}, [{1}]", out(reg) v, in(reg) a, options(nostack, preserves_flags))
        };
        v as u8
    }

    #[inline]
    pub fn write8(&self, off: usize, val: u8) {
        let a = self.addr(off, 1);
        // SAFETY: as in `read8`.
        unsafe {
            asm!("strb {0:w}, [{1}]", in(reg) val as u32, in(reg) a, options(nostack, preserves_flags))
        };
    }

    #[inline]
    pub fn read16(&self, off: usize) -> u16 {
        let a = self.addr(off, 2);
        let v: u32;
        // SAFETY: as in `read8`.
        unsafe {
            asm!("ldrh {0:w}, [{1}]", out(reg) v, in(reg) a, options(nostack, preserves_flags))
        };
        v as u16
    }

    #[inline]
    pub fn write16(&self, off: usize, val: u16) {
        let a = self.addr(off, 2);
        // SAFETY: as in `read8`.
        unsafe {
            asm!("strh {0:w}, [{1}]", in(reg) val as u32, in(reg) a, options(nostack, preserves_flags))
        };
    }

    #[inline]
    pub fn read32(&self, off: usize) -> u32 {
        let a = self.addr(off, 4);
        let v: u32;
        // SAFETY: as in `read8`.
        unsafe {
            asm!("ldr {0:w}, [{1}]", out(reg) v, in(reg) a, options(nostack, preserves_flags))
        };
        v
    }

    #[inline]
    pub fn write32(&self, off: usize, val: u32) {
        let a = self.addr(off, 4);
        // SAFETY: as in `read8`.
        unsafe {
            asm!("str {0:w}, [{1}]", in(reg) val, in(reg) a, options(nostack, preserves_flags))
        };
    }

    #[inline]
    pub fn read64(&self, off: usize) -> u64 {
        let a = self.addr(off, 8);
        let v: u64;
        // SAFETY: as in `read8`.
        unsafe { asm!("ldr {0}, [{1}]", out(reg) v, in(reg) a, options(nostack, preserves_flags)) };
        v
    }

    #[inline]
    pub fn write64(&self, off: usize, val: u64) {
        let a = self.addr(off, 8);
        // SAFETY: as in `read8`.
        unsafe {
            asm!("str {0}, [{1}]", in(reg) val, in(reg) a, options(nostack, preserves_flags))
        };
    }
}
