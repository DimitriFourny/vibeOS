//! Kernel heap (`#[global_allocator]`): size-class slabs behind per-CPU caches. Page-sized
//! objects are kernel pages; larger ones come straight from the frame allocator.
//!
//! # Layers, fast to slow
//! 1. **Per-CPU caches** ([`CpuCache`], in `percpu::PerCpu`): per CPU and class, a list of
//!    free objects linked through their first word, at most [`cap`] objects. Only their own
//!    CPU touches them, with IRQs masked (frees also happen in interrupt handlers): no shared
//!    lock, no atomic read-modify-write on the fast path. An empty cache takes `cap / 2`
//!    objects from the slabs at once; a full one gives `cap / 2` back.
//! 2. **Slabs**: a slab is one kernel page ([`kpage`], packed into arenas) cut into objects of
//!    one class. Its `kpage::PageDesc` holds the class, the objects in use and the slab's own
//!    free list (object indices linked through the objects' first word). Each class has a lock
//!    over a list of partial slabs (arena slabs at the front, fallback ones at the back, so the
//!    latter empty first) and up to [`SPARE_SLABS`] empty arena slabs kept for the next
//!    refills (hysteresis: a pattern within that moves no page). Any other slab that becomes
//!    empty goes back to its arena at once (a fallback one always).
//! 3. **Pages**: objects of 2049..=4096 bytes (align <= 4096) are whole kernel pages.
//! 4. **Large**: anything bigger comes from the buddy (measured: transient, a few live at
//!    once, so they do not pin memory for long).
//!
//! Classes (measured kernel sizes: 16, 32, 80, 112, 208 and 256 bytes make 88 % of all
//! allocations): 16-byte steps to 128, then roughly 1/4 steps to 2048. Alignment above 16 uses
//! the power-of-two classes (their objects are aligned to their size within a page).
//!
//! # Memory bounds
//! Footprint = objects in use (rounded up to their class) + objects in per-CPU caches (at most
//! [`CACHE_BYTES`] per class per CPU, at least 4 objects: ~87 KiB per CPU) + free objects of
//! partial slabs + [`SPARE_SLABS`] empty slabs per class (640 KiB in all). An idle CPU keeps
//! its cached objects indefinitely, and each can keep its slab partial: at most `sum(cap)` =
//! 389 slab pages (~1.5 MiB) per CPU in the worst case where every cached object sits in a
//! different slab; refills take consecutive objects, so in practice a handful of slabs.
//!
//! # Locks and IRQs
//! A class lock (an IRQ-masking spinlock) is held while moving at most `cap / 2 + 1` (<= 17)
//! objects between a cache and the slabs; a refill may create one slab per object (a kernel
//! page from [`kpage::alloc`], whose object list is written: <= 256 words), a flush may
//! release one per object ([`kpage::free`]). Lock order: class lock -> `kpage` arena lock ->
//! buddy lock; a class lock is never held while taking another, and nothing under a class
//! lock allocates from the heap.
//!
//! # Checks (`selftest` builds)
//! Every free is validated against the page descriptor (a slab of this class, an object
//! boundary), and freed objects are poisoned in words 1..8: a second free of a poisoned object
//! panics, as does an allocation whose poison was overwritten (a write after free).

use core::alloc::{GlobalAlloc, Layout};
use core::ptr;
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::mm::addr::{PhysAddr, VirtAddr};
use crate::mm::frame::{self, PAGE_SIZE};
use crate::mm::kpage::{self, NIL, Tables, Use};
use crate::mm::layout::DIRECT_MAP_BASE;
use crate::percpu;
use crate::sync::{IrqGuard, SpinLock};

/// Slab classes (object sizes, bytes).
const SIZES: [u16; CLASSES] = [
    16, 32, 48, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 512, 640, 768, 1024, 1360, 2048,
];
pub const CLASSES: usize = 20;
/// Largest slab object.
const MAX_SLAB: usize = 2048;
/// Per-CPU cache budget per class.
pub const CACHE_BYTES: usize = 4096;
/// "No free object" in a slab descriptor.
const NO_OBJ: u16 = u16::MAX;

