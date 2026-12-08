//! Virtual memory: the kernel address space (TTBR1), MMIO mapping, and user address spaces
//! (TTBR0).

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::arch::mmu::{self, MapError, MapFlags, PAGE_SIZE, PageTable};
use crate::mm::addr::{PhysAddr, VirtAddr};
use crate::mm::asid;
use crate::mm::layout::*;
use crate::mm::mmio::MmioRegion;
use crate::sync::{Once, SpinLock, SpinLockGuard};

static KERNEL_SPACE: Once<SpinLock<PageTable>> = Once::new();
static IOREMAP_NEXT: AtomicUsize = AtomicUsize::new(IOREMAP_BASE);
static VMAP_NEXT: AtomicUsize = AtomicUsize::new(VMAP_BASE);
/// TTBR0 value with an empty table: no user mappings (ASID 0).
static EMPTY_TTBR0: AtomicU64 = AtomicU64::new(0);

pub(super) fn set_kernel_space(pt: PageTable) {
    if KERNEL_SPACE.set(SpinLock::new(pt)).is_err() {
        panic!("kernel address space initialised twice");
    }
}

pub(super) fn set_empty_ttbr0(v: u64) {
    EMPTY_TTBR0.store(v, Ordering::Relaxed);
}

/// The kernel page table (upper half). Mappings added here are visible on all CPUs at once.
pub fn kernel_space() -> SpinLockGuard<'static, PageTable> {
    KERNEL_SPACE
        .get()
        .expect("kernel address space not initialised")
        .lock()
}

/// Maps device registers at physical `pa` (any alignment) and returns an MMIO window of `len`
/// bytes. Mappings are permanent; each gets a guard page.
pub fn ioremap(pa: usize, len: usize) -> Result<MmioRegion, MapError> {
    let off = pa & (PAGE_SIZE - 1);
    let size = (off + len).div_ceil(PAGE_SIZE) * PAGE_SIZE;
    let va = IOREMAP_NEXT.fetch_add(size + PAGE_SIZE, Ordering::Relaxed);
    if va + size > IOREMAP_BASE + IOREMAP_SIZE {
        return Err(MapError::NoMemory);
    }
    kernel_space().map(
        VirtAddr::new(va),
        PhysAddr::new(pa - off),
        size,
        MapFlags::RW | MapFlags::DEVICE,
    )?;
    // SAFETY: just mapped as device memory, never unmapped.
    Ok(unsafe { MmioRegion::from_raw(va + off, len) })
}

/// Reserves `size` bytes (page multiple) of kernel virtual address space in the vmap window,
/// followed by a guard page. The caller maps it through [`kernel_space`].
pub fn vmap_reserve(size: usize) -> Option<VirtAddr> {
    let size = size.div_ceil(PAGE_SIZE) * PAGE_SIZE;
    let va = VMAP_NEXT.fetch_add(size + PAGE_SIZE, Ordering::Relaxed);
    (va + size <= VMAP_BASE + VMAP_SIZE).then_some(VirtAddr::new(va))
}

/// Switches TTBR0 to the empty table (kernel-only view).
pub fn activate_kernel_only() {
    mmu::set_ttbr0(EMPTY_TTBR0.load(Ordering::Relaxed));
}

pub fn kernel_only_ttbr0() -> u64 {
    EMPTY_TTBR0.load(Ordering::Relaxed)
}

/// Translates any kernel virtual address (direct map, image, or mapped) to physical.
pub fn virt_to_phys(va: VirtAddr) -> Option<PhysAddr> {
    let v = va.as_usize();
    if (DIRECT_MAP_BASE..DIRECT_MAP_BASE + DIRECT_MAP_SIZE).contains(&v) {
        return Some(PhysAddr::new(v - DIRECT_MAP_BASE));
    }
    if v >= KERNEL_VBASE {
        return Some(PhysAddr::new(super::kernel_virt_to_phys(v)));
    }
    kernel_space().translate(va).map(|(pa, _)| pa)
}

/// A user address space: lower-half page table tagged with its own ASID.
///
/// Mapped frames are owned by the caller (the process layer tracks them, e.g. via VMOs).
/// Install it on the current CPU with [`activate`](Self::activate), or put [`ttbr0`](Self::ttbr0)
/// into `Thread::ttbr0` so the scheduler switches it on every context switch.
pub struct AddressSpace {
    pt: PageTable,
}

impl AddressSpace {
    pub fn new() -> Result<Self, MapError> {
        let a = asid::alloc().ok_or(MapError::NoMemory)?;
        match PageTable::new_user(a) {
            Ok(pt) => Ok(Self { pt }),
            Err(e) => {
                asid::free(a);
                Err(e)
            }
        }
    }

    fn check(va: VirtAddr, len: usize) -> Result<(), MapError> {
        if va
            .as_usize()
            .checked_add(len)
            .is_none_or(|end| end > USER_END)
        {
            return Err(MapError::Misaligned);
        }
        Ok(())
    }

    /// Maps user pages; `flags` should include `MapFlags::USER` for EL0 access.
    pub fn map(
        &mut self,
        va: VirtAddr,
        pa: PhysAddr,
        len: usize,
        flags: MapFlags,
    ) -> Result<(), MapError> {
        Self::check(va, len)?;
        self.pt.map(va, pa, len, flags)
    }

    pub fn unmap(
        &mut self,
        va: VirtAddr,
        len: usize,
        f: impl FnMut(VirtAddr, PhysAddr),
    ) -> Result<(), MapError> {
        Self::check(va, len)?;
        self.pt.unmap(va, len, f)
    }

    pub fn protect(&mut self, va: VirtAddr, len: usize, flags: MapFlags) -> Result<(), MapError> {
        Self::check(va, len)?;
        self.pt.protect(va, len, flags)
    }

    pub fn protect_mapped(
        &mut self,
        va: VirtAddr,
        len: usize,
        flags: MapFlags,
    ) -> Result<(), MapError> {
        Self::check(va, len)?;
        self.pt.protect_mapped(va, len, flags)
    }

    pub fn translate(&self, va: VirtAddr) -> Option<(PhysAddr, MapFlags)> {
        self.pt.translate(va)
    }

    /// Number of pages mapped in `[va, va+len)`.
    pub fn count_mapped(&self, va: VirtAddr, len: usize) -> usize {
        self.pt.count_mapped(va, len)
    }

    pub fn asid(&self) -> u16 {
        self.pt.asid()
    }

    /// TTBR0_EL1 value (table root | ASID << 48).
    pub fn ttbr0(&self) -> u64 {
        self.pt.ttbr()
    }

    /// Installs this address space in TTBR0 on the current CPU.
    pub fn activate(&self) {
        mmu::set_ttbr0(self.ttbr0());
    }
}

impl Drop for AddressSpace {
    /// Must not be live in any CPU's TTBR0 (switch threads away first).
    fn drop(&mut self) {
        if mmu::ttbr0() == self.ttbr0() {
            activate_kernel_only();
        }
        asid::free(self.pt.asid());
    }
}
