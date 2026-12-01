//! Kernel virtual address space layout (TTBR1, upper half, 48-bit).
//!
//! ```text
//! 0x0000_0000_0000_0000 .. 0x0000_ffff_ffff_ffff   user (TTBR0, per process, ASID-tagged)
//! 0xffff_0000_0000_0000 .. +128 TiB                 direct map of all RAM (PA + base), RW, XN
//! 0xffff_8000_0000_0000 .. +1 TiB                   ioremap window (device MMIO)
//! 0xffff_9000_0000_0000 .. +1 TiB                   kernel stacks (64 KiB slots, 32 KiB guard)
//! 0xffff_a000_0000_0000 .. +1 TiB                   vmap window (general kernel mappings)
//! 0xffff_ffff_8000_0000 .. +1 GiB                   kernel image (W^X per section)
//! ```

pub const DIRECT_MAP_BASE: usize = 0xffff_0000_0000_0000;
pub const DIRECT_MAP_SIZE: usize = 0x0000_8000_0000_0000;

pub const IOREMAP_BASE: usize = 0xffff_8000_0000_0000;
pub const IOREMAP_SIZE: usize = 1 << 40;

pub const KSTACK_BASE: usize = 0xffff_9000_0000_0000;
pub const KSTACK_AREA_SIZE: usize = 1 << 40;
/// Each kernel stack slot: lower half unmapped guard, upper half stack. 64 KiB alignment is
/// relied upon by the exception-entry overflow check (bit 15 of SP).
pub const KSTACK_SLOT: usize = 64 * 1024;
pub const KSTACK_SIZE: usize = 32 * 1024;

pub const VMAP_BASE: usize = 0xffff_a000_0000_0000;
pub const VMAP_SIZE: usize = 1 << 40;

pub const KERNEL_VBASE: usize = 0xffff_ffff_8000_0000;

/// Top of the user half (exclusive).
pub const USER_END: usize = 0x0001_0000_0000_0000;