/// Class of each size in 16-byte steps up to [`MAX_SLAB`]: `LOOKUP[(size - 1) / 16]`.
static LOOKUP: [u8; MAX_SLAB / 16] = {
    let mut t = [0u8; MAX_SLAB / 16];
    let (mut i, mut c) = (0, 0);
    while i < t.len() {
        while (SIZES[c] as usize) < (i + 1) * 16 {
            c += 1;
        }
        t[i] = c as u8;
        i += 1;
    }
    t
};

/// Most objects a CPU caches for class `c`.
const fn cap(c: usize) -> usize {
    let n = CACHE_BYTES / SIZES[c] as usize;
    if n < 4 {
        4
    } else if n > 32 {
        32
    } else {
        n
    }
}

const fn objects(c: usize) -> usize {
    PAGE_SIZE / SIZES[c] as usize
}

enum Kind {
    Small(usize),
    Page,
    Large,
}

#[inline]
fn kind_of(layout: &Layout) -> Kind {
    let (size, align) = (layout.size().max(1), layout.align());
    let size = if align <= 16 {
        size
    } else if align <= PAGE_SIZE {
        size.max(align).next_power_of_two()
    } else {
        return Kind::Large;
    };
    if size <= MAX_SLAB {
        Kind::Small(LOOKUP[(size - 1) / 16] as usize)
    } else if size <= PAGE_SIZE {
        Kind::Page
    } else {
        Kind::Large
    }
}

// ---- per-CPU caches ----------------------------------------------------------------------

struct Mag {
    head: AtomicUsize,
    len: AtomicU32,
}

/// One CPU's caches (a field of `percpu::PerCpu`). Atomics with `Relaxed` loads and stores
/// only: each CPU touches its own, with IRQs masked, so they are plain memory accesses that
/// stay safe code.
pub struct CpuCache {
    mags: [Mag; CLASSES],
    /// Bytes allocated and freed on this CPU (small objects, at their class size).
    alloc_bytes: AtomicU64,
    free_bytes: AtomicU64,
}

impl CpuCache {
    pub const fn new() -> Self {
        Self {
            mags: [const {
                Mag {
                    head: AtomicUsize::new(0),
                    len: AtomicU32::new(0),
                }
            }; CLASSES],
            alloc_bytes: AtomicU64::new(0),
            free_bytes: AtomicU64::new(0),
        }
    }
}

impl Default for CpuCache {
    fn default() -> Self {
        Self::new()
    }
}

fn bump(c: &AtomicU64, n: usize) {
    c.store(c.load(Ordering::Relaxed) + n as u64, Ordering::Relaxed);
}

// ---- slabs -----------------------------------------------------------------------------------

/// A class's slabs (under its lock). Partial slabs are a list through `PageDesc::next/prev`
/// (page indices); empty arena slabs kept for the next refills are a list through
/// `PageDesc::next`.
struct Class {
    head: u32,
    tail: u32,
    spare: u32,
    spares: usize,
}

/// Empty slabs a class keeps (hysteresis: a pattern that frees and reallocates up to this
/// many pages of a class moves no page to and from the arenas).
pub const SPARE_SLABS: usize = 8;

static SLABS: [SpinLock<Class>; CLASSES] = [const {
    SpinLock::new(Class {
        head: NIL,
        tail: NIL,
        spare: NIL,
        spares: 0,
    })
}; CLASSES];

static SLAB_PAGES: AtomicUsize = AtomicUsize::new(0);
static SLABS_MADE: AtomicU64 = AtomicU64::new(0);
static SLABS_FREED: AtomicU64 = AtomicU64::new(0);
static PAGE_OBJECTS: AtomicUsize = AtomicUsize::new(0);
static LARGE_BYTES: AtomicUsize = AtomicUsize::new(0);

fn va(pa: PhysAddr) -> usize {
    pa.to_virt().as_usize()
}

fn pa_of(p: usize) -> PhysAddr {
    PhysAddr::new(VirtAddr::new(p).as_usize() - DIRECT_MAP_BASE)
}

