//! Physical frame allocator (global buddy allocator).
//!
//! Before the buddy allocator exists (while the kernel builds its final page tables), frames
//! come from a bump allocator right after the kernel image; those frames are never freed.

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::mm::addr::PhysAddr;
use crate::mm::buddy::{self, Buddy};
use crate::sync::SpinLock;

pub const PAGE_SIZE: usize = 4096;

static FRAMES: SpinLock<Option<Buddy>> = SpinLock::new(None);
static READY: AtomicBool = AtomicBool::new(false);
/// Mirrors of the allocator's counters, updated under its lock: [`stats`] (read on every
/// page commit, fault and channel write) does not take the global lock.
static FREE: AtomicUsize = AtomicUsize::new(0);
static MANAGED: AtomicUsize = AtomicUsize::new(0);

fn publish(b: &Buddy) {
    FREE.store(b.free_count(), Ordering::Relaxed);
}
static EARLY: SpinLock<EarlyAlloc> = SpinLock::new(EarlyAlloc {
    start: 0,
    next: 0,
    limit: 0,
});

/// Bump allocator used only during `mm::init`.
pub struct EarlyAlloc {
    pub start: usize,
    pub next: usize,
    pub limit: usize,
}

pub(super) fn early_init(start: usize, limit: usize) {
    *EARLY.lock() = EarlyAlloc {
        start,
        next: start,
        limit,
    };
}

/// Stops the early allocator and returns the physical range it handed out.
pub(super) fn early_finish() -> (usize, usize) {
    let mut e = EARLY.lock();
    let r = (e.start, e.next);
    e.limit = e.next;
    r
}

pub(super) fn install(b: Buddy) {
    // Constant from now on: memory is only added before the allocator is installed.
    MANAGED.store(b.managed_count(), Ordering::Relaxed);
    publish(&b);
    *FRAMES.lock() = Some(b);
    READY.store(true, Ordering::Release);
}

fn early_alloc(n: usize) -> Option<PhysAddr> {
    let mut e = EARLY.lock();
    let pa = e.next;
    if pa + n * PAGE_SIZE > e.limit {
        return None;
    }
    e.next += n * PAGE_SIZE;
    Some(PhysAddr::new(pa))
}

fn zero(pa: PhysAddr, n: usize) {
    // SAFETY: freshly allocated frames are owned by the caller and reachable through the
    // direct map.
    unsafe { core::ptr::write_bytes(pa.to_virt().as_mut_ptr::<u8>(), 0, n * PAGE_SIZE) };
}

/// Allocates `n` physically contiguous pages (4 KiB aligned).
pub fn alloc_pages(n: usize) -> Option<PhysAddr> {
    if n == 0 {
        return None;
    }
    if !READY.load(Ordering::Acquire) {
        return early_alloc(n);
    }
    let mut g = FRAMES.lock();
    let b = g.as_mut()?;
    let r = b.alloc_pages(n);
    publish(b);
    r.map(PhysAddr::from_pfn)
}

/// Like [`alloc_pages`] but zero-filled.
pub fn alloc_pages_zeroed(n: usize) -> Option<PhysAddr> {
    let pa = alloc_pages(n)?;
    zero(pa, n);
    Some(pa)
}

/// Frees pages obtained from [`alloc_pages`] (any page-granular sub-range is fine).
pub fn free_pages(pa: PhysAddr, n: usize) {
    if !READY.load(Ordering::Acquire) {
        return; // early frames are permanent
    }
    if let Some(b) = FRAMES.lock().as_mut() {
        b.free_pages(pa.pfn(), n);
        publish(b);
    }
}

/// Allocates 2^order pages aligned to their size.
pub fn alloc_order(order: usize) -> Option<PhysAddr> {
    if !READY.load(Ordering::Acquire) {
        return None;
    }
    let mut g = FRAMES.lock();
    let b = g.as_mut()?;
    let r = b.alloc(order);
    publish(b);
    r.map(PhysAddr::from_pfn)
}

pub fn free_order(pa: PhysAddr, order: usize) {
    if let Some(b) = FRAMES.lock().as_mut() {
        b.free(pa.pfn(), order);
        publish(b);
    }
}

pub fn alloc_frame() -> Option<PhysAddr> {
    alloc_pages(1)
}

pub fn alloc_zeroed_frame() -> Option<PhysAddr> {
    alloc_pages_zeroed(1)
}

pub fn free_frame(pa: PhysAddr) {
    free_pages(pa, 1);
}

#[allow(unused_imports)]
pub use buddy::{MAX_ORDER, order_for};

#[derive(Clone, Copy, Debug)]
pub struct FrameStats {
    pub free_pages: usize,
    pub managed_pages: usize,
}

/// Calls `f(first_pfn, pages)` for every free block, under the allocator lock (`f` must not
/// allocate). Self-tests only.
#[cfg(feature = "selftest")]
pub fn for_each_free_block(f: impl FnMut(usize, usize)) {
    if let Some(b) = FRAMES.lock().as_ref() {
        b.for_each_free(f);
    }
}

/// Free and managed page counts (lock-free snapshot; zero before the allocator exists).
pub fn stats() -> FrameStats {
    FrameStats {
        free_pages: FREE.load(Ordering::Relaxed),
        managed_pages: MANAGED.load(Ordering::Relaxed),
    }
}

/// Pages managed by the allocator (constant after boot).
pub fn managed_pages() -> usize {
    MANAGED.load(Ordering::Relaxed)
}

/// Owned run of contiguous physical pages, freed on drop. Handy for DMA buffers:
/// `pa()` goes to the device, `as_mut_ptr()` is the CPU view through the direct map.
pub struct PhysPages {
    pa: PhysAddr,
    count: usize,
}

impl PhysPages {
    pub fn new(count: usize) -> Option<Self> {
        alloc_pages(count).map(|pa| Self { pa, count })
    }

    pub fn zeroed(count: usize) -> Option<Self> {
        alloc_pages_zeroed(count).map(|pa| Self { pa, count })
    }

    pub fn pa(&self) -> PhysAddr {
        self.pa
    }

    pub fn count(&self) -> usize {
        self.count
    }

    pub fn len(&self) -> usize {
        self.count * PAGE_SIZE
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn as_mut_ptr(&self) -> *mut u8 {
        self.pa.to_virt().as_mut_ptr()
    }

    /// Gives up ownership without freeing.
    pub fn leak(self) -> (PhysAddr, usize) {
        let r = (self.pa, self.count);
        core::mem::forget(self);
        r
    }
}

impl Drop for PhysPages {
    fn drop(&mut self) {
        free_pages(self.pa, self.count);
    }
}
