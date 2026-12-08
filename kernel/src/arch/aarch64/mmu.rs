//! Stage-1 translation tables (4 KiB granule, 48-bit VA, 4 levels) and TLB maintenance.
//!
//! [`PageTable`] is used both for the kernel (TTBR1, global mappings) and for user address
//! spaces (TTBR0, non-global mappings tagged with an ASID). It only manages translation tables;
//! whoever maps frames owns them (unmap reports each removed physical address).
//!
//! In user tables every table descriptor also records how many valid entries the table it
//! points to holds (in bits 11:2, which the walker ignores), so unmapping frees a table as soon
//! as it becomes empty without scanning it.

use core::arch::asm;
use core::fmt;
use core::ops::BitOr;

use crate::mm::addr::{PhysAddr, VirtAddr};
use crate::mm::kpage::{self, Use};

pub const PAGE_SIZE: usize = 4096;
pub const PAGE_SHIFT: usize = 12;
const ENTRIES: usize = 512;
const SIZE_2M: usize = 2 << 20;
const SIZE_1G: usize = 1 << 30;

// MAIR_EL1 attribute indices.
pub const MT_DEVICE_NGNRNE: u64 = 0;
pub const MT_NORMAL: u64 = 1;
pub const MT_DEVICE_NGNRE: u64 = 2;
pub const MT_NORMAL_NC: u64 = 3;
/// idx0 Device-nGnRnE, idx1 Normal WB RA/WA, idx2 Device-nGnRE, idx3 Normal non-cacheable.
pub const MAIR_VALUE: u64 = 0x44_04_ff_00;

/// TCR_EL1 without IPS/AS (filled in at runtime from ID_AA64MMFR0_EL1):
/// T0SZ=T1SZ=16 (48-bit), 4 KiB granules, inner-shareable write-back walks.
pub const TCR_BASE: u64 = 16
    | (1 << 8)
    | (1 << 10)
    | (3 << 12)
    | (16 << 16)
    | (1 << 24)
    | (1 << 26)
    | (3 << 28)
    | (2 << 30);

/// SCTLR_EL1 RES1 bits (ARMv8.0), MMU off.
pub const SCTLR_MMU_OFF: u64 = 0x30d0_0800;
/// MMU, caches, SP alignment checks, EL0 DC ZVA/CTR access, EL0 WFI/WFE not trapped.
pub const SCTLR_VALUE: u64 = SCTLR_MMU_OFF
    | 1             // M
    | (1 << 2)      // C
    | (1 << 3)      // SA
    | (1 << 4)      // SA0
    | (1 << 12)     // I
    | (1 << 14)     // DZE
    | (1 << 15)     // UCT
    | (1 << 16)     // nTWI
    | (1 << 18); // nTWE

const DESC_VALID: u64 = 1;
const DESC_TABLE: u64 = 0b11;
const DESC_PAGE: u64 = 0b11;
const DESC_BLOCK: u64 = 0b01;
const DESC_TYPE_MASK: u64 = 0b11;
const ATTR_SHIFT: u64 = 2;
const AP_EL0: u64 = 1 << 6;
const AP_RO: u64 = 1 << 7;
const SH_INNER: u64 = 3 << 8;
const AF: u64 = 1 << 10;
const NG: u64 = 1 << 11;
const PXN: u64 = 1 << 53;
const UXN: u64 = 1 << 54;
const ADDR_MASK: u64 = 0x0000_ffff_ffff_f000;
/// Live-entry count of the next-level table, kept in the IGNORED bits 11:2 of a stage-1 table
/// descriptor (user tables only; not used by FEAT_HAFT/LPA2, which we never enable).
const COUNT_SHIFT: u64 = 2;
const COUNT_MASK: u64 = 0x3ff << COUNT_SHIFT;

/// Early boot block descriptors (used by the boot assembly).
pub const BOOT_NORMAL_BLOCK: u64 = DESC_BLOCK | (MT_NORMAL << ATTR_SHIFT) | SH_INNER | AF;
pub const BOOT_DEVICE_BLOCK: u64 = DESC_BLOCK | (MT_DEVICE_NGNRNE << ATTR_SHIFT) | AF | PXN | UXN;

/// Above this many pages a range operation flushes the whole ASID / TLB instead of per page.
const TLB_FLUSH_ALL_THRESHOLD: usize = 32;

/// Mapping attributes. Combine with `|`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct MapFlags(u32);

