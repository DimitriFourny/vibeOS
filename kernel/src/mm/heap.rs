//! Kernel heap (`#[global_allocator]`).
//!
//! Small objects (<= 2 KiB) come from power-of-two size classes carved out of whole pages, one
//! free list per class. Larger objects go straight to the frame allocator and are reached
//! through the direct map. Slab pages are not returned to the frame allocator (yet).

use core::alloc::{GlobalAlloc, Layout};
use core::ptr;
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::mm::addr::{PhysAddr, VirtAddr};
use crate::mm::frame::{self, PAGE_SIZE};
use crate::mm::layout::DIRECT_MAP_BASE;
use crate::sync::SpinLock;

const MIN_CLASS_SHIFT: usize = 4; // 16 bytes
const NUM_CLASSES: usize = 8; // 16 .. 2048
const MAX_SMALL: usize = 1 << (MIN_CLASS_SHIFT + NUM_CLASSES - 1);

struct FreeList {
    head: usize,
}

static CLASSES: [SpinLock<FreeList>; NUM_CLASSES] =
    [const { SpinLock::new(FreeList { head: 0 }) }; NUM_CLASSES];
static LARGE_BYTES: AtomicUsize = AtomicUsize::new(0);
static SLAB_PAGES: AtomicUsize = AtomicUsize::new(0);

pub struct KernelHeap;

#[global_allocator]
static HEAP: KernelHeap = KernelHeap;

#[inline]
fn class_of(size: usize, align: usize) -> usize {
    let s = size
        .max(align)
        .max(1 << MIN_CLASS_SHIFT)
        .next_power_of_two();
    s.trailing_zeros() as usize - MIN_CLASS_SHIFT
}

fn refill(class: usize, list: &mut FreeList) -> bool {
    let Some(pa) = frame::alloc_frame() else {
        return false;
    };
    SLAB_PAGES.fetch_add(1, Ordering::Relaxed);
    let size = 1 << (class + MIN_CLASS_SHIFT);
    let base = pa.to_virt().as_usize();
    // Thread the new objects onto the list in address order.
    let mut off = PAGE_SIZE;
    while off >= size {
        off -= size;
        let obj = base + off;
        // SAFETY: `obj` lies in the page we just allocated and own.
        unsafe { (obj as *mut usize).write(list.head) };
        list.head = obj;
    }
    true
}

/// Pages needed for a large allocation and whether it needs an order (aligned) block.
fn large_shape(layout: &Layout) -> (usize, Option<usize>) {
    let pages = layout.size().div_ceil(PAGE_SIZE);
    if layout.align() > PAGE_SIZE {
        let order = frame::order_for(pages.max(layout.align() / PAGE_SIZE));
        (pages, Some(order))
    } else {
        (pages, None)
    }
}

// SAFETY: allocations are disjoint (free lists and frames are owned exclusively under locks),
// sizes/alignments honour the layout, and dealloc recomputes the same class/shape.
unsafe impl GlobalAlloc for KernelHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout.size() <= MAX_SMALL && layout.align() <= MAX_SMALL {
            let class = class_of(layout.size(), layout.align());
            let mut list = CLASSES[class].lock();
            if list.head == 0 && !refill(class, &mut list) {
                return ptr::null_mut();
            }
            let obj = list.head;
            // SAFETY: `obj` is a free object of this class; its first word links the next one.
            list.head = unsafe { *(obj as *const usize) };
            return obj as *mut u8;
        }
        let (pages, order) = large_shape(&layout);
        let pa = match order {
            Some(o) => frame::alloc_order(o),
            None => frame::alloc_pages(pages),
        };
        match pa {
            Some(pa) => {
                LARGE_BYTES.fetch_add(pages * PAGE_SIZE, Ordering::Relaxed);
                pa.to_virt().as_mut_ptr()
            }
            None => ptr::null_mut(),
        }
    }

    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        if layout.size() <= MAX_SMALL && layout.align() <= MAX_SMALL {
            let class = class_of(layout.size(), layout.align());
            let mut list = CLASSES[class].lock();
            // SAFETY: `p` was handed out for this class and is now unused.
            unsafe { (p as *mut usize).write(list.head) };
            list.head = p as usize;
            return;
        }
        let (pages, order) = large_shape(&layout);
        let pa = PhysAddr::new(VirtAddr::new(p as usize).as_usize() - DIRECT_MAP_BASE);
        LARGE_BYTES.fetch_sub(pages * PAGE_SIZE, Ordering::Relaxed);
        match order {
            Some(o) => frame::free_order(pa, o),
            None => frame::free_pages(pa, pages),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct HeapStats {
    pub slab_pages: usize,
    pub large_bytes: usize,
}

pub fn stats() -> HeapStats {
    HeapStats {
        slab_pages: SLAB_PAGES.load(Ordering::Relaxed),
        large_bytes: LARGE_BYTES.load(Ordering::Relaxed),
    }
}
