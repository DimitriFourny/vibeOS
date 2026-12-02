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
//!   Two slot sets (one bit per 2 MiB of RAM, a few levels of 64-bit words) give the lowest
//!   arena with a free page and the highest fully free one in O(levels): the cost of a kernel
//!   page does not grow with the number of arenas.
//! * **Fallback**: when no arena has a free page and no new arena can be taken (no free 2 MiB
//!   block, or taking one would push the buddy under the user reserve [`RESERVE_PAGES`] plus one
//!   arena), a kernel page is any single buddy page. So a kernel page fails only when the buddy
//!   has no page at all, never because free memory is in small blocks. Fallback pages are taken
//!   last and given back first (the heap never keeps an empty slab on a fallback page, and
//!   prefers arena slabs to fallback ones), but a fallback page still in use when the pressure
//!   ends stays where it is: pages are never moved.
//! * **Descriptors**: one 16-byte [`PageDesc`] per page of RAM, one 16-byte arena descriptor
//!   per 2 MiB and the slot sets, indexed by page frame number, carved at boot out of the
//!   highest free RAM range (`mm::init`; ~0.4 % of RAM). Nothing is stored in the pages
//!   themselves, so the heap finds a page's descriptor from any pointer and a fallback page is
//!   described like an arena page.
//!
//! # Invariants
//! * A 2 MiB slot is an arena (`ArenaDesc::state == ACTIVE`) exactly while the whole block is
//!   held from the buddy for it; then each of its pages is either free in the arena or handed
//!   out by [`alloc`]. A page handed out by [`alloc`] in a slot that is not an arena is a
//!   fallback page (its slot cannot become an arena while it is allocated).
//! * `ArenaDesc::free` = pages on the arena's free list + pages from `bump` to the end (never
//!   handed out since the arena was taken). An active arena is in `with_free` iff `free > 0`,
//!   in `fully_free` iff `free == ARENA_PAGES`; `ARENA_FREE` is the sum of `free`.
//! * Integrity (all builds, a broken invariant panics): [`free`] names the use the page was
//!   taken for; a page not handed out, handed out for another use, or already first on its
//!   arena's free list is a double or wrong free.
//! * The spare arena is kept only while the buddy is above the user reserve plus an arena;
//!   when a user page is about to be refused for the reserve, [`give_back_spares`] returns it.
//! * Descriptor fields are atomics accessed `Relaxed`: each is written only by the current
//!   owner of the page or arena (the `ARENAS` lock for arena state and free pages, the heap's
//!   class lock for a slab page, the caller of [`alloc`] in between), and ownership moves
//!   through those locks, so there is no racing write; atomics keep it all safe code.
//! * Lock order: heap class lock -> `ARENAS` -> buddy (`frame`). Nothing here allocates.

use core::sync::atomic::{AtomicU8, AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::mm::addr::PhysAddr;
use crate::mm::frame::{self, PAGE_SIZE, RESERVE_PAGES};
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
    _pad: u32,
}

const _: () = assert!(core::mem::size_of::<ArenaDesc>() == 16);

/// Levels of a [`SlotSet`]: 64^4 slots of 2 MiB cover 32 PiB.
const LEVELS: usize = 4;

/// A set of slot numbers with O(levels) insert, remove, lowest and highest: a hierarchy of
/// 64-bit words in which a bit at level k+1 says that word of level k is not empty. Changed
/// under `ARENAS` only (atomics for safe shared statics, `Relaxed`).
struct SlotSet {
    words: &'static [AtomicU64],
    /// Slots covered (bits beyond stay clear).
    slots: usize,
    /// Start of each level in `words` (level 0: one bit per slot), and the number of levels.
    off: [usize; LEVELS],
    levels: usize,
}

/// Words per level for `slots` slots, the number of levels and the total.
fn set_shape(slots: usize) -> ([usize; LEVELS], usize, usize) {
    let mut sizes = [0; LEVELS];
    let (mut n, mut levels) = (slots.div_ceil(64).max(1), 0);
    loop {
        sizes[levels] = n;
        levels += 1;
        if n == 1 {
            break;
        }
        assert!(levels < LEVELS, "kpage: too much RAM for the slot sets");
        n = n.div_ceil(64);
    }
    (sizes, levels, sizes.iter().sum())
}

