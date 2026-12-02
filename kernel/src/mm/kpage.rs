//! Kernel pages: the single pages the kernel keeps for itself (heap slabs, page-sized heap
//! objects, page tables, kernel stacks, VMO page-tree nodes), packed into arenas so that they
//! do not pin free RAM all over the machine.
//!
//! # Why
//! The buddy hands out single pages last-freed-first, i.e. wherever a user page was just
//! freed. Long-lived kernel pages taken that way ended up in 123 of the 128 4-MiB regions of a
//! 512 MiB machine after a soak: no free block of 4 MiB remained with 92 % of RAM free.
//!
//! # Design
//! * **Arenas**: 2 MiB blocks (buddy order [`ARENA_ORDER`]) taken from the buddy at the lowest
//!   free address. A kernel page comes from the lowest arena that has a free page. An arena
//!   whose pages are all free again goes back to the buddy, except one fully free arena kept as
//!   a spare (so that a steady pattern at the boundary does not move 2 MiB back and forth).
//! * **Fallback**: when no arena has a free page and the buddy has no free 2 MiB block (free
//!   memory fragmented by user pages), a kernel page is any single buddy page. So a kernel
//!   allocation fails only when the buddy has no page at all, never because free memory is in
//!   small blocks. Fallback pages are taken last and given back first (the heap never keeps an
//!   empty slab on a fallback page, and prefers arena slabs to fallback ones).
//! * **Descriptors**: one 16-byte [`PageDesc`] per page of RAM and one 16-byte arena descriptor
//!   per 2 MiB, indexed by page frame number, allocated at boot (0.4 % of RAM). Nothing is
//!   stored in the pages themselves, so the heap finds a page's descriptor from any pointer and
//!   a fallback page is described like an arena page.
//!
//! # Invariants
//! * A 2 MiB slot is an arena (`ArenaDesc::state == ACTIVE`) exactly while the whole block is
//!   held from the buddy for it; then each of its pages is either free in the arena or handed
//!   out by [`alloc`]. A page handed out by [`alloc`] in a slot that is not an arena is a
//!   fallback page (its slot cannot become an arena while it is allocated).
//! * `ArenaDesc::free` = pages on the arena's free list + pages from `bump` to the end (never
//!   handed out since the arena was taken).
//! * Descriptor fields are atomics accessed `Relaxed`: each is written only by the current
//!   owner of the page or arena (the `ARENAS` lock for arena state and free pages, the heap's
//!   class lock for a slab page, the caller of [`alloc`] in between), and ownership moves
//!   through those locks, so there is no racing write; atomics keep it all safe code.
//! * Lock order: heap class lock -> `ARENAS` -> buddy (`frame`). Nothing here allocates.

use core::sync::atomic::{AtomicU8, AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::mm::addr::PhysAddr;
use crate::mm::frame::{self, PAGE_SIZE};
use crate::sync::{Once, SpinLock};

/// Arena size: 2^9 pages = 2 MiB.
pub const ARENA_ORDER: usize = 9;
pub const ARENA_PAGES: usize = 1 << ARENA_ORDER;
/// Fully free arenas kept instead of being returned to the buddy.
const SPARE_ARENAS: usize = 1;
/// "No page" in descriptor links (page indices are `pfn - first pfn of RAM`).
pub const NIL: u32 = u32::MAX;

/// What a kernel page is used for (its descriptor's `kind`; statistics).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Use {
    /// Not handed out by [`alloc`] (free, a user page, a DMA buffer...).
    None = 0,
    /// A heap slab (`heap.rs` owns the other descriptor fields).
    Slab = 1,
    /// A page-sized heap object.
    HeapPage = 2,
    PageTable = 3,
    Stack = 4,
    VmoNode = 5,
}
pub const USES: usize = 6;

/// Per-page descriptor. `kind` is a [`Use`]; the other fields belong to the page's user (the
/// heap's slab layer; the arena free list while the page is free in an arena).
#[repr(C)]
pub struct PageDesc {
    pub kind: AtomicU8,
    pub class: AtomicU8,
    pub inuse: AtomicU16,
    pub free: AtomicU16,
    pub next: AtomicU32,
    pub prev: AtomicU32,
}

const _: () = assert!(core::mem::size_of::<PageDesc>() == 16);

const IDLE: u8 = 0;
const ACTIVE: u8 = 1;

