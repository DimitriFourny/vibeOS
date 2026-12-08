//! Kernel thread stacks: 32 KiB mapped in 64 KiB slots of the stack window, the lower half of
//! each slot left unmapped as a guard. The pages are kernel pages ([`kpage`], packed into
//! arenas), mapped one by one: a stack never needs physically contiguous memory. A small cache
//! of still-mapped stacks makes thread churn cheap (no page-table or TLB work).

use alloc::vec::Vec;

use crate::arch::mmu::MapFlags;
use crate::mm::addr::{PhysAddr, VirtAddr};
use crate::mm::frame::PAGE_SIZE;
use crate::mm::kpage::{self, Use};
use crate::mm::layout::{KSTACK_AREA_SIZE, KSTACK_BASE, KSTACK_SIZE, KSTACK_SLOT};
use crate::mm::vm::kernel_space;
use crate::sync::SpinLock;

const PAGES: usize = KSTACK_SIZE / PAGE_SIZE;
const CACHE: usize = 16;

type Pages = [PhysAddr; PAGES];

pub struct KernelStack {
    slot: usize,
    pages: Pages,
}

struct Slots {
    next: usize,
    free: Vec<usize>,
    cache: [Option<(usize, Pages)>; CACHE],
}

static SLOTS: SpinLock<Slots> = SpinLock::new(Slots {
    next: 0,
    free: Vec::new(),
    cache: [None; CACHE],
});

fn slot_top(slot: usize) -> usize {
    KSTACK_BASE + (slot + 1) * KSTACK_SLOT
}

impl KernelStack {
    pub fn new() -> Option<Self> {
        let slot = {
            let mut s = SLOTS.lock();
            if let Some(c) = s.cache.iter_mut().find_map(|c| c.take()) {
                return Some(Self {
                    slot: c.0,
                    pages: c.1,
                });
            }
            match s.free.pop() {
                Some(slot) => slot,
                None => {
                    if (s.next + 1) * KSTACK_SLOT > KSTACK_AREA_SIZE {
                        return None;
                    }
                    s.next += 1;
                    s.next - 1
                }
            }
        };
        let release = |slot| release_slot(slot);
        let mut pages = [PhysAddr::new(0); PAGES];
        for i in 0..PAGES {
            match kpage::alloc(Use::Stack) {
                Some(pa) => pages[i] = pa,
                None => {
                    pages[..i]
                        .iter()
                        .for_each(|&pa| kpage::free(pa, Use::Stack));
                    release(slot);
                    return None;
                }
            }
        }
        let bottom = slot_top(slot) - KSTACK_SIZE;
        let mapped = {
            let mut ks = kernel_space();
            pages.iter().enumerate().all(|(i, &pa)| {
                let va = VirtAddr::new(bottom + i * PAGE_SIZE);
                ks.map(va, pa, PAGE_SIZE, MapFlags::RW).is_ok()
            })
        };
        if !mapped {
            let _ = kernel_space().unmap(VirtAddr::new(bottom), KSTACK_SIZE, |_, _| {});
            pages.iter().for_each(|&pa| kpage::free(pa, Use::Stack));
            release(slot);
            return None;
        }
        Some(Self { slot, pages })
    }

    /// Initial stack pointer (64 KiB aligned).
    pub fn top(&self) -> usize {
        slot_top(self.slot)
    }

    pub fn bottom(&self) -> usize {
        self.top() - KSTACK_SIZE
    }
}

impl Drop for KernelStack {
    fn drop(&mut self) {
        let mut s = SLOTS.lock();
        // Stacks on pages outside the kernel arenas (taken while RAM was fragmented) are not
        // cached: those pages go back first.
        let packed = self.pages.iter().all(|&pa| kpage::in_arena(pa));
        if let Some(c) = s.cache.iter_mut().find(|c| packed && c.is_none()) {
            *c = Some((self.slot, self.pages));
            return;
        }
        drop(s);
        let va = VirtAddr::new(self.bottom());
        let _ = kernel_space().unmap(va, KSTACK_SIZE, |_, _| {});
        self.pages
            .iter()
            .for_each(|&pa| kpage::free(pa, Use::Stack));
        release_slot(self.slot);
    }
}

fn release_slot(slot: usize) {
    let mut s = SLOTS.lock();
    if s.free.try_reserve(1).is_ok() {
        s.free.push(slot);
    }
}
