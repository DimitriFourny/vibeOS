//! The global allocator.
//!
//! * Small objects (<= 32 KiB) come from power-of-two size classes with one free list each,
//!   carved from 4 MiB arena chunks. A chunk is an anonymous VMO mapped read/write; the kernel
//!   commits its pages lazily, so a fresh chunk costs nothing until touched.
//! * Large objects get their own VMO mapping and are unmapped on free, so their memory goes
//!   straight back to the system.
//!
//! One futex mutex protects the allocator; the uncontended path never enters the kernel.

use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::ptr;
use core::sync::atomic::{AtomicUsize, Ordering};

use vibe_abi::vm;

use crate::sync::RawMutex;
use crate::sys;

const MIN_SHIFT: usize = 4;
const CLASSES: usize = 12; // 16 B .. 32 KiB
const MAX_SMALL: usize = 1 << (MIN_SHIFT + CLASSES - 1);
const CHUNK: usize = 4 << 20;
const PAGE: usize = vm::PAGE_SIZE;
/// Small classes are refilled this many bytes at a time.
const BATCH: usize = 16 * 1024;

struct State {
    free: [usize; CLASSES],
    bump: usize,
    end: usize,
}

struct Heap {
    lock: RawMutex,
    st: UnsafeCell<State>,
}

// SAFETY: `st` is only accessed with `lock` held.
unsafe impl Sync for Heap {}

static HEAP: Heap = Heap {
    lock: RawMutex::new(),
    st: UnsafeCell::new(State {
        free: [0; CLASSES],
        bump: 0,
        end: 0,
    }),
};

static CHUNK_BYTES: AtomicUsize = AtomicUsize::new(0);
static LARGE_BYTES: AtomicUsize = AtomicUsize::new(0);

/// Bytes of address space mapped for small-object chunks and for large objects.
pub fn stats() -> (usize, usize) {
    (
        CHUNK_BYTES.load(Ordering::Relaxed),
        LARGE_BYTES.load(Ordering::Relaxed),
    )
}

/// Maps a fresh anonymous region of `len` bytes (page multiple).
fn map_anon(len: usize) -> Option<usize> {
    let vmo = sys::vmo_create(len).ok()?;
    let r = sys::vm_map(vmo, 0, len, vm::READ | vm::WRITE, 0);
    // The mapping keeps the VMO alive.
    let _ = sys::handle_close(vmo);
    r.ok()
}

fn class_of(size: usize, align: usize) -> usize {
    let s = size.max(align).max(1 << MIN_SHIFT).next_power_of_two();
    s.trailing_zeros() as usize - MIN_SHIFT
}

impl State {
    fn refill(&mut self, class: usize) -> bool {
        let size = 1usize << (class + MIN_SHIFT);
        let align = size.min(PAGE);
        let batch = BATCH.max(size);
        let mut start = (self.bump + align - 1) & !(align - 1);
        if self.bump == 0 || start + batch > self.end {
            let Some(base) = map_anon(CHUNK) else {
                return false;
            };
            CHUNK_BYTES.fetch_add(CHUNK, Ordering::Relaxed);
            self.bump = base;
            self.end = base + CHUNK;
            start = base;
        }
        self.bump = start + batch;
        // Thread the batch onto the free list (lowest address first out).
        let mut off = batch;
        while off >= size {
            off -= size;
            let obj = start + off;
            // SAFETY: `obj` lies in freshly carved, mapped arena memory owned by the heap.
            unsafe { (obj as *mut usize).write(self.free[class]) };
            self.free[class] = obj;
        }
        true
    }
}

fn alloc_large(layout: Layout) -> *mut u8 {
    let size = layout.size().next_multiple_of(PAGE);
    let align = layout.align();
    if align <= PAGE {
        return match map_anon(size) {
            Some(a) => {
                LARGE_BYTES.fetch_add(size, Ordering::Relaxed);
                a as *mut u8
            }
            None => ptr::null_mut(),
        };
    }
    // Over-allocate, then trim the misaligned head and the tail.
    let Some(base) = map_anon(size + align) else {
        return ptr::null_mut();
    };
    let start = (base + align - 1) & !(align - 1);
    if start > base {
        let _ = sys::vm_unmap(base, start - base);
    }
    let tail = start + size;
    if base + size + align > tail {
        let _ = sys::vm_unmap(tail, base + size + align - tail);
    }
    LARGE_BYTES.fetch_add(size, Ordering::Relaxed);
    start as *mut u8
}

pub struct VibeAlloc;

// SAFETY: blocks handed out are disjoint (free lists and arena carving happen under the lock;
// large blocks are private mappings), sized and aligned per the layout; `dealloc` recomputes
// the same class or size.
unsafe impl GlobalAlloc for VibeAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout.size() > MAX_SMALL || layout.align() > PAGE {
            return alloc_large(layout);
        }
        let class = class_of(layout.size(), layout.align());
        HEAP.lock.lock();
        // SAFETY: lock held.
        let st = unsafe { &mut *HEAP.st.get() };
        let p = if st.free[class] != 0 || st.refill(class) {
            let obj = st.free[class];
            // SAFETY: `obj` is a free block of this class; its first word links the next one.
            st.free[class] = unsafe { *(obj as *const usize) };
            obj as *mut u8
        } else {
            ptr::null_mut()
        };
        // SAFETY: we hold the lock.
        unsafe { HEAP.lock.unlock() };
        p
    }

    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        if layout.size() > MAX_SMALL || layout.align() > PAGE {
            let size = layout.size().next_multiple_of(PAGE);
            LARGE_BYTES.fetch_sub(size, Ordering::Relaxed);
            let _ = sys::vm_unmap(p as usize, size);
            return;
        }
        let class = class_of(layout.size(), layout.align());
        HEAP.lock.lock();
        // SAFETY: lock held; `p` is a block of this class being returned.
        unsafe {
            let st = &mut *HEAP.st.get();
            (p as *mut usize).write(st.free[class]);
            st.free[class] = p as usize;
            HEAP.lock.unlock();
        }
    }

    unsafe fn realloc(&self, p: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let small = |s: usize| s <= MAX_SMALL && layout.align() <= PAGE;
        if small(layout.size())
            && small(new_size)
            && class_of(layout.size(), layout.align()) == class_of(new_size, layout.align())
        {
            return p;
        }
        // SAFETY: the layout is valid (same alignment, size checked by the caller contract).
        let new_layout = unsafe { Layout::from_size_align_unchecked(new_size, layout.align()) };
        // SAFETY: forwarding the GlobalAlloc contract.
        let n = unsafe { self.alloc(new_layout) };
        if !n.is_null() {
            // SAFETY: both blocks are valid for the smaller of the two sizes and disjoint.
            unsafe {
                ptr::copy_nonoverlapping(p, n, layout.size().min(new_size));
                self.dealloc(p, layout);
            }
        }
        n
    }
}

// Only on the real target: host builds (unit tests of dependent crates) keep the system allocator.
#[cfg(target_os = "none")]
#[global_allocator]
static GLOBAL: VibeAlloc = VibeAlloc;
