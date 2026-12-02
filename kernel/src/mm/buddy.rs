//! Binary buddy allocator over page frame numbers.
//!
//! Free blocks are linked through their own first bytes (via the direct map), so the only
//! metadata is one byte per page: the order of the free block that starts there, or `NOT_FREE`.
//! Blocks are naturally aligned in *physical* address space (order-k blocks start at a PFN
//! multiple of 2^k), which gives aligned DMA buffers for free.

use crate::mm::addr::PhysAddr;

/// Largest block: 2^14 pages = 64 MiB (enough for a 4K framebuffer).
pub const MAX_ORDER: usize = 14;
const NOT_FREE: u8 = 0xff;
/// Blocks per list [`Buddy::alloc_lowest`] looks at.
pub const LOWEST_SCAN: usize = 64;
const NIL: usize = usize::MAX;

#[repr(C)]
struct FreeNode {
    next: usize,
    prev: usize,
}

pub struct Buddy {
    base_pfn: usize,
    end_pfn: usize,
    state: *mut u8,
    heads: [usize; MAX_ORDER + 1],
    /// Free blocks on each list (diagnostics: the free-block histogram).
    blocks: [u32; MAX_ORDER + 1],
    free_pages: usize,
    managed_pages: usize,
}

// SAFETY: the allocator owns its metadata and the free pages it links; access is serialised by
// the lock that wraps it.
unsafe impl Send for Buddy {}

/// Smallest order whose block holds `n` pages.
pub fn order_for(n: usize) -> usize {
    n.max(1).next_power_of_two().trailing_zeros() as usize
}

impl Buddy {
    /// Creates an empty allocator for PFNs `[base_pfn, end_pfn)`.
    ///
    /// # Safety
    /// `state` must point to `end_pfn - base_pfn` writable bytes owned by the allocator for its
    /// whole life, and every page later added must be RAM reachable through the direct map and
    /// not used by anything else while free.
    pub unsafe fn new(base_pfn: usize, end_pfn: usize, state: *mut u8) -> Self {
        // SAFETY: guaranteed by the caller.
        unsafe { core::ptr::write_bytes(state, NOT_FREE, end_pfn - base_pfn) };
        Self {
            base_pfn,
            end_pfn,
            state,
            heads: [NIL; MAX_ORDER + 1],
            blocks: [0; MAX_ORDER + 1],
            free_pages: 0,
            managed_pages: 0,
        }
    }

    #[inline]
    fn st(&self, pfn: usize) -> u8 {
        // SAFETY: callers only pass PFNs inside [base_pfn, end_pfn).
        unsafe { *self.state.add(pfn - self.base_pfn) }
    }

    #[inline]
    fn set_st(&mut self, pfn: usize, v: u8) {
        // SAFETY: as in `st`.
        unsafe { *self.state.add(pfn - self.base_pfn) = v };
    }

    #[inline]
    fn node(pfn: usize) -> *mut FreeNode {
        PhysAddr::from_pfn(pfn).to_virt().as_mut_ptr()
    }

    fn push(&mut self, pfn: usize, order: usize) {
        let head = self.heads[order];
        // SAFETY: `pfn` starts a free block we own; nodes live in free pages.
        unsafe {
            Self::node(pfn).write(FreeNode {
                next: head,
                prev: NIL,
            });
            if head != NIL {
                (*Self::node(head)).prev = pfn;
            }
        }
        self.heads[order] = pfn;
        self.blocks[order] += 1;
        self.set_st(pfn, order as u8);
    }

    fn unlink(&mut self, pfn: usize, order: usize) {
        // SAFETY: `pfn` is on the free list of `order`, so its node is valid.
        let FreeNode { next, prev } = unsafe { Self::node(pfn).read() };
        if prev == NIL {
            self.heads[order] = next;
        } else {
            // SAFETY: neighbours are free blocks on the same list.
            unsafe { (*Self::node(prev)).next = next };
        }
        if next != NIL {
            // SAFETY: as above.
            unsafe { (*Self::node(next)).prev = prev };
        }
        self.blocks[order] -= 1;
        self.set_st(pfn, NOT_FREE);
    }

    /// Calls `f(first_pfn, pages)` for every free block (self-tests).
    #[cfg(feature = "selftest")]
    pub fn for_each_free(&self, mut f: impl FnMut(usize, usize)) {
        for pfn in self.base_pfn..self.end_pfn {
            let o = self.st(pfn);
            if o != NOT_FREE {
                f(pfn, 1 << o);
            }
        }
    }

    /// Hands `[start, end)` (PFNs) to the allocator.
    pub fn add_range(&mut self, start: usize, end: usize) {
        let (s, e) = (start.max(self.base_pfn), end.min(self.end_pfn));
        if s < e {
            self.managed_pages += e - s;
            self.free_range(s, e);
        }
    }