#[repr(C)]
struct ArenaDesc {
    state: AtomicU8,
    free: AtomicU16,
    bump: AtomicU16,
    /// First page of the free list (linked through `PageDesc::next`).
    head: AtomicU32,
    /// Next active arena by address (slot index).
    next: AtomicU32,
}

const _: () = assert!(core::mem::size_of::<ArenaDesc>() == 16);

/// The descriptor tables ([`tables`]).
pub struct Tables {
    /// First page frame number of RAM: page index 0.
    base: usize,
    pages: &'static [PageDesc],
    arenas: &'static [ArenaDesc],
}

impl Tables {
    /// The descriptor of page index `idx`.
    #[inline]
    pub fn at(&self, idx: u32) -> &PageDesc {
        &self.pages[idx as usize]
    }

    /// The index of the page holding physical address `pa`.
    #[inline]
    pub fn index_of(&self, pa: PhysAddr) -> u32 {
        self.index(pa.pfn()) as u32
    }

    /// The page with index `idx`.
    #[inline]
    pub fn page(&self, idx: u32) -> PhysAddr {
        PhysAddr::from_pfn(self.base + idx as usize)
    }

    /// Page `idx` lies in an arena (otherwise, if handed out, it is a fallback page).
    #[inline]
    pub fn in_arena(&self, idx: u32) -> bool {
        let slot = self.slot(self.base + idx as usize);
        self.arenas[slot].state.load(Ordering::Relaxed) == ACTIVE
    }

    fn index(&self, pfn: usize) -> usize {
        pfn - self.base
    }

    fn slot(&self, pfn: usize) -> usize {
        (pfn >> ARENA_ORDER) - (self.base >> ARENA_ORDER)
    }

    fn slot_pfn(&self, slot: usize) -> usize {
        (slot + (self.base >> ARENA_ORDER)) << ARENA_ORDER
    }
}

static TABLES: Once<Tables> = Once::new();

/// Arena bookkeeping: the active arenas in address order.
struct Arenas {
    /// Lowest active arena (slot index), `NIL` if none.
    first: u32,
    active: usize,
    /// Active arenas with every page free.
    fully_free: usize,
    taken: u64,
    returned: u64,
}

static ARENAS: SpinLock<Arenas> = SpinLock::new(Arenas {
    first: NIL,
    active: 0,
    fully_free: 0,
    taken: 0,
    returned: 0,
});

static USED: [AtomicUsize; USES] = [const { AtomicUsize::new(0) }; USES];
/// Free pages in arenas (updated under `ARENAS`; read lock-free for free-RAM figures).
static ARENA_FREE: AtomicUsize = AtomicUsize::new(0);
static FALLBACK: AtomicUsize = AtomicUsize::new(0);
static FALLBACK_TAKEN: AtomicU64 = AtomicU64::new(0);

/// Bytes of descriptor tables for page frames `[lo, hi)` (allocated at boot by `mm::init`).
pub(super) fn table_bytes(lo: usize, hi: usize) -> usize {
    let slots = ((hi - 1) >> ARENA_ORDER) - (lo >> ARENA_ORDER) + 1;
    (hi - lo) * size_of::<PageDesc>() + slots * size_of::<ArenaDesc>()
}

/// Installs the descriptor tables for page frames `[lo, hi)` at `mem` (zeroed,
/// `table_bytes(lo, hi)` long, permanent). Until then [`alloc`] hands out plain frames.
///
/// # Safety
/// `mem` must be zeroed memory of `table_bytes(lo, hi)` bytes, 16-byte aligned, reachable
/// through the direct map and owned by this module for the kernel's lifetime.
pub(super) unsafe fn init(lo: usize, hi: usize, mem: PhysAddr) {
    let npages = hi - lo;
    let slots = ((hi - 1) >> ARENA_ORDER) - (lo >> ARENA_ORDER) + 1;
    let p = mem.to_virt().as_usize();
    // SAFETY: guaranteed by the caller; all-zero bytes are valid atomics (kind None, arena
    // IDLE), and the two slices do not overlap.
    let (pages, arenas) = unsafe {
        (
            core::slice::from_raw_parts(p as *const PageDesc, npages),
            core::slice::from_raw_parts(
                (p + npages * size_of::<PageDesc>()) as *const ArenaDesc,
                slots,
            ),
        )
    };
    let _ = TABLES.set(Tables {
        base: lo,
        pages,
        arenas,
    });
}

