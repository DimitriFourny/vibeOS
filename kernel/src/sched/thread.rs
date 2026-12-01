//! Thread objects, spawning and joining.

use alloc::boxed::Box;
use alloc::sync::Arc;
use core::cell::UnsafeCell;
use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;

use crate::arch::context::Context;
use crate::arch::exceptions::TRAP_FRAME_SIZE;
use crate::arch::fpu::FpState;
use crate::mm::kstack::KernelStack;
use crate::sync::WaitQueue;

pub type ThreadId = u64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum State {
    /// In the run queue of `Thread::cpu` (or being switched out by that CPU).
    Runnable = 0,
    /// Current on `Thread::cpu`.
    Running = 1,
    /// Off every run queue until woken.
    Blocked = 2,
    /// Finished; waiting for the last reference to go away.
    Exited = 3,
}

type Entry = Box<dyn FnOnce() + Send + 'static>;

/// A kernel thread. User threads (added by the process layer) are kernel threads that return
/// to EL0 through a `TrapFrame` at the top of their kernel stack.
pub struct Thread {
    id: ThreadId,
    name: [u8; 24],
    name_len: u8,
    pub(super) ctx: UnsafeCell<Context>,
    /// Changed only under the run-queue lock of `cpu`.
    state: AtomicU8,
    /// A wakeup arrived while the thread was not blocked; the next `block()` returns at once.
    pub(super) wake_pending: AtomicBool,
    /// CPU whose run queue owns the thread: where it runs, is queued, or last ran (blocked).
    /// Changed only while holding that CPU's run-queue lock (see the `sched` module docs).
    pub(super) cpu: AtomicUsize,
    /// Never migrates (idle threads, `spawn_on`, user threads created with an explicit CPU).
    pinned: bool,
    stack: Option<KernelStack>,
    pub(super) entry: UnsafeCell<Option<Entry>>,
    exited: AtomicBool,
    exit_code: AtomicI64,
    joiners: WaitQueue,
    /// TTBR0_EL1 value installed whenever this thread runs; 0 = kernel-only (empty) table.
    /// The process layer sets it to `AddressSpace::ttbr0()` for user threads.
    pub ttbr0: AtomicU64,
    pub(super) idle: bool,
    /// Process-layer state of a user thread (None for kernel threads).
    user: Option<Arc<crate::proc::UserThread>>,
    /// FP/SIMD registers of a user thread while it is switched out. Only touched by the
    /// scheduler of the owning CPU (under its run-queue lock).
    pub(super) fp: Option<Box<UnsafeCell<FpState>>>,
    /// CPU time consumed, in counter ticks (updated at every switch away from the thread).
    pub(super) cpu_ticks: AtomicU64,
    /// Counter value when the thread last started running.
    pub(super) run_start: AtomicU64,
    /// Largest CPU time (ticks) `cpu_time_ns` has reported.
    cpu_seen: AtomicU64,
    /// Virtual runtime (counter ticks), relative to the `min_vruntime` of `cpu`. Under the
    /// run-queue lock of `cpu`.
    pub(super) vruntime: AtomicU64,
    /// CPU time used since the thread last woke up (ticks): short bursts mark threads that
    /// hand work back and forth, which the placement keeps next to their waker.
    pub(super) burst: AtomicU64,
    /// Counter value until which idle CPUs leave this thread where the waker put it.
    pub(super) affine_until: AtomicU64,
    /// CPU this thread last ran on: its FP/SIMD registers can only still be live there.
    pub(super) fp_cpu: AtomicUsize,
}

// SAFETY: `ctx` and `fp` are only touched by the CPU switching the thread in or out, under the
// run-queue lock of `cpu` (the lock is held across the switch, so a migrating thread's context
// is complete before another CPU can take it); `entry` only by the thread itself; all other
// fields are atomics or immutable.
unsafe impl Sync for Thread {}
// SAFETY: as above.
unsafe impl Send for Thread {}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpawnError {
    NoMemory,
    InvalidCpu,
}