impl MapFlags {
    pub const READ: Self = Self(1);
    pub const WRITE: Self = Self(2);
    pub const EXEC: Self = Self(4);
    /// Accessible from EL0 (only meaningful in user address spaces).
    pub const USER: Self = Self(8);
    /// Device-nGnRE memory (MMIO). Never executable.
    pub const DEVICE: Self = Self(16);
    /// Normal non-cacheable memory.
    pub const UNCACHED: Self = Self(32);

    pub const RW: Self = Self(1 | 2);
    pub const RX: Self = Self(1 | 4);

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
    pub const fn bits(self) -> u32 {
        self.0
    }
}

impl BitOr for MapFlags {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        self.union(rhs)
    }
}

impl fmt::Debug for MapFlags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names = [
            (Self::READ, 'r'),
            (Self::WRITE, 'w'),
            (Self::EXEC, 'x'),
            (Self::USER, 'u'),
            (Self::DEVICE, 'd'),
            (Self::UNCACHED, 'n'),
        ];
        for (flag, c) in names {
            if self.contains(flag) {
                write!(f, "{c}")?;
            } else {
                f.write_str("-")?;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapError {
    NoMemory,
    AlreadyMapped,
    NotMapped,
    Misaligned,
    /// The range partially overlaps a block (huge) mapping.
    BlockConflict,
}

/// A 4-level translation table tree.
pub struct PageTable {
    root: PhysAddr,
    asid: u16,
    kernel: bool,
}

#[inline]
fn index(va: usize, level: usize) -> usize {
    (va >> (39 - 9 * level)) & (ENTRIES - 1)
}

#[inline]
fn table_ptr(pa: u64) -> *mut u64 {
    PhysAddr::new((pa & ADDR_MASK) as usize)
        .to_virt()
        .as_mut_ptr::<u64>()
}

#[inline]
fn read_entry(table: u64, idx: usize) -> u64 {
    // SAFETY: `table` is a live translation table page reachable through the direct map and
    // `idx < 512`.
    unsafe { table_ptr(table).add(idx).read_volatile() }
}

#[inline]
fn write_entry(table: u64, idx: usize, val: u64) {
    // SAFETY: as in `read_entry`; single aligned 64-bit store, atomic for the table walker.
    unsafe { table_ptr(table).add(idx).write_volatile(val) }
}

/// Adds `delta` to the live-entry count stored in the table descriptor `parent[idx]`; returns
/// the new count. Only ignored bits change, so no break-before-make or TLB maintenance.
#[inline]
fn adjust_count(parent: u64, idx: usize, delta: i64) -> u64 {
    let d = read_entry(parent, idx);
    let c = (((d & COUNT_MASK) >> COUNT_SHIFT) as i64 + delta) as u64;
    debug_assert!(c <= ENTRIES as u64, "page-table entry count out of range");
    write_entry(
        parent,
        idx,
        (d & !COUNT_MASK) | ((c << COUNT_SHIFT) & COUNT_MASK),
    );
    c
}

impl PageTable {
    /// Kernel (TTBR1) table: global, never ASID-tagged.
    pub fn new_kernel() -> Result<Self, MapError> {
        let root = kpage::alloc_zeroed(Use::PageTable).ok_or(MapError::NoMemory)?;
        Ok(Self {
            root,
            asid: 0,
            kernel: true,
        })
    }

    /// User (TTBR0) table with the given ASID; all mappings are non-global.
    pub fn new_user(asid: u16) -> Result<Self, MapError> {
        let root = kpage::alloc_zeroed(Use::PageTable).ok_or(MapError::NoMemory)?;
        Ok(Self {
            root,
            asid,
            kernel: false,
        })
    }

    pub fn root(&self) -> PhysAddr {
        self.root
    }

    pub fn asid(&self) -> u16 {
        self.asid
    }

    /// TTBRx_EL1 value for this table (ASID in bits 63:48).
    pub fn ttbr(&self) -> u64 {
        self.root.as_usize() as u64 | ((self.asid as u64) << 48)
    }

    fn leaf_attrs(&self, flags: MapFlags) -> u64 {
        let mut d = AF;
        if flags.contains(MapFlags::DEVICE) {
            d |= MT_DEVICE_NGNRE << ATTR_SHIFT;
        } else if flags.contains(MapFlags::UNCACHED) {
            d |= (MT_NORMAL_NC << ATTR_SHIFT) | SH_INNER;
        } else {
            d |= (MT_NORMAL << ATTR_SHIFT) | SH_INNER;
        }
        if !flags.contains(MapFlags::WRITE) {
            d |= AP_RO;
        }
        let exec = flags.contains(MapFlags::EXEC) && !flags.contains(MapFlags::DEVICE);
        if flags.contains(MapFlags::USER) && !self.kernel {
            // The kernel never executes user memory.
            d |= AP_EL0 | PXN;
            if !exec {
                d |= UXN;
            }
        } else {
            d |= UXN;
            if !exec {
                d |= PXN;
            }
        }
        if !self.kernel {
            d |= NG;
        }
        d
    }

    fn decode_flags(desc: u64) -> MapFlags {
        let mut f = MapFlags::READ;
        if desc & AP_RO == 0 {
            f = f | MapFlags::WRITE;
        }
        if desc & AP_EL0 != 0 {
            f = f | MapFlags::USER;
            if desc & UXN == 0 {
                f = f | MapFlags::EXEC;
            }
        } else if desc & PXN == 0 {
            f = f | MapFlags::EXEC;
        }
        match (desc >> ATTR_SHIFT) & 7 {
            MT_DEVICE_NGNRE | MT_DEVICE_NGNRNE => f = f | MapFlags::DEVICE,
            MT_NORMAL_NC => f = f | MapFlags::UNCACHED,
            _ => {}
        }
        f
    }

    /// Walks to the table at `level` covering `va`, allocating intermediate tables. Returns it
    /// and the descriptor pointing to it (parent table, index), if it is not the root.
    fn walk_create(
        &mut self,
        va: usize,
        level: usize,
    ) -> Result<(u64, Option<(u64, usize)>), MapError> {
        let mut table = self.root.as_usize() as u64;
        let mut parent = None;
        for l in 0..level {
            let idx = index(va, l);
            let e = read_entry(table, idx);
            let next = if e & DESC_VALID == 0 {
                let new = kpage::alloc_zeroed(Use::PageTable).ok_or(MapError::NoMemory)?;
                // Zeroed contents must be visible to the walker before the table is linked.
                // SAFETY: barrier only.
                unsafe { asm!("dsb ishst", options(nostack, preserves_flags)) };
                write_entry(table, idx, new.as_usize() as u64 | DESC_TABLE);
                if !self.kernel
                    && let Some((p, pi)) = parent
                {
                    adjust_count(p, pi, 1);
                }
                new.as_usize() as u64
            } else if e & DESC_TYPE_MASK == DESC_BLOCK {
                return Err(MapError::BlockConflict);
            } else {
                e & ADDR_MASK
            };
            parent = Some((table, idx));
            table = next;
        }
        Ok((table, parent))
    }

    /// After the leaf of `va` at `level` was cleared: drops the count of its table and frees
    /// every table on the path that became empty (unlinked now, pushed on `freed`, an
    /// intrusive list through entry 0 — page-aligned values, so never a valid descriptor; the
    /// frames are released once the TLB no longer caches walks through them).
    fn release_path(&mut self, va: usize, level: usize, freed: &mut u64) {
        let mut tables = [0u64; 4];
        tables[0] = self.root.as_usize() as u64;
        for l in 0..level {
            tables[l + 1] = read_entry(tables[l], index(va, l)) & ADDR_MASK;
        }
        for l in (1..=level).rev() {
            let (p, pi) = (tables[l - 1], index(va, l - 1));
            if adjust_count(p, pi, -1) != 0 {
                return;
            }
            write_entry(p, pi, 0);
            write_entry(tables[l], 0, *freed);
            *freed = tables[l];
        }
    }

    /// Finds the leaf entry for `va`: (table, index, level). None if unmapped.
    fn walk(&self, va: usize) -> Option<(u64, usize, usize)> {
        self.walk_or_hole(va).ok()
    }

    /// Like [`walk`](Self::walk), but on a miss returns the size of the unmapped span that
    /// starts at the aligned-down `va` (a missing table covers 2 MiB / 1 GiB / 512 GiB), so
    /// range operations skip empty subtrees instead of probing every page.
    fn walk_or_hole(&self, va: usize) -> Result<(u64, usize, usize), usize> {
        let mut table = self.root.as_usize() as u64;
        for l in 0..4 {
            let idx = index(va, l);
            let e = read_entry(table, idx);
            if e & DESC_VALID == 0 {
                return Err(PAGE_SIZE << (9 * (3 - l)));
            }
            if l == 3 || e & DESC_TYPE_MASK == DESC_BLOCK {
                return Ok((table, idx, l));
            }
            table = e & ADDR_MASK;
        }
        Err(PAGE_SIZE)
    }

    fn map_one(&mut self, va: usize, pa: usize, level: usize, attrs: u64) -> Result<(), MapError> {
        let (table, parent) = self.walk_create(va, level)?;
        let idx = index(va, level);
        let e = read_entry(table, idx);
        if e & DESC_VALID != 0 {
            return Err(if e & DESC_TYPE_MASK == DESC_TABLE && level < 3 {
                MapError::BlockConflict
            } else {
                MapError::AlreadyMapped
            });
        }
        let kind = if level == 3 { DESC_PAGE } else { DESC_BLOCK };
        write_entry(table, idx, (pa as u64 & ADDR_MASK) | attrs | kind);
        if !self.kernel
            && let Some((p, pi)) = parent
        {
            adjust_count(p, pi, 1);
        }
        Ok(())
    }

    /// Maps `[va, va+len)` to `[pa, pa+len)` with 4 KiB pages. Fails (and rolls back) if any
    /// page is already mapped. No TLB maintenance is needed for invalid->valid changes.
    pub fn map(
        &mut self,
        va: VirtAddr,
        pa: PhysAddr,
        len: usize,
        flags: MapFlags,
    ) -> Result<(), MapError> {
        self.map_inner(va.as_usize(), pa.as_usize(), len, flags, false)
    }

    /// Like [`map`](Self::map) but uses 2 MiB / 1 GiB block mappings where alignment allows.
    /// Block mappings can only be unmapped/protected as a whole.
    pub fn map_huge(
        &mut self,
        va: VirtAddr,
        pa: PhysAddr,
        len: usize,
        flags: MapFlags,
    ) -> Result<(), MapError> {
        self.map_inner(va.as_usize(), pa.as_usize(), len, flags, true)
    }

    fn map_inner(
        &mut self,
        va: usize,
        pa: usize,
        len: usize,
        flags: MapFlags,
        huge: bool,
    ) -> Result<(), MapError> {
        if (va | pa | len) & (PAGE_SIZE - 1) != 0 {
            return Err(MapError::Misaligned);
        }
        let attrs = self.leaf_attrs(flags);
        let mut off = 0;
        while off < len {
            let (v, p, rem) = (va + off, pa + off, len - off);
            let (level, size) = if huge && (v | p) & (SIZE_1G - 1) == 0 && rem >= SIZE_1G {
                (1, SIZE_1G)
            } else if huge && (v | p) & (SIZE_2M - 1) == 0 && rem >= SIZE_2M {
                (2, SIZE_2M)
            } else {
                (3, PAGE_SIZE)
            };
            if let Err(e) = self.map_one(v, p, level, attrs) {
                if off > 0 {
                    let _ = self.unmap(VirtAddr::new(va), off, |_, _| {});
                }
                return Err(e);
            }
            off += size;
        }
        // SAFETY: barriers only; publish the new entries to the table walker.
        unsafe { asm!("dsb ishst", "isb", options(nostack, preserves_flags)) };
        Ok(())
    }

    /// Unmaps every mapped page in `[va, va+len)`, calling `f(va, pa)` for each removed leaf
    /// (block leaves report their base). Unmapped holes are skipped. Flushes the TLB. In user
    /// tables, tables left empty are freed (after the TLB flush).
    pub fn unmap(
        &mut self,
        va: VirtAddr,
        len: usize,
        mut f: impl FnMut(VirtAddr, PhysAddr),
    ) -> Result<(), MapError> {
        let (start, end) = (va.as_usize(), va.as_usize() + len);
        if (start | len) & (PAGE_SIZE - 1) != 0 {
            return Err(MapError::Misaligned);
        }
        let npages = len / PAGE_SIZE;
        let mut v = start;
        let mut freed = 0u64;
        let mut result = Ok(());
        while v < end {
            match self.walk_or_hole(v) {
                Err(span) => v = (v & !(span - 1)).saturating_add(span),
                Ok((table, idx, level)) => {
                    let size = PAGE_SIZE << (9 * (3 - level));
                    if v & (size - 1) != 0 || v + size > end {
                        result = Err(MapError::BlockConflict);
                        break;
                    }
                    let e = read_entry(table, idx);
                    write_entry(table, idx, 0);
                    if !self.kernel {
                        self.release_path(v, level, &mut freed);
                    }
                    // A by-VA invalidation also drops cached walks through the tables just
                    // unlinked on this VA's path.
                    if npages <= TLB_FLUSH_ALL_THRESHOLD {
                        self.flush_page(v);
                    }
                    f(VirtAddr::new(v), PhysAddr::new((e & ADDR_MASK) as usize));
                    v += size;
                }
            }
        }
        if npages > TLB_FLUSH_ALL_THRESHOLD {
            self.flush_all();
        }
        tlb_sync();
        // No CPU can walk through the unlinked tables any more.
        while freed != 0 {
            let next = read_entry(freed, 0);
            kpage::free(PhysAddr::new(freed as usize), Use::PageTable);
            freed = next;
        }
        result
    }

    /// Changes the attributes of every mapped page in `[va, va+len)`.
    pub fn protect(&mut self, va: VirtAddr, len: usize, flags: MapFlags) -> Result<(), MapError> {
        let (start, end) = (va.as_usize(), va.as_usize() + len);
        if (start | len) & (PAGE_SIZE - 1) != 0 {
            return Err(MapError::Misaligned);
        }
        let attrs = self.leaf_attrs(flags);
        let npages = len / PAGE_SIZE;
        let mut v = start;
        let mut changed = 0usize;
        let mut result = Ok(());
        while v < end {
            match self.walk(v) {
                None => {
                    result = Err(MapError::NotMapped);
                    break;
                }
                Some((table, idx, level)) => {
                    let size = PAGE_SIZE << (9 * (3 - level));
                    if v & (size - 1) != 0 || v + size > end {
                        result = Err(MapError::BlockConflict);
                        break;
                    }
                    let e = read_entry(table, idx);
                    // Permission/attribute-only change on the same output address: allowed
                    // without break-before-make for permissions; memory type changes on live
                    // mappings are the caller's responsibility.
                    write_entry(table, idx, (e & (ADDR_MASK | DESC_TYPE_MASK)) | attrs);
                    changed += 1;
                    if npages <= TLB_FLUSH_ALL_THRESHOLD {
                        self.flush_page(v);
                    }
                    v += size;
                }
            }
        }
        if changed > 0 {
            if npages > TLB_FLUSH_ALL_THRESHOLD {
                self.flush_all();
            }
            tlb_sync();
        }
        result
    }

    /// Changes the attributes of every currently mapped page in `[va, va+len)`, skipping unmapped
    /// subtrees whole.
    pub fn protect_mapped(
        &mut self,
        va: VirtAddr,
        len: usize,
        flags: MapFlags,
    ) -> Result<(), MapError> {
        let (start, end) = (va.as_usize(), va.as_usize() + len);
        if (start | len) & (PAGE_SIZE - 1) != 0 {
            return Err(MapError::Misaligned);
        }
        let attrs = self.leaf_attrs(flags);
        let mut v = start;
        let mut flushed = 0usize;
        let mut flush_all = false;
        let mut result = Ok(());
        while v < end {
            match self.walk_or_hole(v) {
                Err(span) => v = (v & !(span - 1)).saturating_add(span),
                Ok((table, idx, level)) => {
                    let size = PAGE_SIZE << (9 * (3 - level));
                    if v & (size - 1) != 0 || v + size > end {
                        result = Err(MapError::BlockConflict);
                        break;
                    }
                    let e = read_entry(table, idx);
                    write_entry(table, idx, (e & (ADDR_MASK | DESC_TYPE_MASK)) | attrs);
                    if flushed < TLB_FLUSH_ALL_THRESHOLD {
                        self.flush_page(v);
                        flushed += 1;
                    } else {
                        flush_all = true;
                    }
                    v += size;
                }
            }
        }
        if flush_all {
            self.flush_all();
        }
        if flushed > 0 {
            tlb_sync();
        }
        result
    }

    /// Number of 4 KiB pages mapped in `[va, va+len)` (empty subtrees skipped whole).
    pub fn count_mapped(&self, va: VirtAddr, len: usize) -> usize {
        let (mut v, end) = (va.as_usize(), va.as_usize() + len);
        let mut n = 0;
        while v < end {
            match self.walk_or_hole(v) {
                Err(span) => v = (v & !(span - 1)).saturating_add(span),
                Ok((_, _, level)) => {
                    let size = PAGE_SIZE << (9 * (3 - level));
                    let next = ((v & !(size - 1)) + size).min(end);
                    n += (next - v) / PAGE_SIZE;
                    v = next;
                }
            }
        }
        n
    }

    /// Physical address and attributes `va` maps to.
    pub fn translate(&self, va: VirtAddr) -> Option<(PhysAddr, MapFlags)> {
        let v = va.as_usize();
        let (table, idx, level) = self.walk(v)?;
        let e = read_entry(table, idx);
        let size = PAGE_SIZE << (9 * (3 - level));
        let pa = (e & ADDR_MASK) as usize & !(size - 1);
        Some((PhysAddr::new(pa + (v & (size - 1))), Self::decode_flags(e)))
    }

    fn flush_page(&self, va: usize) {
        // SAFETY: TLB maintenance only; `dsb ishst` orders the preceding entry update first.
        unsafe {
            if self.kernel {
                let arg = (va >> PAGE_SHIFT) & 0xfff_ffff_ffff;
                asm!("dsb ishst", "tlbi vaae1is, {0}", in(reg) arg, options(nostack, preserves_flags));
            } else {
                let arg = ((va >> PAGE_SHIFT) & 0xfff_ffff_ffff) | ((self.asid as usize) << 48);
                asm!("dsb ishst", "tlbi vae1is, {0}", in(reg) arg, options(nostack, preserves_flags));
            }
        }
    }

    fn flush_all(&self) {
        if self.kernel {
            flush_tlb_all();
        } else {
            flush_tlb_asid(self.asid);
        }
    }

    fn free_tables(table: u64, level: usize) {
        if level < 3 {
            for i in 0..ENTRIES {
                let e = read_entry(table, i);
                if e & DESC_VALID != 0 && e & DESC_TYPE_MASK == DESC_TABLE {
                    Self::free_tables(e & ADDR_MASK, level + 1);
                }
            }
        }
        kpage::free(PhysAddr::new((table & ADDR_MASK) as usize), Use::PageTable);
    }
}

impl Drop for PageTable {
    /// Frees the translation tables (not the mapped frames). The table must not be live in any
    /// TTBR and its ASID must have been flushed.
    fn drop(&mut self) {
        Self::free_tables(self.root.as_usize() as u64, 0);
    }
}

fn tlb_sync() {
    // SAFETY: barriers only.
    unsafe { asm!("dsb ish", "isb", options(nostack, preserves_flags)) };
}

/// Invalidates all EL1&0 TLB entries on all CPUs.
pub fn flush_tlb_all() {
    // SAFETY: TLB maintenance only.
    unsafe {
        asm!(
            "dsb ishst",
            "tlbi vmalle1is",
            "dsb ish",
            "isb",
            options(nostack, preserves_flags)
        )
    };
}

/// Invalidates all TLB entries tagged with `asid` on all CPUs.
pub fn flush_tlb_asid(asid: u16) {
    let arg = (asid as u64) << 48;
    // SAFETY: TLB maintenance only.
    unsafe {
        asm!("dsb ishst", "tlbi aside1is, {0}", "dsb ish", "isb", in(reg) arg, options(nostack, preserves_flags))
    };
}

/// Installs a user (lower half) translation table.
pub fn set_ttbr0(ttbr: u64) {
    // SAFETY: the caller hands a TTBR value of a live table; the kernel itself runs from TTBR1,
    // so switching TTBR0 cannot unmap the code executing this.
    unsafe { asm!("msr ttbr0_el1, {0}", "isb", in(reg) ttbr, options(nostack, preserves_flags)) };
}

pub fn ttbr0() -> u64 {
    let v: u64;
    // SAFETY: reading a system register.
    unsafe { asm!("mrs {0}, ttbr0_el1", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

/// Switches the kernel (upper half) translation table and flushes all TLBs.
///
/// # Safety
/// The new table must map the running kernel image, stack and per-CPU data at the same
/// virtual addresses as the current one.
pub unsafe fn set_ttbr1(ttbr: u64) {
    // SAFETY: guaranteed by the caller.
    unsafe {
        asm!(
            "dsb ishst",
            "msr ttbr1_el1, {0}",
            "isb",
            "tlbi vmalle1",
            "dsb nsh",
            "isb",
            in(reg) ttbr,
            options(nostack, preserves_flags)
        )
    };
}

/// Number of ASID bits the CPU supports (8 or 16) — matches what `mmu_enable` put in TCR.AS.
pub fn asid_bits() -> u32 {
    let v: u64;
    // SAFETY: read-only ID register.
    unsafe {
        asm!("mrs {0}, id_aa64mmfr0_el1", out(reg) v, options(nomem, nostack, preserves_flags))
    };
    if (v >> 4) & 0xf == 2 { 16 } else { 8 }
}
