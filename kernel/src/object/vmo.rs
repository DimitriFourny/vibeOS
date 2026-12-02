//! Virtual memory objects: the unit of memory userspace maps and shares.
//!
//! * **Anonymous** VMOs are zero-filled and committed lazily: a page gets a frame the first time
//!   anyone touches it (page fault or kernel write), so reserving a big heap or stack costs
//!   nothing until used. Their frames are freed when the last reference (handle or mapping)
//!   goes away.
//! * **Physical** VMOs cover fixed physical pages the VMO does not own; mapping them is
//!   zero-copy. Either one run from a base address (system image files), or the pages of a
//!   [`PageSource`] the VMO keeps alive (a framebuffer, possibly in several runs, which outlives
//!   a mode change while mapped).
//!
//! Committing user pages fails once free RAM falls under [`RESERVE_PAGES`], which keeps the
//! kernel itself alive when userspace exhausts memory.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicUsize, Ordering};

use vibe_abi::obj;

use super::{Error, KResult, KernelObject, new_koid};
use crate::arch::mmu::MapFlags;
use crate::mm::frame::{self, PAGE_SIZE};
use crate::mm::kpage::{self, Use};
use crate::mm::{PhysAddr, VirtAddr};
use crate::sync::SpinLock;

pub use crate::mm::frame::RESERVE_PAGES;

/// Committed anonymous pages in all VMOs (for statistics and leak tests).
static COMMITTED: AtomicUsize = AtomicUsize::new(0);
/// Live VMO count.
static LIVE: AtomicUsize = AtomicUsize::new(0);

pub fn committed_pages() -> usize {
    COMMITTED.load(Ordering::Relaxed)
}

pub fn live_vmos() -> usize {
    LIVE.load(Ordering::Relaxed)
}

/// Committed pages of an anonymous VMO: a two-level radix tree whose nodes are whole frames
/// (512 entries each), so its metadata costs 8 bytes per page and goes straight back to the
/// frame allocator when the VMO dies (the kernel heap never grows with user memory).
struct PageTree {
    /// Frame of 512 leaf-frame addresses (0 = none).
    dir: Option<PhysAddr>,
    count: usize,
}

const FANOUT: usize = PAGE_SIZE / 8;
const _: () = assert!(FANOUT * FANOUT * PAGE_SIZE >= vibe_abi::limits::VMO_MAX);

fn slot(table: PhysAddr, i: usize) -> *mut u64 {
    // SAFETY-free address computation; dereferenced by callers that own `table`.
    (table.to_virt().as_usize() + i * 8) as *mut u64
}

impl PageTree {
    const fn new() -> Self {
        Self {
            dir: None,
            count: 0,
        }
    }

    fn get(&self, idx: usize) -> Option<PhysAddr> {
        let dir = self.dir?;
        // SAFETY: `dir` and its leaves are frames owned by this tree, direct-mapped.
        let leaf = unsafe { slot(dir, idx / FANOUT).read() };
        if leaf == 0 {
            return None;
        }
        // SAFETY: as above.
        let pa = unsafe { slot(PhysAddr::new(leaf as usize), idx % FANOUT).read() };
        (pa != 0).then_some(PhysAddr::new(pa as usize))
    }

    /// Records `pa` for page `idx` (which must be empty).
    fn insert(&mut self, idx: usize, pa: PhysAddr) -> KResult<()> {
        let dir = match self.dir {
            Some(d) => d,
            None => {
                let d = kpage::alloc_zeroed(Use::VmoNode).ok_or(Error::NO_MEMORY)?;
                self.dir = Some(d);
                d
            }
        };
        // SAFETY: tree-owned frames, direct-mapped; we hold the VMO's page lock.
        unsafe {
            let mut leaf = slot(dir, idx / FANOUT).read();
            if leaf == 0 {
                leaf = kpage::alloc_zeroed(Use::VmoNode)
                    .ok_or(Error::NO_MEMORY)?
                    .as_u64();
                slot(dir, idx / FANOUT).write(leaf);
            }
            slot(PhysAddr::new(leaf as usize), idx % FANOUT).write(pa.as_u64());
        }
        self.count += 1;
        Ok(())
    }

    /// Frees every page and node. Runs without the VMO's lock (the tree is no longer shared)
    /// so interrupts stay masked for one batch of frees at a time, never for the whole tree:
    /// a VMO of 1 GiB holds 262144 frames.
    fn clear(&mut self) -> usize {
        let Some(dir) = self.dir.take() else { return 0 };
        let mut freed = 0;
        let mut batch = [PhysAddr::new(0); frame::FREE_BATCH];
        let mut n = 0;
        for i in 0..FANOUT {
            // SAFETY: tree-owned frames, direct-mapped; the tree is being destroyed.
            let leaf = unsafe { slot(dir, i).read() };
            if leaf == 0 {
                continue;
            }
            for j in 0..FANOUT {
                // SAFETY: as above.
                let pa = unsafe { slot(PhysAddr::new(leaf as usize), j).read() };
                if pa != 0 {
                    batch[n] = PhysAddr::new(pa as usize);
                    n += 1;
                    if n == batch.len() {
                        frame::free_frames(&batch);
                        n = 0;
                    }
                    freed += 1;
                }
            }
            kpage::free(PhysAddr::new(leaf as usize), Use::VmoNode);
        }
        frame::free_frames(&batch[..n]);
        kpage::free(dir, Use::VmoNode);
        self.count = 0;
        freed
    }
}

