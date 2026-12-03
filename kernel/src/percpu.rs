//! Per-CPU data, reached through `TPIDR_EL1`.
//!
//! Threads migrate between CPUs (see `sched`), so `this()` / `id()` name the CPU the caller
//! runs on only while it cannot be preempted and moved: with IRQs masked (IRQ handlers, the
//! scheduler, spinlock sections) or in a pinned thread (idle threads, `sched::spawn_on`).
//! Elsewhere the result is a hint (fine for log prefixes, wrong for touching per-CPU state).

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use crate::arch::cpu;
use crate::mm::heap::CpuCache as HeapCache;
use crate::sched::CpuSched;
use crate::time::timer::CpuTimers;

pub const MAX_CPUS: usize = 8;
/// The largest cache line (Apple's cores: 128 bytes; Cortex-A cores: 64).
pub const CACHE_LINE: usize = 128;
const OVERFLOW_STACK_SIZE: usize = 16 * 1024;

/// One CPU's block. Aligned and padded to [`CACHE_LINE`] bytes, so no line holds two CPUs'
/// data, nor this block and whatever static the linker puts after [`CPUS`]: each CPU writes
/// its block constantly (heap caches, run queue), and the kernel's atomics are exclusive
/// load/store pairs (no LSE), whose reservation another CPU's write to the same line breaks.
/// With 728-byte blocks, CPU 7's heap counters shared a line with the console lock's ticket
/// words: taking that free lock took up to 2.3 ms on CPU 0 (IRQs masked) while CPU 7 used
/// the heap, and both sides ran at half speed.
#[repr(C, align(128))]
pub struct PerCpu {
    /// Must stay the first field: read by the exception entry assembly on stack overflow.
    overflow_stack_top: AtomicUsize,
    id: AtomicUsize,
    mpidr: AtomicU64,
    online: AtomicBool,
    pub sched: CpuSched,
    pub timers: CpuTimers,
    /// This CPU's kernel heap caches (touched only by this CPU, with IRQs masked).
    pub heap: HeapCache,
}

#[repr(C, align(16))]
struct OverflowStack(UnsafeCell<[u8; OVERFLOW_STACK_SIZE]>);

// SAFETY: each overflow stack is only used as a stack by its own CPU.
unsafe impl Sync for OverflowStack {}

static OVERFLOW_STACKS: [OverflowStack; MAX_CPUS] =
    [const { OverflowStack(UnsafeCell::new([0; OVERFLOW_STACK_SIZE])) }; MAX_CPUS];

/// All per-CPU blocks. `CPUS[0]` is installed in TPIDR_EL1 by the boot assembly.
pub static CPUS: [PerCpu; MAX_CPUS] = [const { PerCpu::new() }; MAX_CPUS];
// A type's size is a multiple of its alignment: blocks end on a line boundary too.
const _: () = assert!(core::mem::align_of::<PerCpu>() == CACHE_LINE);

static ONLINE: AtomicUsize = AtomicUsize::new(0);

impl PerCpu {
    const fn new() -> Self {
        Self {
            overflow_stack_top: AtomicUsize::new(0),
            id: AtomicUsize::new(0),
            mpidr: AtomicU64::new(0),
            online: AtomicBool::new(false),
            sched: CpuSched::new(),
            timers: CpuTimers::new(),
            heap: HeapCache::new(),
        }
    }

    #[inline]
    pub fn id(&self) -> usize {
        self.id.load(Ordering::Relaxed)
    }

    pub fn mpidr(&self) -> u64 {
        self.mpidr.load(Ordering::Relaxed)
    }

    pub fn is_online(&self) -> bool {
        self.online.load(Ordering::Acquire)
    }
}

/// This CPU's block.
#[inline(always)]
pub fn this() -> &'static PerCpu {
    // SAFETY: TPIDR_EL1 always holds a pointer into `CPUS` (set by the boot/secondary entry
    // assembly before any Rust code runs) and `CPUS` is 'static.
    unsafe { &*(cpu::tpidr_el1() as *const PerCpu) }
}

#[inline(always)]
pub fn id() -> usize {
    this().id()
}

pub fn get(cpu: usize) -> &'static PerCpu {
    &CPUS[cpu]
}

/// Number of CPUs that completed bring-up.
pub fn online_count() -> usize {
    ONLINE.load(Ordering::Acquire)
}

pub fn online_cpus() -> impl Iterator<Item = &'static PerCpu> {
    CPUS.iter().filter(|c| c.is_online())
}

/// Fills in the identity of CPU slot `index`; runs on that CPU before it takes exceptions
/// that could overflow. Returns the block (not yet marked online).
pub fn init_slot(index: usize, mpidr: u64) -> &'static PerCpu {
    let c = &CPUS[index];
    c.id.store(index, Ordering::Relaxed);
    c.mpidr.store(cpu::mpidr_affinity(mpidr), Ordering::Relaxed);
    let top = OVERFLOW_STACKS[index].0.get() as usize + OVERFLOW_STACK_SIZE;
    c.overflow_stack_top.store(top, Ordering::Relaxed);
    c
}

pub fn mark_online(c: &PerCpu) {
    c.online.store(true, Ordering::Release);
    ONLINE.fetch_add(1, Ordering::AcqRel);
}