/// Reads the link word of a free object.
fn link(obj: usize) -> usize {
    // SAFETY: `obj` is a free object (in a slab or a cache) of at least 16 bytes, owned by the
    // caller under its class lock or its CPU's cache.
    unsafe { (obj as *const usize).read() }
}

fn set_link(obj: usize, v: usize) {
    // SAFETY: as in `link`.
    unsafe { (obj as *mut usize).write(v) }
}

impl Class {
    /// Lists a partial slab: in front if it lies below the first one (so allocations drift
    /// to low addresses and high slabs drain), else at the back; fallback slabs always at the
    /// back (used last, so they empty first).
    fn push_partial(&mut self, t: &Tables, idx: u32) {
        let d = t.at(idx);
        if self.head == NIL || (idx < self.head && t.in_arena(idx)) {
            d.prev.store(NIL, Ordering::Relaxed);
            d.next.store(self.head, Ordering::Relaxed);
            if self.head != NIL {
                t.at(self.head).prev.store(idx, Ordering::Relaxed);
            } else {
                self.tail = idx;
            }
            self.head = idx;
        } else {
            d.next.store(NIL, Ordering::Relaxed);
            d.prev.store(self.tail, Ordering::Relaxed);
            t.at(self.tail).next.store(idx, Ordering::Relaxed);
            self.tail = idx;
        }
    }

    fn unlink(&mut self, t: &Tables, idx: u32) {
        let d = t.at(idx);
        let (prev, next) = (
            d.prev.load(Ordering::Relaxed),
            d.next.load(Ordering::Relaxed),
        );
        if prev == NIL {
            self.head = next;
        } else {
            t.at(prev).next.store(next, Ordering::Relaxed);
        }
        if next == NIL {
            self.tail = prev;
        } else {
            t.at(next).prev.store(prev, Ordering::Relaxed);
        }
    }

    /// An empty slab: a spare, else a new one on a fresh kernel page.
    fn empty_slab(&mut self, t: &Tables, c: usize) -> Option<u32> {
        if self.spare != NIL {
            let idx = self.spare;
            self.spare = t.at(idx).next.load(Ordering::Relaxed);
            self.spares -= 1;
            return Some(idx);
        }
        let pa = kpage::alloc(Use::Slab)?;
        let idx = t.index_of(pa);
        let d = t.at(idx);
        let (size, n, base) = (SIZES[c] as usize, objects(c), va(pa));
        for i in 0..n {
            let next = if i + 1 < n { i + 1 } else { NO_OBJ as usize };
            set_link(base + i * size, next);
            #[cfg(feature = "selftest")]
            check::poison(base + i * size, size);
        }
        d.class.store(c as u8, Ordering::Relaxed);
        d.inuse.store(0, Ordering::Relaxed);
        d.free.store(0, Ordering::Relaxed);
        SLAB_PAGES.fetch_add(1, Ordering::Relaxed);
        SLABS_MADE.fetch_add(1, Ordering::Relaxed);
        Some(idx)
    }

    /// Moves up to `want` free objects into the list at `*chain` (linked by address);
    /// returns how many.
    fn take(&mut self, c: usize, want: usize, chain: &mut usize) -> usize {
        let t = kpage::tables();
        let size = SIZES[c] as usize;
        let mut got = 0;
        while got < want {
            let idx = if self.head != NIL {
                self.head
            } else {
                let Some(idx) = self.empty_slab(t, c) else {
                    break;
                };
                self.push_partial(t, idx);
                idx
            };
            let d = t.at(idx);
            let base = va(t.page(idx));
            let mut free = d.free.load(Ordering::Relaxed);
            let mut inuse = d.inuse.load(Ordering::Relaxed);
            while got < want && free != NO_OBJ {
                let obj = base + free as usize * size;
                free = link(obj) as u16;
                set_link(obj, *chain);
                *chain = obj;
                inuse += 1;
                got += 1;
            }
            d.free.store(free, Ordering::Relaxed);
            d.inuse.store(inuse, Ordering::Relaxed);
            if free == NO_OBJ {
                self.unlink(t, idx);
            }
        }
        got
    }