/// The descriptors exist (the heap works from then on).
pub fn ready() -> bool {
    TABLES.is_ready()
}

/// The descriptor tables (once [`ready`]).
#[inline]
pub fn tables() -> &'static Tables {
    TABLES.get().expect("kpage: no descriptor tables yet")
}

/// The descriptor of the page at `pa` (`None` before [`init`] or outside RAM).
pub fn desc(pa: PhysAddr) -> Option<&'static PageDesc> {
    let t = TABLES.get()?;
    t.pages.get(pa.pfn().checked_sub(t.base)?)
}

/// The page at `pa` belongs to an arena (otherwise, if handed out, it is a fallback page).
pub fn in_arena(pa: PhysAddr) -> bool {
    TABLES.get().is_some_and(|t| {
        t.arenas
            .get(t.slot(pa.pfn()))
            .is_some_and(|a| a.state.load(Ordering::Relaxed) == ACTIVE)
    })
}

impl Arenas {
    /// A free page of the lowest arena that has one.
    fn take(&mut self, t: &Tables) -> Option<usize> {
        let mut s = self.first;
        while s != NIL {
            let a = &t.arenas[s as usize];
            let free = a.free.load(Ordering::Relaxed);
            if free > 0 {
                let head = a.head.load(Ordering::Relaxed);
                let pfn = if head != NIL {
                    let next = t.pages[head as usize].next.load(Ordering::Relaxed);
                    a.head.store(next, Ordering::Relaxed);
                    t.base + head as usize
                } else {
                    let b = a.bump.load(Ordering::Relaxed);
                    a.bump.store(b + 1, Ordering::Relaxed);
                    t.slot_pfn(s as usize) + b as usize
                };
                if free as usize == ARENA_PAGES {
                    self.fully_free -= 1;
                }
                a.free.store(free - 1, Ordering::Relaxed);
                ARENA_FREE.fetch_sub(1, Ordering::Relaxed);
                return Some(pfn);
            }
            s = a.next.load(Ordering::Relaxed);
        }
        None
    }

    /// Takes a new arena from the buddy (the lowest free 2 MiB block) into the address-ordered
    /// list.
    fn grow(&mut self, t: &Tables) -> Option<()> {
        let pa = frame::alloc_lowest(ARENA_ORDER)?;
        let slot = t.slot(pa.pfn());
        let a = &t.arenas[slot];
        a.free.store(ARENA_PAGES as u16, Ordering::Relaxed);
        a.bump.store(0, Ordering::Relaxed);
        a.head.store(NIL, Ordering::Relaxed);
        a.state.store(ACTIVE, Ordering::Relaxed);
        let slot = slot as u32;
        let mut prev = NIL;
        let mut s = self.first;
        while s != NIL && s < slot {
            prev = s;
            s = t.arenas[s as usize].next.load(Ordering::Relaxed);
        }
        a.next.store(s, Ordering::Relaxed);
        if prev == NIL {
            self.first = slot;
        } else {
            t.arenas[prev as usize].next.store(slot, Ordering::Relaxed);
        }
        self.active += 1;
        self.fully_free += 1;
        ARENA_FREE.fetch_add(ARENA_PAGES, Ordering::Relaxed);
        self.taken += 1;
        Some(())
    }

    /// Gives fully free arenas beyond the spare back to the buddy, highest address first.
    fn trim(&mut self, t: &Tables) {
        while self.fully_free > SPARE_ARENAS {
            // The highest fully free arena and its predecessor in the list.
            let (mut prev, mut s) = (NIL, self.first);
            let mut victim = (NIL, NIL);
            while s != NIL {
                let a = &t.arenas[s as usize];
                if a.free.load(Ordering::Relaxed) as usize == ARENA_PAGES {
                    victim = (prev, s);
                }
                prev = s;
                s = a.next.load(Ordering::Relaxed);
            }
            let (prev, s) = victim;
            let a = &t.arenas[s as usize];
            let next = a.next.load(Ordering::Relaxed);
            if prev == NIL {
                self.first = next;
            } else {
                t.arenas[prev as usize].next.store(next, Ordering::Relaxed);
            }
            a.state.store(IDLE, Ordering::Relaxed);
            self.active -= 1;
            self.fully_free -= 1;
            ARENA_FREE.fetch_sub(ARENA_PAGES, Ordering::Relaxed);
            self.returned += 1;
            frame::free_order(PhysAddr::from_pfn(t.slot_pfn(s as usize)), ARENA_ORDER);
        }
    }
}