/// Owner of the pages of a physical VMO, kept alive as long as the VMO.
pub trait PageSource: Send + Sync {
    /// Physical address of page `idx` (below the VMO's page count).
    fn page(&self, idx: usize) -> PhysAddr;
}

enum Kind {
    Anon {
        pages: SpinLock<PageTree>,
    },
    Phys {
        base: PhysAddr,
        flags: MapFlags,
    },
    /// Pages of an owner kept alive while the VMO (handle or mapping) lives, e.g. a
    /// framebuffer that was replaced by a mode change.
    Source {
        src: Arc<dyn PageSource>,
        flags: MapFlags,
    },
}

pub struct Vmo {
    koid: u64,
    size: usize,
    kind: Kind,
    /// User mappings (regions, in any process) of this VMO: per-process memory accounting
    /// tells private pages from shared ones with it.
    mappings: AtomicUsize,
}

fn commit_frame() -> KResult<PhysAddr> {
    // Under the reserve: a spare kernel arena (2 MiB kept while memory was plentiful) goes
    // back first, so applications are not refused while it sits idle.
    if frame::stats().free_pages < RESERVE_PAGES
        && !(kpage::give_back_spares() && frame::stats().free_pages >= RESERVE_PAGES)
    {
        return Err(Error::NO_MEMORY);
    }
    let pa = frame::alloc_zeroed_frame().ok_or(Error::NO_MEMORY)?;
    COMMITTED.fetch_add(1, Ordering::Relaxed);
    Ok(pa)
}

impl Vmo {
    /// Anonymous, lazily committed VMO of `size` bytes (rounded up to pages).
    pub fn new_anon(size: usize) -> KResult<Arc<Self>> {
        if size == 0 || size > vibe_abi::limits::VMO_MAX {
            return Err(Error::INVALID);
        }
        LIVE.fetch_add(1, Ordering::Relaxed);
        Ok(Arc::new(Self {
            koid: new_koid(),
            size: size.div_ceil(PAGE_SIZE) * PAGE_SIZE,
            kind: Kind::Anon {
                pages: SpinLock::new(PageTree::new()),
            },
            mappings: AtomicUsize::new(0),
        }))
    }

    /// VMO over `[base, base+size)` of physical memory it does not own. `flags` adds the memory
    /// type (e.g. `MapFlags::UNCACHED` for a framebuffer).
    pub fn new_physical(base: PhysAddr, size: usize, flags: MapFlags) -> Arc<Self> {
        assert!(base.is_aligned(PAGE_SIZE));
        Self::new_kind(size, Kind::Phys { base, flags })
    }

    /// Physical VMO over the first `size` bytes (rounded up to pages) of `src`'s pages,
    /// keeping `src` alive as long as the VMO.
    pub fn new_source(src: Arc<dyn PageSource>, size: usize, flags: MapFlags) -> Arc<Self> {
        Self::new_kind(size, Kind::Source { src, flags })
    }

    fn new_kind(size: usize, kind: Kind) -> Arc<Self> {
        LIVE.fetch_add(1, Ordering::Relaxed);
        Arc::new(Self {
            koid: new_koid(),
            size: size.div_ceil(PAGE_SIZE) * PAGE_SIZE,
            kind,
            mappings: AtomicUsize::new(0),
        })
    }

    pub fn size(&self) -> usize {
        self.size
    }

    pub fn pages(&self) -> usize {
        self.size / PAGE_SIZE
    }

    pub fn is_physical(&self) -> bool {
        !matches!(self.kind, Kind::Anon { .. })
    }

    /// A user mapping of this VMO was created / removed (`proc::vm` regions).
    pub fn mapping_added(&self) {
        self.mappings.fetch_add(1, Ordering::Relaxed);
    }

    pub fn mapping_removed(&self) {
        self.mappings.fetch_sub(1, Ordering::Relaxed);
    }

    /// Current number of user mappings.
    pub fn mappings(&self) -> usize {
        self.mappings.load(Ordering::Relaxed)
    }

    /// Extra mapping attributes (memory type) required by this VMO.
    pub fn map_flags(&self) -> MapFlags {
        match self.kind {
            Kind::Phys { flags, .. } | Kind::Source { flags, .. } => flags,
            Kind::Anon { .. } => MapFlags::READ,
        }
    }