    fn free_range(&mut self, start: usize, end: usize) {
        let mut p = start;
        while p < end {
            let mut order = (p.trailing_zeros() as usize).min(MAX_ORDER);
            while p + (1 << order) > end {
                order -= 1;
            }
            self.free(p, order);
            p += 1 << order;
        }
    }

    /// Allocates a naturally aligned block of 2^order pages; returns its first PFN.
    pub fn alloc(&mut self, order: usize) -> Option<usize> {
        if order > MAX_ORDER {
            return None;
        }
        let k = (order..=MAX_ORDER).find(|&k| self.heads[k] != NIL)?;
        let pfn = self.heads[k];
        self.unlink(pfn, k);
        let mut k = k;
        while k > order {
            k -= 1;
            self.push(pfn + (1 << k), k);
        }
        self.free_pages -= 1 << order;
        Some(pfn)
    }

    /// Frees a block obtained from [`alloc`](Self::alloc) with the same order.
    pub fn free(&mut self, pfn: usize, order: usize) {
        assert!(
            pfn >= self.base_pfn && pfn + (1 << order) <= self.end_pfn,
            "buddy: free of foreign frame {pfn:#x}"
        );
        assert!(
            self.st(pfn) == NOT_FREE,
            "buddy: double free of frame {pfn:#x}"
        );
        self.free_pages += 1 << order;
        let (mut pfn, mut order) = (pfn, order);
        while order < MAX_ORDER {
            let buddy = pfn ^ (1 << order);
            if buddy < self.base_pfn
                || buddy + (1 << order) > self.end_pfn
                || self.st(buddy) != order as u8
            {
                break;
            }
            self.unlink(buddy, order);
            pfn = pfn.min(buddy);
            order += 1;
        }
        self.push(pfn, order);
    }

    /// Allocates exactly `n` physically contiguous pages (the rounding slack is given back).
    /// `None` for `n == 0` (there is no empty allocation to hand out).
    pub fn alloc_pages(&mut self, n: usize) -> Option<usize> {
        if n == 0 {
            return None;
        }
        let order = order_for(n);
        let pfn = self.alloc(order)?;
        if (1 << order) > n {
            self.free_range(pfn + n, pfn + (1 << order));
        }
        Some(pfn)
    }

    /// Allocates the free block of `order` pages at the lowest address among the first
    /// [`LOWEST_SCAN`] blocks of each list of `order` and above (for rare, long-lived
    /// allocations, which then stay packed at the bottom of RAM; the bound keeps the walk, done
    /// with IRQs masked, short on large machines). The block is split from a larger one keeping
    /// its lowest part.
    pub fn alloc_lowest(&mut self, order: usize) -> Option<usize> {
        let mut best: Option<(usize, usize)> = None;
        for (k, &head) in self.heads.iter().enumerate().skip(order) {
            let mut p = head;
            let mut seen = 0;
            while p != NIL && seen < LOWEST_SCAN {
                seen += 1;
                if best.is_none_or(|(b, _)| p < b) {
                    best = Some((p, k));
                }
                // SAFETY: `p` is on the free list of `k`, so its node is valid.
                p = unsafe { Self::node(p).read() }.next;
            }
        }
        let (pfn, mut k) = best?;
        self.unlink(pfn, k);
        while k > order {
            k -= 1;
            self.push(pfn + (1 << k), k);
        }
        self.free_pages -= 1 << order;
        Some(pfn)
    }

    /// Allocates up to `n` contiguous pages: exactly `n` if a block that large is free, else
    /// the whole largest free block (fewer than `n` pages). Returns `(first_pfn, pages)`; `None`
    /// only when nothing is free (or `n == 0`). For callers that can use memory in pieces.
    pub fn alloc_upto(&mut self, n: usize) -> Option<(usize, usize)> {
        if n == 0 {
            return None;
        }
        let largest = self.largest_free_order()?;
        if order_for(n) <= largest {
            return self.alloc_pages(n).map(|p| (p, n));
        }
        self.alloc(largest).map(|p| (p, 1 << largest))
    }

    /// Frees `n` pages starting at `pfn` (any sub-range of earlier allocations).
    pub fn free_pages(&mut self, pfn: usize, n: usize) {
        self.free_range(pfn, pfn + n);
    }

    pub fn free_count(&self) -> usize {
        self.free_pages
    }

    pub fn managed_count(&self) -> usize {
        self.managed_pages
    }

    /// Free blocks per order (index = order).
    pub fn histogram(&self) -> [u32; MAX_ORDER + 1] {
        self.blocks
    }

    /// Largest order with a free block, if any.
    pub fn largest_free_order(&self) -> Option<usize> {
        (0..=MAX_ORDER).rev().find(|&k| self.heads[k] != NIL)
    }
}