    /// Returns `obj` (of class `c`) to its slab.
    fn put(&mut self, t: &Tables, c: usize, obj: usize) {
        let size = SIZES[c] as usize;
        let page = pa_of(obj & !(PAGE_SIZE - 1));
        let idx = t.index_of(page);
        let d = t.at(idx);
        let free = d.free.load(Ordering::Relaxed);
        set_link(obj, free as usize);
        d.free
            .store(((obj % PAGE_SIZE) / size) as u16, Ordering::Relaxed);
        let inuse = d.inuse.load(Ordering::Relaxed) - 1;
        d.inuse.store(inuse, Ordering::Relaxed);
        if free == NO_OBJ {
            self.push_partial(t, idx);
        }
        if inuse == 0 {
            self.unlink(t, idx);
            self.keep_or_release(t, idx);
        }
    }

    /// An empty slab joins the spares, which keep the lowest pages: when they are full the
    /// highest of them (or this one) goes back to its arena.
    fn keep_or_release(&mut self, t: &Tables, idx: u32) {
        let mut victim = idx;
        if t.in_arena(idx) {
            if self.spares < SPARE_SLABS {
                t.at(idx).next.store(self.spare, Ordering::Relaxed);
                self.spare = idx;
                self.spares += 1;
                return;
            }
            // The highest spare and its predecessor.
            let (mut prev, mut s, mut hi) = (NIL, self.spare, (NIL, NIL));
            while s != NIL {
                if hi.1 == NIL || s > hi.1 {
                    hi = (prev, s);
                }
                prev = s;
                s = t.at(s).next.load(Ordering::Relaxed);
            }
            if hi.1 > idx {
                let next = t.at(hi.1).next.load(Ordering::Relaxed);
                if hi.0 == NIL {
                    self.spare = next;
                } else {
                    t.at(hi.0).next.store(next, Ordering::Relaxed);
                }
                t.at(idx).next.store(self.spare, Ordering::Relaxed);
                self.spare = idx;
                victim = hi.1;
            }
        }
        SLAB_PAGES.fetch_sub(1, Ordering::Relaxed);
        SLABS_FREED.fetch_add(1, Ordering::Relaxed);
        kpage::free(t.page(victim));
    }
}

// ---- allocation paths --------------------------------------------------------------------

#[inline]
fn alloc_small(c: usize) -> *mut u8 {
    let _irq = IrqGuard::new();
    let cache = &percpu::this().heap;
    let m = &cache.mags[c];
    let head = m.head.load(Ordering::Relaxed);
    let obj = if head != 0 {
        m.head.store(link(head), Ordering::Relaxed);
        m.len
            .store(m.len.load(Ordering::Relaxed) - 1, Ordering::Relaxed);
        head
    } else {
        // Refill: one object for the caller, the rest into the (empty) cache.
        let mut chain = 0;
        let got = SLABS[c].lock().take(c, cap(c) / 2, &mut chain);
        if got == 0 {
            return ptr::null_mut();
        }
        m.head.store(link(chain), Ordering::Relaxed);
        m.len.store(got as u32 - 1, Ordering::Relaxed);
        chain
    };
    bump(&cache.alloc_bytes, SIZES[c] as usize);
    #[cfg(feature = "selftest")]
    check::unpoison(obj, SIZES[c] as usize);
    obj as *mut u8
}

#[inline]
fn free_small(c: usize, obj: usize) {
    #[cfg(feature = "selftest")]
    check::freeing(c, obj);
    let _irq = IrqGuard::new();
    let cache = &percpu::this().heap;
    let m = &cache.mags[c];
    set_link(obj, m.head.load(Ordering::Relaxed));
    m.head.store(obj, Ordering::Relaxed);
    let len = m.len.load(Ordering::Relaxed) + 1;
    bump(&cache.free_bytes, SIZES[c] as usize);
    if (len as usize) <= cap(c) {
        m.len.store(len, Ordering::Relaxed);
        return;
    }
    // Overfull: the most recently freed half stays (hot in this CPU's cache).
    let keep = cap(c) / 2;
    let mut last = m.head.load(Ordering::Relaxed);
    for _ in 1..keep {
        last = link(last);
    }
    let mut rest = link(last);
    set_link(last, 0);
    m.len.store(keep as u32, Ordering::Relaxed);
    let t = kpage::tables();
    let mut cl = SLABS[c].lock();
    while rest != 0 {
        let next = link(rest);
        cl.put(t, c, rest);
        rest = next;
    }
}