    pub fn committed(&self) -> usize {
        match &self.kind {
            Kind::Anon { pages } => pages.lock().count,
            Kind::Phys { .. } | Kind::Source { .. } => self.pages(),
        }
    }

    /// Frame backing page `idx`, committing (allocating a zeroed frame) if needed.
    pub fn page(&self, idx: usize) -> KResult<PhysAddr> {
        if idx >= self.pages() {
            return Err(Error::OUT_OF_RANGE);
        }
        match &self.kind {
            Kind::Phys { base, .. } => Ok(base.add(idx * PAGE_SIZE)),
            Kind::Source { src, .. } => Ok(src.page(idx)),
            Kind::Anon { pages } => {
                if let Some(pa) = pages.lock().get(idx) {
                    return Ok(pa);
                }
                // Allocate (and zero) outside the lock; a racing committer may win.
                let fresh = commit_frame()?;
                let mut p = pages.lock();
                let existing = p.get(idx);
                let r = match existing {
                    Some(pa) => Err(pa),
                    None => p
                        .insert(idx, fresh)
                        .map(|()| fresh)
                        .map_err(|_| PhysAddr::new(0)),
                };
                drop(p);
                match r {
                    Ok(pa) => Ok(pa),
                    Err(pa) => {
                        frame::free_frame(fresh);
                        COMMITTED.fetch_sub(1, Ordering::Relaxed);
                        if pa.as_usize() == 0 {
                            Err(Error::NO_MEMORY)
                        } else {
                            Ok(pa)
                        }
                    }
                }
            }
        }
    }

    /// Frame backing page `idx` if it is committed.
    pub fn page_if_committed(&self, idx: usize) -> Option<PhysAddr> {
        match &self.kind {
            Kind::Phys { base, .. } => (idx < self.pages()).then(|| base.add(idx * PAGE_SIZE)),
            Kind::Source { src, .. } => (idx < self.pages()).then(|| src.page(idx)),
            Kind::Anon { pages } => pages.lock().get(idx),
        }
    }

    /// Kernel-side write (ELF data, startup block). Commits pages as needed.
    pub fn write(&self, offset: usize, data: &[u8]) -> KResult<()> {
        if self.is_physical() {
            return Err(Error::ACCESS);
        }
        let end = offset.checked_add(data.len()).ok_or(Error::OUT_OF_RANGE)?;
        if end > self.size {
            return Err(Error::OUT_OF_RANGE);
        }
        let mut done = 0;
        while done < data.len() {
            let off = offset + done;
            let in_page = off % PAGE_SIZE;
            let n = (PAGE_SIZE - in_page).min(data.len() - done);
            let pa = self.page(off / PAGE_SIZE)?;
            let dst: *mut u8 = VirtAddr::new(pa.to_virt().as_usize() + in_page).as_mut_ptr();
            // SAFETY: `pa` is a committed frame owned by this VMO, reached through the direct
            // map; `[in_page, in_page + n)` lies inside it.
            unsafe { core::ptr::copy_nonoverlapping(data[done..].as_ptr(), dst, n) };
            done += n;
        }
        Ok(())
    }

    /// Kernel-side read. Uncommitted anonymous pages read as zero (without committing).
    pub fn read(&self, offset: usize, buf: &mut [u8]) -> KResult<()> {
        let end = offset.checked_add(buf.len()).ok_or(Error::OUT_OF_RANGE)?;
        if end > self.size {
            return Err(Error::OUT_OF_RANGE);
        }
        let mut done = 0;
        while done < buf.len() {
            let off = offset + done;
            let in_page = off % PAGE_SIZE;
            let n = (PAGE_SIZE - in_page).min(buf.len() - done);
            match self.page_if_committed(off / PAGE_SIZE) {
                Some(pa) => {
                    let src: *const u8 = VirtAddr::new(pa.to_virt().as_usize() + in_page).as_ptr();
                    // SAFETY: as in `write`; the frame stays alive while `self` does.
                    unsafe { core::ptr::copy_nonoverlapping(src, buf[done..].as_mut_ptr(), n) };
                }
                None => buf[done..done + n].fill(0),
            }
            done += n;
        }
        Ok(())
    }
}

impl Drop for Vmo {
    fn drop(&mut self) {
        LIVE.fetch_sub(1, Ordering::Relaxed);
        if let Kind::Anon { pages } = &mut self.kind {
            // Not under the lock: it would mask interrupts for the whole tree.
            let n = pages.get_mut().clear();
            COMMITTED.fetch_sub(n, Ordering::Relaxed);
        }
    }
}

impl KernelObject for Vmo {
    fn obj_type(&self) -> u32 {
        obj::VMO
    }
    fn koid(&self) -> u64 {
        self.koid
    }
}