impl SlotSet {
    fn new(words: &'static [AtomicU64], slots: usize) -> Self {
        let (sizes, levels, _) = set_shape(slots);
        let mut off = [0; LEVELS];
        for l in 1..levels {
            off[l] = off[l - 1] + sizes[l - 1];
        }
        Self {
            words,
            slots,
            off,
            levels,
        }
    }

    fn word(&self, level: usize, i: usize) -> &AtomicU64 {
        &self.words[self.off[level] + i]
    }

    fn insert(&self, slot: usize) {
        let mut i = slot;
        for l in 0..self.levels {
            let w = self.word(l, i / 64);
            let old = w.load(Ordering::Relaxed);
            w.store(old | 1 << (i % 64), Ordering::Relaxed);
            if old != 0 {
                break;
            }
            i /= 64;
        }
    }

    fn remove(&self, slot: usize) {
        let mut i = slot;
        for l in 0..self.levels {
            let w = self.word(l, i / 64);
            let new = w.load(Ordering::Relaxed) & !(1 << (i % 64));
            w.store(new, Ordering::Relaxed);
            if new != 0 {
                break;
            }
            i /= 64;
        }
    }

    fn contains(&self, slot: usize) -> bool {
        self.word(0, slot / 64).load(Ordering::Relaxed) & 1 << (slot % 64) != 0
    }

    /// Self-tests: every bit of a level above 0 says whether its word below is non-zero, and no
    /// bit is set beyond the last slot (or the last word of the level below).
    #[cfg(feature = "selftest")]
    fn check(&self) -> Result<(), &'static str> {
        let (sizes, _, _) = set_shape(self.slots);
        let mut items = self.slots;
        for (l, &size) in sizes.iter().enumerate().take(self.levels) {
            for w in 0..size {
                let word = self.word(l, w).load(Ordering::Relaxed);
                let valid = items.saturating_sub(w * 64).min(64);
                let mask = if valid == 64 {
                    u64::MAX
                } else {
                    (1 << valid) - 1
                };
                if word & !mask != 0 {
                    return Err("a slot set has a bit beyond its last slot");
                }
                if l + 1 < self.levels {
                    let up = self.word(l + 1, w / 64).load(Ordering::Relaxed) & 1 << (w % 64) != 0;
                    if up != (word != 0) {
                        return Err("a slot set's summary bit disagrees with the word below");
                    }
                }
            }
            items = size;
        }
        Ok(())
    }

    /// The lowest (`low`) or highest slot in the set.
    fn extreme(&self, low: bool) -> Option<usize> {
        let mut i = 0;
        for l in (0..self.levels).rev() {
            let w = self.word(l, i).load(Ordering::Relaxed);
            if w == 0 {
                return None;
            }
            let bit = if low {
                w.trailing_zeros()
            } else {
                63 - w.leading_zeros()
            };
            i = i * 64 + bit as usize;
        }
        Some(i)
    }
}