/// A kernel page for `u` (not zeroed): from the lowest arena with a free page, else from a new
/// arena, else any free page (fallback). `None` only when the buddy has no page left.
pub fn alloc(u: Use) -> Option<PhysAddr> {
    let Some(t) = TABLES.get() else {
        // Early boot (the kernel's own page tables): plain frames, never freed.
        return frame::alloc_frame();
    };
    let pfn = {
        let mut g = ARENAS.lock();
        match g.take(t) {
            Some(p) => Some(p),
            None => g.grow(t).and_then(|()| g.take(t)),
        }
    };
    let pfn = match pfn {
        Some(p) => p,
        None => {
            let pa = frame::alloc_frame()?;
            FALLBACK.fetch_add(1, Ordering::Relaxed);
            FALLBACK_TAKEN.fetch_add(1, Ordering::Relaxed);
            pa.pfn()
        }
    };
    t.pages[t.index(pfn)].kind.store(u as u8, Ordering::Relaxed);
    USED[u as usize].fetch_add(1, Ordering::Relaxed);
    Some(PhysAddr::from_pfn(pfn))
}

/// Like [`alloc`], zero-filled.
pub fn alloc_zeroed(u: Use) -> Option<PhysAddr> {
    let pa = alloc(u)?;
    // SAFETY: a page we just took, reachable through the direct map.
    unsafe { core::ptr::write_bytes(pa.to_virt().as_mut_ptr::<u8>(), 0, PAGE_SIZE) };
    Some(pa)
}

/// Gives back a page from [`alloc`].
pub fn free(pa: PhysAddr) {
    let Some(t) = TABLES.get() else {
        frame::free_frame(pa);
        return;
    };
    let pfn = pa.pfn();
    let d = &t.pages[t.index(pfn)];
    let u = d.kind.swap(Use::None as u8, Ordering::Relaxed) as usize;
    debug_assert!(
        u != Use::None as usize,
        "kpage: free of a page not handed out"
    );
    if let Some(n) = USED.get(u) {
        n.fetch_sub(1, Ordering::Relaxed);
    }
    let slot = t.slot(pfn);
    let a = &t.arenas[slot];
    // The page is allocated in this slot, so the slot cannot change state under us.
    if a.state.load(Ordering::Relaxed) != ACTIVE {
        FALLBACK.fetch_sub(1, Ordering::Relaxed);
        frame::free_frame(pa);
        return;
    }
    let mut g = ARENAS.lock();
    d.next
        .store(a.head.load(Ordering::Relaxed), Ordering::Relaxed);
    a.head.store(t.index(pfn) as u32, Ordering::Relaxed);
    let free = a.free.load(Ordering::Relaxed) + 1;
    a.free.store(free, Ordering::Relaxed);
    ARENA_FREE.fetch_add(1, Ordering::Relaxed);
    if free as usize == ARENA_PAGES {
        g.fully_free += 1;
        g.trim(t);
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct KpageStats {
    pub arenas: usize,
    /// Free pages inside arenas (counted as free RAM, usable by the kernel only).
    pub arena_free_pages: usize,
    pub fallback_pages: usize,
    /// Pages handed out, by [`Use`].
    pub by_use: [usize; USES],
    pub arenas_taken: u64,
    pub arenas_returned: u64,
    pub fallback_taken: u64,
}

pub fn stats() -> KpageStats {
    let g = ARENAS.lock();
    KpageStats {
        arenas: g.active,
        arena_free_pages: ARENA_FREE.load(Ordering::Relaxed),
        fallback_pages: FALLBACK.load(Ordering::Relaxed),
        by_use: core::array::from_fn(|i| USED[i].load(Ordering::Relaxed)),
        arenas_taken: g.taken,
        arenas_returned: g.returned,
        fallback_taken: FALLBACK_TAKEN.load(Ordering::Relaxed),
    }
}

/// Free pages inside arenas (lock-free snapshot).
pub fn arena_free_pages() -> usize {
    ARENA_FREE.load(Ordering::Relaxed)
}