impl Thread {
    fn new_raw(
        name: &str,
        cpu: usize,
        pinned: bool,
        stack: Option<KernelStack>,
        entry: Option<Entry>,
        idle: bool,
        user: Option<Arc<crate::proc::UserThread>>,
    ) -> Self {
        let fp = user
            .as_ref()
            .map(|_| Box::new(UnsafeCell::new(FpState::new())));
        let mut buf = [0u8; 24];
        let n = name.len().min(buf.len());
        buf[..n].copy_from_slice(&name.as_bytes()[..n]);
        Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            name: buf,
            name_len: n as u8,
            ctx: UnsafeCell::new(Context::default()),
            state: AtomicU8::new(if idle {
                State::Running as u8
            } else {
                State::Blocked as u8
            }),
            wake_pending: AtomicBool::new(false),
            cpu: AtomicUsize::new(cpu),
            pinned,
            stack,
            entry: UnsafeCell::new(entry),
            exited: AtomicBool::new(false),
            exit_code: AtomicI64::new(0),
            joiners: WaitQueue::new(),
            ttbr0: AtomicU64::new(0),
            idle,
            user,
            fp,
            cpu_ticks: AtomicU64::new(0),
            run_start: AtomicU64::new(crate::time::ticks()),
            cpu_seen: AtomicU64::new(0),
            vruntime: AtomicU64::new(0),
            burst: AtomicU64::new(0),
            affine_until: AtomicU64::new(0),
            fp_cpu: AtomicUsize::new(usize::MAX),
        }
    }

    /// Idle thread for `cpu`, representing the context that is running right now.
    pub(super) fn new_idle(cpu: usize, stack: Option<KernelStack>) -> Arc<Self> {
        let mut name = *b"idle/0";
        name[5] = b'0' + (cpu % 10) as u8;
        Arc::new(Self::new_raw(
            core::str::from_utf8(&name).unwrap_or("idle"),
            cpu,
            true,
            stack,
            None,
            true,
            None,
        ))
    }

    /// A new, not yet runnable thread (state Blocked; `sched::wake` starts it).
    pub(super) fn new_kernel(
        name: &str,
        cpu: usize,
        pinned: bool,
        entry: Entry,
    ) -> Result<Arc<Self>, SpawnError> {
        let stack = KernelStack::new().ok_or(SpawnError::NoMemory)?;
        let top = stack.top();
        let t = Arc::new(Self::new_raw(
            name,
            cpu,
            pinned,
            Some(stack),
            Some(entry),
            false,
            None,
        ));
        let ctx = Context::new_thread(top, Arc::as_ptr(&t) as usize, 0);
        // SAFETY: the thread is not visible to anyone else yet.
        unsafe { *t.ctx.get() = ctx };
        Ok(t)
    }

    /// A new user thread (state Blocked). Its kernel code starts below a reserved
    /// `TrapFrame` slot at the top of the kernel stack, where its user registers live.
    pub(super) fn new_user(
        name: &str,
        cpu: usize,
        pinned: bool,
        entry: Entry,
        user: Arc<crate::proc::UserThread>,
        ttbr0: u64,
    ) -> Result<Arc<Self>, SpawnError> {
        let stack = KernelStack::new().ok_or(SpawnError::NoMemory)?;
        let top = stack.top() - TRAP_FRAME_SIZE;
        let t = Arc::new(Self::new_raw(
            name,
            cpu,
            pinned,
            Some(stack),
            Some(entry),
            false,
            Some(user),
        ));
        t.ttbr0.store(ttbr0, Ordering::Relaxed);
        let ctx = Context::new_thread(top, Arc::as_ptr(&t) as usize, 0);
        // SAFETY: the thread is not visible to anyone else yet.
        unsafe { *t.ctx.get() = ctx };
        Ok(t)
    }

    /// Process-layer state if this is a user thread.
    pub fn user(&self) -> Option<&Arc<crate::proc::UserThread>> {
        self.user.as_ref()
    }

    pub fn is_user(&self) -> bool {
        self.user.is_some()
    }

    /// CPU time consumed so far, including the slice in progress: a thread alone on its CPU
    /// is never switched out, and the idle thread keeps `State::Running` while switched out,
    /// so "on the CPU now" is told by the CPU's `current`, not by the state.
    ///
    /// Lock-free: the switch code stores `run_start` before publishing the new `cpu_ticks`
    /// (Release), so a reader that sees `cpu_ticks` unchanged across its reads (and the thread
    /// on the same CPU) has a consistent pair and never counts a slice twice.
    pub fn cpu_time_ns(&self) -> u64 {
        loop {
            let ticks = self.cpu_ticks.load(Ordering::Acquire);
            let cpu = self.cpu.load(Ordering::Acquire);
            let current = crate::percpu::get(cpu).sched.current.load(Ordering::Acquire);
            let live = if core::ptr::eq(current, self) {
                crate::time::ticks().saturating_sub(self.run_start.load(Ordering::Acquire))
            } else {
                0
            };
            if self.cpu_ticks.load(Ordering::Acquire) == ticks
                && self.cpu.load(Ordering::Relaxed) == cpu
            {
                // A switch-out closes the slice at the switching CPU's `now`, which can be a
                // few ticks before the `now` a concurrent reader extrapolated with: report
                // the maximum so readers never see the time go backwards.
                let t = ticks + live;
                let seen = self.cpu_seen.fetch_max(t, Ordering::Relaxed).max(t);
                return crate::time::ticks_to_ns(seen);
            }
        }
    }

    pub fn id(&self) -> ThreadId {
        self.id
    }

    pub fn name(&self) -> &str {
        core::str::from_utf8(&self.name[..self.name_len as usize]).unwrap_or("?")
    }

    /// CPU the thread runs on, is queued on, or last ran on. Only stable for the running
    /// thread itself with IRQs masked, or for pinned threads; otherwise a snapshot.
    pub fn cpu(&self) -> usize {
        self.cpu.load(Ordering::Acquire)
    }

    pub fn is_pinned(&self) -> bool {
        self.pinned
    }

    pub fn state(&self) -> State {
        match self.state.load(Ordering::Acquire) {
            0 => State::Runnable,
            1 => State::Running,
            2 => State::Blocked,
            _ => State::Exited,
        }
    }

    pub(super) fn set_state(&self, s: State) {
        self.state.store(s as u8, Ordering::Release);
    }

    pub fn is_idle(&self) -> bool {
        self.idle
    }

    /// Top of the kernel stack (where a user thread's `TrapFrame` lives). None for CPU 0's
    /// idle thread, which runs on the boot stack.
    pub fn kernel_stack_top(&self) -> Option<usize> {
        self.stack.as_ref().map(|s| s.top())
    }

    pub fn has_exited(&self) -> bool {
        self.exited.load(Ordering::Acquire)
    }

    pub fn exit_code(&self) -> Option<i64> {
        self.has_exited()
            .then(|| self.exit_code.load(Ordering::Relaxed))
    }

    pub(super) fn mark_exited(&self, code: i64) {
        self.exit_code.store(code, Ordering::Relaxed);
        self.exited.store(true, Ordering::Release);
        self.joiners.wake_all();
    }

    pub(super) fn take_entry(&self) -> Option<Entry> {
        // SAFETY: only the thread itself calls this, once, when it starts.
        unsafe { (*self.entry.get()).take() }
    }
}

impl fmt::Debug for Thread {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Thread({} '{}' cpu{} {:?})",
            self.id,
            self.name(),
            self.cpu(),
            self.state()
        )
    }
}

/// Owned permission to wait for a thread's exit code. Dropping it detaches the thread.
pub struct JoinHandle {
    thread: Arc<Thread>,
}

impl JoinHandle {
    pub(super) fn new(thread: Arc<Thread>) -> Self {
        Self { thread }
    }

    pub fn thread(&self) -> &Arc<Thread> {
        &self.thread
    }

    pub fn id(&self) -> ThreadId {
        self.thread.id
    }

    /// Blocks until the thread exits; returns its exit code.
    pub fn join(self) -> i64 {
        let t = &self.thread;
        t.joiners.wait_until(|| t.has_exited());
        t.exit_code.load(Ordering::Relaxed)
    }

    /// Like [`join`](Self::join) but gives up after `timeout`.
    pub fn join_timeout(&self, timeout: Duration) -> Option<i64> {
        let t = &self.thread;
        t.joiners
            .wait_timeout(|| t.has_exited(), timeout)
            .then(|| t.exit_code.load(Ordering::Relaxed))
    }
}