/// The descriptor tables ([`tables`]).
pub struct Tables {
    /// First page frame number of RAM: page index 0.
    base: usize,
    pages: &'static [PageDesc],
    arenas: &'static [ArenaDesc],
    /// Active arenas with a free page; active arenas with every page free.
    with_free: SlotSet,
    fully_free: SlotSet,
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

/// Arena counters (the arenas themselves are in the tables), under the `ARENAS` lock.
struct Arenas {
    active: usize,
    /// Active arenas with every page free.
    fully_free: usize,
    taken: u64,
    returned: u64,
}

static ARENAS: SpinLock<Arenas> = SpinLock::new(Arenas {
    active: 0,
    fully_free: 0,
    taken: 0,
    returned: 0,
});

static USED: [AtomicUsize; USES] = [const { AtomicUsize::new(0) }; USES];
/// Free pages in arenas (updated under `ARENAS`; read lock-free for statistics).
static ARENA_FREE: AtomicUsize = AtomicUsize::new(0);
static FALLBACK: AtomicUsize = AtomicUsize::new(0);
static FALLBACK_TAKEN: AtomicU64 = AtomicU64::new(0);

/// Slots (2 MiB) covering page frames `[lo, hi)`.
fn slots(lo: usize, hi: usize) -> usize {
    ((hi - 1) >> ARENA_ORDER) - (lo >> ARENA_ORDER) + 1
}

/// Bytes of descriptor tables for page frames `[lo, hi)` (carved at boot by `mm::init`).
pub(super) fn table_bytes(lo: usize, hi: usize) -> usize {
    let n = slots(lo, hi);
    (hi - lo) * size_of::<PageDesc>() + n * size_of::<ArenaDesc>() + 2 * set_shape(n).2 * 8
}

/// Installs the descriptor tables for page frames `[lo, hi)` at `mem` (zeroed,
/// `table_bytes(lo, hi)` long, permanent). Until then [`alloc`] hands out plain frames.
///
/// # Safety
/// `mem` must be zeroed memory of `table_bytes(lo, hi)` bytes, 16-byte aligned, reachable
/// through the direct map and owned by this module for the kernel's lifetime.
pub(super) unsafe fn init(lo: usize, hi: usize, mem: PhysAddr) {
    let (npages, n) = (hi - lo, slots(lo, hi));
    let words = set_shape(n).2;
    let p = mem.to_virt().as_usize();
    let arenas_at = p + npages * size_of::<PageDesc>();
    let sets_at = arenas_at + n * size_of::<ArenaDesc>();
    // SAFETY: guaranteed by the caller; all-zero bytes are valid atomics (kind None, arena
    // IDLE, empty sets), and the four slices do not overlap and are aligned (16-byte
    // descriptors, then 8-byte words).
    let (pages, arenas, a, b) = unsafe {
        (
            core::slice::from_raw_parts(p as *const PageDesc, npages),
            core::slice::from_raw_parts(arenas_at as *const ArenaDesc, n),
            core::slice::from_raw_parts(sets_at as *const AtomicU64, words),
            core::slice::from_raw_parts((sets_at + words * 8) as *const AtomicU64, words),
        )
    };
    let _ = TABLES.set(Tables {
        base: lo,
        pages,
        arenas,
        with_free: SlotSet::new(a, n),
        fully_free: SlotSet::new(b, n),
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
        let s = t.with_free.extreme(true)?;
        let a = &t.arenas[s];
        let free = a.free.load(Ordering::Relaxed);
        let head = a.head.load(Ordering::Relaxed);
        let pfn = if head != NIL {
            let next = t.pages[head as usize].next.load(Ordering::Relaxed);
            a.head.store(next, Ordering::Relaxed);
            t.base + head as usize
        } else {
            let b = a.bump.load(Ordering::Relaxed);
            a.bump.store(b + 1, Ordering::Relaxed);
            t.slot_pfn(s) + b as usize
        };
        if free as usize == ARENA_PAGES {
            t.fully_free.remove(s);
            self.fully_free -= 1;
        }
        if free == 1 {
            t.with_free.remove(s);
        }
        a.free.store(free - 1, Ordering::Relaxed);
        ARENA_FREE.fetch_sub(1, Ordering::Relaxed);
        Some(pfn)
    }

    /// Takes a new arena from the buddy (the lowest free 2 MiB block), unless that would leave
    /// the buddy under the user reserve plus one arena: near exhaustion one kernel page must
    /// not take 2 MiB away from applications.
    fn grow(&mut self, t: &Tables) -> Option<()> {
        if frame::stats().free_pages < RESERVE_PAGES + 2 * ARENA_PAGES {
            return None;
        }
        let pa = frame::alloc_lowest(ARENA_ORDER)?;
        let slot = t.slot(pa.pfn());
        let a = &t.arenas[slot];
        a.free.store(ARENA_PAGES as u16, Ordering::Relaxed);
        a.bump.store(0, Ordering::Relaxed);
        a.head.store(NIL, Ordering::Relaxed);
        a.state.store(ACTIVE, Ordering::Relaxed);
        t.with_free.insert(slot);
        t.fully_free.insert(slot);
        self.active += 1;
        self.fully_free += 1;
        ARENA_FREE.fetch_add(ARENA_PAGES, Ordering::Relaxed);
        self.taken += 1;
        Some(())
    }

    /// Gives fully free arenas beyond the spare back to the buddy, highest address first (no
    /// spare while the buddy is near the user reserve).
    fn trim(&mut self, t: &Tables) {
        let keep = if frame::stats().free_pages >= RESERVE_PAGES + ARENA_PAGES {
            SPARE_ARENAS
        } else {
            0
        };
        self.trim_to(t, keep);
    }

    /// Gives back fully free arenas, highest first, until `keep` remain.
    fn trim_to(&mut self, t: &Tables, keep: usize) {
        while self.fully_free > keep {
            let Some(s) = t.fully_free.extreme(false) else {
                panic!(
                    "kpage: {} fully free arenas counted, none in the slot set",
                    self.fully_free
                );
            };
            t.fully_free.remove(s);
            t.with_free.remove(s);
            t.arenas[s].state.store(IDLE, Ordering::Relaxed);
            self.active -= 1;
            self.fully_free -= 1;
            ARENA_FREE.fetch_sub(ARENA_PAGES, Ordering::Relaxed);
            self.returned += 1;
            frame::free_order(PhysAddr::from_pfn(t.slot_pfn(s)), ARENA_ORDER);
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

/// The free-time check (all builds): `kind` is the page's use when it is freed, `first` says
/// whether it is already the first free page of its arena.
fn free_verdict(kind: u8, expected: Use, first: bool) -> Result<(), &'static str> {
    if kind == Use::None as u8 || kind as usize >= USES {
        Err("not handed out (double free?)")
    } else if kind != expected as u8 {
        Err("handed out for another use (a free with the wrong kind)")
    } else if first {
        Err("already first on its arena's free list (double free)")
    } else {
        Ok(())
    }
}

/// The name of use `k` (panic messages).
fn use_name(k: u8) -> &'static str {
    match k {
        0 => "none",
        1 => "slab",
        2 => "heap page",
        3 => "page table",
        4 => "kernel stack",
        5 => "VMO node",
        _ => "invalid",
    }
}

/// Would [`free`] accept the page at `pa` now? The same check `free` makes, without freeing
/// (self-tests prove the check on deliberately bad frees through this).
pub fn check_free(pa: PhysAddr, u: Use) -> Result<(), &'static str> {
    let t = tables();
    let idx = t.index(pa.pfn());
    let a = &t.arenas[t.slot(pa.pfn())];
    let _g = ARENAS.lock();
    let first =
        a.state.load(Ordering::Relaxed) == ACTIVE && a.head.load(Ordering::Relaxed) == idx as u32;
    free_verdict(t.pages[idx].kind.load(Ordering::Relaxed), u, first)
}

/// Gives the fully free arenas kept as spares back to the buddy. Called when a user page is
/// about to be refused for the reserve: the spare was kept while the buddy had room, and
/// trimming only happens when an arena empties. Returns whether any page came back.
pub fn give_back_spares() -> bool {
    let Some(t) = TABLES.get() else {
        return false;
    };
    let mut g = ARENAS.lock();
    let had = g.fully_free;
    g.trim_to(t, 0);
    had > 0
}

/// Gives back a page [`alloc`] handed out for `u`. A double free, or a free as another use
/// than the page was taken for, panics (see the module docs).
pub fn free(pa: PhysAddr, u: Use) {
    let Some(t) = TABLES.get() else {
        frame::free_frame(pa);
        return;
    };
    let pfn = pa.pfn();
    let idx = t.index(pfn);
    let d = &t.pages[idx];
    let k = d.kind.swap(Use::None as u8, Ordering::Relaxed);
    if let Err(e) = free_verdict(k, u, false) {
        panic!(
            "kpage: free of page {pa} as a {}: {e} (it is a {})",
            use_name(u as u8),
            use_name(k)
        );
    }
    USED[k as usize].fetch_sub(1, Ordering::Relaxed);
    let slot = t.slot(pfn);
    let a = &t.arenas[slot];
    // The page is allocated in this slot, so the slot cannot change state under us.
    if a.state.load(Ordering::Relaxed) != ACTIVE {
        FALLBACK.fetch_sub(1, Ordering::Relaxed);
        frame::free_frame(pa);
        return;
    }
    let mut g = ARENAS.lock();
    let head = a.head.load(Ordering::Relaxed);
    if let Err(e) = free_verdict(k, u, head == idx as u32) {
        panic!("kpage: free of page {pa}: {e}");
    }
    d.next.store(head, Ordering::Relaxed);
    a.head.store(idx as u32, Ordering::Relaxed);
    let free = a.free.load(Ordering::Relaxed) + 1;
    a.free.store(free, Ordering::Relaxed);
    ARENA_FREE.fetch_add(1, Ordering::Relaxed);
    if free == 1 {
        t.with_free.insert(slot);
    }
    if free as usize == ARENA_PAGES {
        t.fully_free.insert(slot);
        g.fully_free += 1;
        g.trim(t);
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct KpageStats {
    pub arenas: usize,
    /// Active arenas with every page free (kept as spares).
    pub spare_arenas: usize,
    /// Free pages inside arenas (usable by the kernel only).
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
        spare_arenas: g.fully_free,
        arena_free_pages: ARENA_FREE.load(Ordering::Relaxed),
        fallback_pages: FALLBACK.load(Ordering::Relaxed),
        by_use: core::array::from_fn(|i| USED[i].load(Ordering::Relaxed)),
        arenas_taken: g.taken,
        arenas_returned: g.returned,
        fallback_taken: FALLBACK_TAKEN.load(Ordering::Relaxed),
    }
}

/// Free pages in the buddy and inside arenas, one consistent snapshot: arenas move between the
/// two only under `ARENAS`, held here.
pub fn free_pages() -> (usize, usize) {
    let _g = ARENAS.lock();
    (
        frame::stats().free_pages,
        ARENA_FREE.load(Ordering::Relaxed),
    )
}

/// Self-tests: checks the arena bookkeeping against the descriptors (under the lock): each
/// active arena's free count against its free list and bump, the slot sets, the counters and
/// `ARENA_FREE`. Returns the number of active arenas.
#[cfg(feature = "selftest")]
pub fn audit() -> Result<usize, &'static str> {
    let t = tables();
    let g = ARENAS.lock();
    let (mut active, mut fully, mut free_sum) = (0, 0, 0);
    for (s, a) in t.arenas.iter().enumerate() {
        let on = a.state.load(Ordering::Relaxed) == ACTIVE;
        if !on {
            if t.with_free.contains(s) || t.fully_free.contains(s) {
                return Err("an idle slot is in a slot set");
            }
            continue;
        }
        active += 1;
        let free = a.free.load(Ordering::Relaxed) as usize;
        let bump = a.bump.load(Ordering::Relaxed) as usize;
        let mut listed = 0;
        let mut p = a.head.load(Ordering::Relaxed);
        while p != NIL {
            listed += 1;
            if listed > ARENA_PAGES || t.slot(t.base + p as usize) != s {
                return Err("an arena free list leaves its arena or loops");
            }
            if t.pages[p as usize].kind.load(Ordering::Relaxed) != Use::None as u8 {
                return Err("a page on an arena free list is marked in use");
            }
            p = t.pages[p as usize].next.load(Ordering::Relaxed);
        }
        if free != listed + (ARENA_PAGES - bump) {
            return Err("an arena's free count disagrees with its free list");
        }
        if t.with_free.contains(s) != (free > 0)
            || t.fully_free.contains(s) != (free == ARENA_PAGES)
        {
            return Err("an arena is in the wrong slot set");
        }
        fully += (free == ARENA_PAGES) as usize;
        free_sum += free;
    }
    if active != g.active || fully != g.fully_free {
        return Err("arena counters disagree with the arenas");
    }
    if free_sum != ARENA_FREE.load(Ordering::Relaxed) {
        return Err("ARENA_FREE disagrees with the arenas");
    }
    t.with_free.check()?;
    t.fully_free.check()?;
    Ok(active)
}

/// Self-tests: makes the page at `pa` look handed out again (to probe [`check_free`] on an
/// impossible state), returning what it was.
#[cfg(feature = "selftest")]
pub fn set_kind_for_test(pa: PhysAddr, u: Use) -> u8 {
    let t = tables();
    t.pages[t.index(pa.pfn())]
        .kind
        .swap(u as u8, Ordering::Relaxed)
}