fn alloc_page() -> *mut u8 {
    match kpage::alloc(Use::HeapPage) {
        Some(pa) => {
            PAGE_OBJECTS.fetch_add(1, Ordering::Relaxed);
            va(pa) as *mut u8
        }
        None => ptr::null_mut(),
    }
}

fn free_page(p: usize) {
    let pa = pa_of(p);
    #[cfg(feature = "selftest")]
    {
        let d = kpage::desc(pa).expect("heap: free of a pointer outside RAM");
        assert!(
            p.is_multiple_of(PAGE_SIZE) && d.kind.load(Ordering::Relaxed) == Use::HeapPage as u8,
            "heap: bad free of page object {p:#x}"
        );
    }
    PAGE_OBJECTS.fetch_sub(1, Ordering::Relaxed);
    kpage::free(pa);
}

/// Pages for a large allocation and whether it needs an order (aligned) block.
fn large_shape(layout: &Layout) -> (usize, Option<usize>) {
    let pages = layout.size().div_ceil(PAGE_SIZE);
    if layout.align() > PAGE_SIZE {
        let order = frame::order_for(pages.max(layout.align() / PAGE_SIZE));
        (pages, Some(order))
    } else {
        (pages, None)
    }
}

pub struct KernelHeap;

#[global_allocator]
static HEAP: KernelHeap = KernelHeap;

// SAFETY: objects are disjoint (each is on exactly one free list, a cache or handed out, moved
// under the owning CPU's IRQ mask or its class lock); sizes and alignments honour the layout
// (classes are 16-byte multiples, power-of-two classes serve larger alignments, pages and
// buddy blocks are page aligned); `dealloc` recomputes the same kind from the layout.
unsafe impl GlobalAlloc for KernelHeap {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if !kpage::ready() {
            return ptr::null_mut();
        }
        match kind_of(&layout) {
            Kind::Small(c) => alloc_small(c),
            Kind::Page => alloc_page(),
            Kind::Large => {
                let (pages, order) = large_shape(&layout);
                let pa = match order {
                    Some(o) => frame::alloc_order(o),
                    None => frame::alloc_pages(pages),
                };
                match pa {
                    Some(pa) => {
                        LARGE_BYTES.fetch_add(pages * PAGE_SIZE, Ordering::Relaxed);
                        va(pa) as *mut u8
                    }
                    None => ptr::null_mut(),
                }
            }
        }
    }

    #[inline]
    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        match kind_of(&layout) {
            Kind::Small(c) => free_small(c, p as usize),
            Kind::Page => free_page(p as usize),
            Kind::Large => {
                let (pages, order) = large_shape(&layout);
                let pa = pa_of(p as usize);
                LARGE_BYTES.fetch_sub(pages * PAGE_SIZE, Ordering::Relaxed);
                match order {
                    Some(o) => frame::free_order(pa, o),
                    None => frame::free_pages(pa, pages),
                }
            }
        }
    }

    unsafe fn realloc(&self, p: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: the caller guarantees `new_size` with `layout.align()` is a valid layout.
        let new = unsafe { Layout::from_size_align_unchecked(new_size, layout.align()) };
        if let (Kind::Small(a), Kind::Small(b)) = (kind_of(&layout), kind_of(&new))
            && a == b
        {
            return p;
        }
        // SAFETY: `new` is valid (above); the old block is copied then freed as the trait's
        // default does.
        unsafe {
            let q = self.alloc(new);
            if !q.is_null() {
                ptr::copy_nonoverlapping(p, q, layout.size().min(new_size));
                self.dealloc(p, layout);
            }
            q
        }
    }
}

