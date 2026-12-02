//! Physical frame allocator (global buddy allocator).
//!
//! Before the buddy allocator exists (while the kernel builds its final page tables), frames
//! come from a bump allocator right after the kernel image; those frames are never freed.

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use crate::mm::addr::PhysAddr;
use crate::mm::buddy::{self, Buddy};
use crate::sync::SpinLock;

pub const PAGE_SIZE: usize = 4096;

/// Free frames kept back from userspace for the kernel (4 MiB): committing user pages fails
/// under it (`object::vmo`), and kernel arenas are not taken if that would cross it (`kpage`).
pub const RESERVE_PAGES: usize = 1024;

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
    drop(g);
    if r.is_none() {
        contiguous_failed(order_for(n));
    }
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

/// Up to `n` contiguous pages: all `n` when a free block is large enough, else the largest
/// free block. Returns the run and its page count (`None`: nothing free). Callers that can use
/// several runs (a framebuffer the device reads through a list of entries) never fail because
/// free memory is fragmented.
pub fn alloc_upto(n: usize) -> Option<(PhysAddr, usize)> {
    if !READY.load(Ordering::Acquire) {
        return None;
    }
    let mut g = FRAMES.lock();
    let b = g.as_mut()?;
    let r = b.alloc_upto(n);
    publish(b);
    r.map(|(p, n)| (PhysAddr::from_pfn(p), n))
}

/// Like [`alloc_order`], but the lowest such block in RAM (see `Buddy::alloc_lowest`); no
/// failure report (callers fall back to smaller allocations).
pub fn alloc_lowest(order: usize) -> Option<PhysAddr> {
    if !READY.load(Ordering::Acquire) {
        return None;
    }
    let mut g = FRAMES.lock();
    let b = g.as_mut()?;
    let r = b.alloc_lowest(order);
    publish(b);
    r.map(PhysAddr::from_pfn)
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
    drop(g);
    if r.is_none() {
        contiguous_failed(order);
    }
    r.map(PhysAddr::from_pfn)
}

/// Contiguous requests of at least this order (32 KiB) that fail are reported.
const REPORT_ORDER: usize = 3;
/// At most one report per this many nanoseconds.
const REPORT_INTERVAL_NS: u64 = 1_000_000_000;
static LAST_REPORT: AtomicU64 = AtomicU64::new(0);

/// Free blocks per order and the largest free order (`None`: no free page at all), one
/// consistent snapshot.
pub fn fragmentation() -> ([u32; MAX_ORDER + 1], Option<usize>) {
    match FRAMES.lock().as_ref() {
        Some(b) => (b.histogram(), b.largest_free_order()),
        None => ([0; MAX_ORDER + 1], None),
    }
}

/// A failed contiguous allocation says why (rate-limited, cold path): free memory that is too
/// fragmented looks very different from exhausted memory.
#[cold]
fn contiguous_failed(order: usize) {
    if order < REPORT_ORDER {
        return;
    }
    let now = crate::time::now_ns().max(1);
    let last = LAST_REPORT.load(Ordering::Relaxed);
    if last != 0 && now.saturating_sub(last) < REPORT_INTERVAL_NS
        || LAST_REPORT
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    let (hist, largest) = fragmentation();
    crate::warn!(
        "frame: no free block of order {} ({} KiB): {} KiB free, largest free block {}, free blocks per order [{}]",
        order,
        (PAGE_SIZE << order) >> 10,
        stats().free_pages * PAGE_SIZE / 1024,
        Largest(largest),
        Histogram(&hist)
    );
}

struct Largest(Option<usize>);

impl core::fmt::Display for Largest {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.0 {
            Some(o) => write!(f, "order {} ({} KiB)", o, (PAGE_SIZE << o) >> 10),
            None => f.write_str("none"),
        }
    }
}

struct Histogram<'a>(&'a [u32]);

impl core::fmt::Display for Histogram<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        for (i, n) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(" ")?;
            }
            write!(f, "{}", n)?;
        }
        Ok(())
    }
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

/// Most frames [`free_frames`] takes in one call: the frees share one lock acquisition, and
/// interrupts stay masked for all of them, so a caller freeing many frames does it in batches
/// of at most this many with interrupts open in between (each free costs a few hundred ns under
/// TCG, a few tens on HVF).
pub const FREE_BATCH: usize = 64;

/// Frees single frames from [`alloc_frame`], at most [`FREE_BATCH`] of them.
pub fn free_frames(frames: &[PhysAddr]) {
    assert!(
        frames.len() <= FREE_BATCH,
        "frame: batch of {} frames",
        frames.len()
    );
    if !READY.load(Ordering::Acquire) {
        return;
    }
    if let Some(b) = FRAMES.lock().as_mut() {
        for pa in frames {
            b.free_pages(pa.pfn(), 1);
        }
        publish(b);
    }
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

/// Self-tests: pages held by [`fragment`], given back on drop.
#[cfg(feature = "selftest")]
pub struct Fragmented(alloc::vec::Vec<PhysAddr>);

#[cfg(feature = "selftest")]
impl Drop for Fragmented {
    fn drop(&mut self) {
        for &pa in &self.0 {
            free_pages(pa, 1);
        }
    }
}

/// Self-tests: leaves no free block of `order` or more while nearly all free memory stays
/// free, as a long-running system can (long-lived pages scattered over RAM): takes every such
/// block and gives back all but the first page of each 2^order pages.
#[cfg(feature = "selftest")]
pub fn fragment(order: usize) -> Fragmented {
    let mut pins = alloc::vec::Vec::with_capacity((managed_pages() >> order) + 1);
    let step = 1 << order;
    while let Some(k) = fragmentation().1.filter(|&k| k >= order) {
        let Some(pa) = alloc_order(k) else { continue };
        for off in (0..1 << k).step_by(step) {
            pins.push(pa.add(off * PAGE_SIZE));
            free_pages(pa.add((off + 1) * PAGE_SIZE), step - 1);
        }
    }
    Fragmented(pins)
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

    /// Zeroed run of up to `count` pages ([`alloc_upto`]): shorter when free memory has no
    /// run that long.
    pub fn zeroed_upto(count: usize) -> Option<Self> {
        let (pa, count) = alloc_upto(count)?;
        zero(pa, count);
        Some(Self { pa, count })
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
