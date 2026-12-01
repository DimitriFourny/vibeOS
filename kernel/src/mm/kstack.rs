//! Kernel thread stacks: 32 KiB mapped in 64 KiB slots of the stack window, the lower half of
//! each slot left unmapped as a guard. A small cache of still-mapped stacks makes thread churn
//! cheap (no page-table or TLB work).

use alloc::vec::Vec;

use crate::arch::mmu::MapFlags;
use crate::mm::addr::{PhysAddr, VirtAddr};
use crate::mm::frame::{self, PAGE_SIZE};
use crate::mm::layout::{KSTACK_AREA_SIZE, KSTACK_BASE, KSTACK_SIZE, KSTACK_SLOT};
use crate::mm::vm::kernel_space;
use crate::sync::SpinLock;

const PAGES: usize = KSTACK_SIZE / PAGE_SIZE;
const CACHE: usize = 16;

pub struct KernelStack {
    slot: usize,
    pa: PhysAddr,
}

struct Slots {
    next: usize,
    free: Vec<usize>,
    cache: [Option<(usize, PhysAddr)>; CACHE],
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
                return Some(Self { slot: c.0, pa: c.1 });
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
        let release = |slot| SLOTS.lock().free.push(slot);
        let Some(pa) = frame::alloc_pages(PAGES) else {
            release(slot);
            return None;
        };
        let va = VirtAddr::new(slot_top(slot) - KSTACK_SIZE);
        if kernel_space()
            .map(va, pa, KSTACK_SIZE, MapFlags::RW)
            .is_err()
        {
            frame::free_pages(pa, PAGES);
            release(slot);
            return None;
        }
        Some(Self { slot, pa })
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
        if let Some(c) = s.cache.iter_mut().find(|c| c.is_none()) {
            *c = Some((self.slot, self.pa));
            return;
        }
        drop(s);
        let va = VirtAddr::new(self.bottom());
        let _ = kernel_space().unmap(va, KSTACK_SIZE, |_, _| {});
        frame::free_pages(self.pa, PAGES);
        SLOTS.lock().free.push(self.slot);
    }
}