/// Self-tests: gives this CPU's cached objects back to their slabs.
#[cfg(feature = "selftest")]
pub fn drain_this_cpu() {
    let _irq = IrqGuard::new();
    let cache = &percpu::this().heap;
    for (c, m) in cache.mags.iter().enumerate() {
        let mut p = m.head.swap(0, Ordering::Relaxed);
        m.len.store(0, Ordering::Relaxed);
        let t = kpage::tables();
        let mut cl = SLABS[c].lock();
        while p != 0 {
            let next = link(p);
            cl.put(t, c, p);
            p = next;
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct HeapStats {
    /// Kernel pages holding slabs.
    pub slab_pages: usize,
    /// Page-sized objects (one kernel page each).
    pub page_objects: usize,
    pub large_bytes: usize,
    /// Bytes handed out and not freed (small objects counted at their class size).
    pub in_use: usize,
    /// Slabs created and released since boot (page traffic with the arenas).
    pub slabs_made: u64,
    pub slabs_freed: u64,
}

impl HeapStats {
    /// Memory the heap holds: slab and page-object pages plus large blocks.
    pub fn footprint(&self) -> usize {
        (self.slab_pages + self.page_objects) * PAGE_SIZE + self.large_bytes
    }
}

pub fn stats() -> HeapStats {
    let (mut a, mut f) = (0u64, 0u64);
    for c in percpu::CPUS.iter() {
        a += c.heap.alloc_bytes.load(Ordering::Relaxed);
        f += c.heap.free_bytes.load(Ordering::Relaxed);
    }
    let pages = PAGE_OBJECTS.load(Ordering::Relaxed);
    let large = LARGE_BYTES.load(Ordering::Relaxed);
    HeapStats {
        slab_pages: SLAB_PAGES.load(Ordering::Relaxed),
        page_objects: pages,
        large_bytes: large,
        in_use: a.saturating_sub(f) as usize + pages * PAGE_SIZE + large,
        slabs_made: SLABS_MADE.load(Ordering::Relaxed),
        slabs_freed: SLABS_FREED.load(Ordering::Relaxed),
    }
}

/// Self-test builds: free validation and poisoning (see the module docs).
#[cfg(feature = "selftest")]
mod check {
    use super::*;

    const MAGIC: usize = 0xf7ee_d0b1_ec7a_11ce;
    /// Words 1..WORDS of a free object are poisoned.
    const WORDS: usize = 8;

    fn words(size: usize) -> usize {
        (size / 8).min(WORDS)
    }

    fn word(obj: usize, i: usize) -> *mut usize {
        (obj + i * 8) as *mut usize
    }

    pub fn poison(obj: usize, size: usize) {
        for i in 1..words(size) {
            // SAFETY: inside a free object we own (`size` bytes).
            unsafe { word(obj, i).write(MAGIC ^ i) };
        }
    }

    fn poisoned(obj: usize, size: usize) -> bool {
        // SAFETY: as in `poison`.
        (1..words(size)).all(|i| unsafe { word(obj, i).read() } == MAGIC ^ i)
    }

    /// An object leaving the heap: its poison must be intact.
    pub fn unpoison(obj: usize, size: usize) {
        assert!(
            poisoned(obj, size),
            "heap: object {obj:#x} ({size} bytes) written while free"
        );
        // SAFETY: as in `poison`.
        unsafe { word(obj, 1).write(0) };
    }

    /// An object coming back: a slab object of class `c`, not already free.
    pub fn freeing(c: usize, obj: usize) {
        let size = SIZES[c] as usize;
        let d = kpage::desc(pa_of(obj)).expect("heap: free of a pointer outside RAM");
        assert!(
            d.kind.load(Ordering::Relaxed) == Use::Slab as u8
                && d.class.load(Ordering::Relaxed) as usize == c
                && (obj % PAGE_SIZE).is_multiple_of(size)
                && (obj % PAGE_SIZE) / size < objects(c),
            "heap: free of {obj:#x} as a {size}-byte object, which it is not"
        );
        assert!(
            !poisoned(obj, size),
            "heap: double free of {obj:#x} ({size} bytes)"
        );
        poison(obj, size);
    }
}
