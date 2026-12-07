//! Preemptive, tickless SMP scheduler: per-CPU run queues, fair share by virtual runtime,
//! placement at wake-up and stealing by idle CPUs.
//!
//! # Policy
//! * **Fair share.** A CPU's queue ([`rq::RunQueue`]) is ordered by virtual runtime: CPU time
//!   used, in counter ticks, relative to the CPU's `min_vruntime`. The lowest runs next (but
//!   see woken threads under Preemption). A thread that slept gets at most [`SLEEPER_BONUS`]
//!   of credit, so a thread that blocks often (compositor, input, a shell) runs first after
//!   waking, yet threads that take turns sleeping cannot starve a CPU-bound one: the credit is
//!   bounded, the debt is kept.
//! * **Preemption.** The running thread is switched out when its [`TIME_SLICE`] ends while
//!   others wait, when it yields, or when a woken thread is due: more than [`WAKE_GRANULARITY`]
//!   behind it in virtual runtime, at the wake-up if it is already, else at a one-shot deadline
//!   armed for the moment it will be, if that comes before the slice ends (tickless: nothing
//!   else would look again until then). A CPU watches one woken thread at a time, its buddy:
//!   the earliest due that the wake-up path stored, else a woken thread at the front of its
//!   queue, so that once the buddy runs the next woken thread gets its deadline. A due buddy
//!   runs next even if a queued thread is lower (say a hog level with the queue's clock, where
//!   a new thread starts too, which would otherwise take a fresh slice and make it wait all of
//!   it), but only within [`WAKE_GRANULARITY`] of the lowest: further above, the lowest runs
//!   first. A buddy that is not due does not jump the queue: if the running thread blocks
//!   first, the lowest runs and the deadline is re-armed against it. Virtual runtimes are left
//!   as they are. A wake-up interrupts a busy CPU (an IPI if it is another one) only if the
//!   deadline it brings is at least [`WAKE_GRANULARITY`] before the event armed there, which
//!   otherwise picks it up. A short-burst thread woken by the running thread of its CPU runs
//!   next at once (hand-off: the waker is about to block). A CPU running a single thread arms
//!   no timer; an idle CPU sleeps in `wfi` with nothing armed.
//! * **Placement** ([`balance::select_cpu`], at wake-up and creation), cheapest first:
//!   woken from an IRQ that interrupted this CPU's idle thread -> run right here (no IPI);
//!   a short-burst thread woken by a thread that is alone on its CPU -> that CPU (the waker
//!   is about to block: request/reply pairs stay together, a cross-CPU round trip costs ~8x
//!   more under HVF); previous CPU if idle (warm cache); any idle CPU (reschedule IPI); else
//!   the least loaded queue. Lock-free: it reads each CPU's published `load`.
//! * **Balancing**, never periodic: a CPU entering its idle loop pulls a movable thread from
//!   the busiest queue ([`balance::steal`]); a CPU whose slice expires with movable threads
//!   still waiting pushes one to a CPU running at least two fewer ([`balance::push`]).
//!   Measured: 2N spinners on N CPUs get 50 % each; 4 on 4 get 99-100 % each.
//! * **Pinning.** Idle threads, [`spawn_on`] threads and user threads created with an explicit
//!   CPU never migrate; every other thread may.
//!
//! # Invariants
//! * `Thread::cpu` names the run queue that owns the thread. Its `state`, `vruntime` and `cpu`
//!   change only under that queue's lock; whoever locks it re-checks `cpu` afterwards (it may
//!   have moved while the locker waited). Runnable = queued there (or being switched out
//!   there); Running = `current` there; Blocked = in no queue, `cpu` is where it last ran.
//! * The run-queue lock is held across `cpu_switch_to` and released by the incoming thread
//!   ([`finish_switch`]). A thread seen Blocked or queued under that lock has completely saved
//!   its context and FP state, so it may be moved: block/wake and steal/switch races are
//!   impossible.
//! * **Lock order**: wait-queue / futex-bucket locks, then run queues in ascending CPU index
//!   (at most two at once: [`wake`] and [`balance::steal`]), then the timer queue, then
//!   heap/frames. Nothing that can switch threads runs while another CPU's run-queue lock is
//!   held (an IRQ-restore preemption point would deadlock that CPU). `push` runs inside
//!   `schedule_locked` and therefore only `try_lock`s the second queue (non-blocking, so no
//!   ordering is needed); sending an SGI takes no lock.
//! * **Per-CPU data**: `percpu::this()` is stable only while the caller cannot migrate: with
//!   IRQs masked (no preemption) or in a pinned thread. [`current`] reads `current` with IRQs
//!   masked; an unmasked read could be preempted between `TPIDR_EL1` and the load, resume on
//!   another CPU and return that CPU's thread. `percpu::id()` from a free thread is a hint.
//! * **FP/SIMD**: saved at every switch-out of a user thread, restored lazily. The restore is
//!   skipped only if this CPU's `fp_owner` is the thread *and* the thread last ran here
//!   (`Thread::fp_cpu`): a thread that ran elsewhere in between always reloads.
//! * **Timers** are per CPU and fire where they were armed. A `TimerAction::Wake` simply
//!   wakes the thread wherever it now lives; `TimerId` carries the arming CPU for `cancel`.
//! * **CPU time**: slices are closed and opened in `schedule_locked` before `current`
//!   changes; `run_start` is stored before `cpu_ticks` is published (`Thread::cpu_time_ns`).
//! * Before switching away from a thread the CPU executes `dsb ish`, so TLB and cache
//!   maintenance it issued has completed before it can resume on another CPU.

mod balance;
pub mod rq;
#[cfg(feature = "selftest")]
mod tests;
pub mod thread;

use alloc::boxed::Box;
use alloc::sync::Arc;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use core::time::Duration;

pub use thread::{JoinHandle, SpawnError, State, Thread, ThreadId};

use crate::arch::{context, cpu, fpu, mmu};
use crate::irq::{self, Ipi};
use crate::mm::kstack::KernelStack;
use crate::percpu::{self, PerCpu};
use crate::sync::{SpinLock, irq as irqctl};
use crate::time::{self, Instant, timer};
use rq::RunQueue;

/// Longest a thread runs while others wait on its CPU.
pub const TIME_SLICE: Duration = Duration::from_millis(10);
/// A woken thread preempts the running one only if it is this far behind in virtual runtime
/// (avoids switching back and forth between threads that hand work to each other).
pub const WAKE_GRANULARITY: Duration = Duration::from_millis(1);
/// Most virtual-runtime credit a thread keeps from sleeping.
pub const SLEEPER_BONUS: Duration = Duration::from_millis(3);
/// A thread that ran less than this between wake-ups counts as short-burst (wake-affine).
const AFFINE_BURST: Duration = Duration::from_micros(250);
/// How long idle CPUs leave a wake-affine thread alone (its waker should block by then).
const AFFINE_HOLD: Duration = Duration::from_micros(200);

/// The durations above in counter ticks, computed once (no 128-bit divisions on hot paths).
struct Tunables {
    slice: AtomicU64,
    gran: AtomicU64,
    bonus: AtomicU64,
    affine_burst: AtomicU64,
    affine_hold: AtomicU64,
}

static TUNE: Tunables = Tunables {
    slice: AtomicU64::new(0),
    gran: AtomicU64::new(0),
    bonus: AtomicU64::new(0),
    affine_burst: AtomicU64::new(0),
    affine_hold: AtomicU64::new(0),
};

fn ticks_of(d: Duration) -> u64 {
    time::ns_to_ticks(d.as_nanos() as u64)
}

#[inline]
fn tune(v: &AtomicU64) -> u64 {
    v.load(Ordering::Relaxed)
}

static STARTED: AtomicBool = AtomicBool::new(false);

/// Per-CPU scheduler state (lives in `PerCpu`).
pub struct CpuSched {
    rq: SpinLock<RunQueue>,
    /// Running thread; owns one strong reference (`Arc::into_raw`).
    current: AtomicPtr<Thread>,
    /// This CPU's idle thread; owns one strong reference.
    idle: AtomicPtr<Thread>,
    /// Blocked/exited thread switched out last; its reference is dropped by the next thread
    /// once we are off its stack.
    reap: AtomicPtr<Thread>,
    need_resched: AtomicBool,
    /// The woken thread this CPU watches (see Preemption): it runs at the next switch if
    /// `handoff`, else once the running thread is `WAKE_GRANULARITY` ahead of it (the timer is
    /// armed for that) and it is within `WAKE_GRANULARITY` of the lowest. A hint, under the
    /// run-queue lock: only used while found in the queue.
    buddy: AtomicPtr<Thread>,
    /// `buddy` is a hand-off; taken together with it.
    handoff: AtomicBool,
    /// Absolute counter value when the slice timer fires (the slice end, or earlier when the
    /// buddy is due to preempt); 0 = not armed.
    slice_end: AtomicU64,
    /// Counter value when the current thread's slice began.
    slice_start: AtomicU64,
    /// Virtual clock of this queue (never decreases); thread virtual runtimes are relative
    /// to it. Under the run-queue lock.
    min_vruntime: AtomicU64,
    /// Published for lock-free placement (written under the run-queue lock): runnable threads
    /// on this CPU including the running one (idle thread excluded), queued threads, and
    /// queued threads that may migrate.
    load: AtomicU32,
    queued: AtomicU32,
    movable: AtomicU32,
    /// Inside `irq::dispatch` (wake-ups from interrupt handlers place threads differently).
    in_irq: AtomicBool,
    switches: AtomicU64,
    /// Threads that arrived here from another CPU (wake-up placement or stealing).
    migrations: AtomicU64,
    /// Interrupt exceptions taken, and reschedule IPIs among them.
    irqs: AtomicU64,
    ipis: AtomicU64,
    /// Id of the user thread whose FP/SIMD state is live in this CPU's registers (0: none).
    fp_owner: AtomicU64,
}

impl CpuSched {
    pub const fn new() -> Self {
        Self {
            rq: SpinLock::new(RunQueue::new()),
            current: AtomicPtr::new(ptr::null_mut()),
            idle: AtomicPtr::new(ptr::null_mut()),
            reap: AtomicPtr::new(ptr::null_mut()),
            need_resched: AtomicBool::new(false),
            buddy: AtomicPtr::new(ptr::null_mut()),
            handoff: AtomicBool::new(false),
            slice_end: AtomicU64::new(0),
            slice_start: AtomicU64::new(0),
            min_vruntime: AtomicU64::new(0),
            load: AtomicU32::new(0),
            queued: AtomicU32::new(0),
            movable: AtomicU32::new(0),
            in_irq: AtomicBool::new(false),
            switches: AtomicU64::new(0),
            migrations: AtomicU64::new(0),
            irqs: AtomicU64::new(0),
            ipis: AtomicU64::new(0),
            fp_owner: AtomicU64::new(0),
        }
    }

    pub fn slice_end(&self) -> Option<u64> {
        match self.slice_end.load(Ordering::Relaxed) {
            0 => None,
            t => Some(t),
        }
    }

    pub fn context_switches(&self) -> u64 {
        self.switches.load(Ordering::Relaxed)
    }

    pub fn queued(&self) -> usize {
        self.queued.load(Ordering::Relaxed) as usize
    }

    fn running_idle(&self) -> bool {
        self.current.load(Ordering::Relaxed) == self.idle.load(Ordering::Relaxed)
    }

    /// Publishes the queue's counters. Under the run-queue lock.
    fn publish(&self, rq: &RunQueue) {
        let busy = !self.running_idle() as u32;
        self.queued.store(rq.len() as u32, Ordering::Relaxed);
        self.movable.store(rq.movable() as u32, Ordering::Relaxed);
        self.load.store(rq.len() as u32 + busy, Ordering::Relaxed);
    }

    /// Advances `min_vruntime` to the smallest virtual runtime here (the running thread's
    /// includes its slice so far) and returns it. Under the run-queue lock.
    fn update_min_vruntime(&self, rq: &RunQueue, now: u64) -> u64 {
        let mut m = rq.front().map_or(u64::MAX, |t| vruntime(t));
        if !self.running_idle() {
            // SAFETY: `current` holds a strong reference while we hold the run-queue lock.
            let cur = unsafe { &*self.current.load(Ordering::Relaxed) };
            m = m.min(live_vruntime(cur, now));
        }
        let old = self.min_vruntime.load(Ordering::Relaxed);
        if m != u64::MAX && m > old {
            self.min_vruntime.store(m, Ordering::Relaxed);
            m
        } else {
            old
        }
    }
}

impl Default for CpuSched {
    fn default() -> Self {
        Self::new()
    }
}

/// The front of `rq` if it was woken and has not run since (`burst` is reset at wake-up and
/// grows at every switch-out): the earliest due of the woken threads not stored as the buddy.
fn woken_front(rq: &RunQueue) -> Option<&Arc<Thread>> {
    rq.front().filter(|f| f.burst.load(Ordering::Relaxed) == 0)
}

fn vruntime(t: &Thread) -> u64 {
    t.vruntime.load(Ordering::Relaxed)
}

/// Virtual runtime of a running thread including the slice in progress.
fn live_vruntime(t: &Thread, now: u64) -> u64 {
    vruntime(t) + now.saturating_sub(t.run_start.load(Ordering::Relaxed))
}

/// Re-bases `t`'s virtual runtime from the queue it leaves (`from_min`, that queue's
/// up-to-date `min_vruntime`) onto `to`, keeping its lag but at most [`SLEEPER_BONUS`] of
/// credit and two slices of debt. Under `to`'s lock (and the lock of the queue `t` belongs to).
fn rebase_vruntime(t: &Thread, from_min: u64, to: &CpuSched, to_rq: &RunQueue, now: u64) {
    let base = to.update_min_vruntime(to_rq, now) as i64;
    let lag = (vruntime(t) as i64 - from_min as i64).clamp(
        -(tune(&TUNE.bonus) as i64),
        2 * tune(&TUNE.slice) as i64,
    );
    t.vruntime
        .store((base + lag).max(0) as u64, Ordering::Relaxed);
}

/// Turns the code running on this CPU into its idle thread. `stack` is the stack it runs on if
/// that is an allocated kernel stack (secondary CPUs), so it stays alive.
pub fn init_cpu(cpu: &PerCpu, stack: Option<KernelStack>) {
    let idle = Arc::into_raw(Thread::new_idle(cpu.id(), stack));
    // SAFETY: `idle` came from `Arc::into_raw`; the second count is the `current` reference.
    unsafe { Arc::increment_strong_count(idle) };
    cpu.sched.idle.store(idle as *mut _, Ordering::Release);
    cpu.sched.current.store(idle as *mut _, Ordering::Release);
}

/// Enables preemption points. Called once the boot CPU's scheduler is set up.
pub fn start() {
    TUNE.slice.store(ticks_of(TIME_SLICE), Ordering::Relaxed);
    TUNE.gran.store(ticks_of(WAKE_GRANULARITY), Ordering::Relaxed);
    TUNE.bonus.store(ticks_of(SLEEPER_BONUS), Ordering::Relaxed);
    TUNE.affine_burst
        .store(ticks_of(AFFINE_BURST), Ordering::Relaxed);
    TUNE.affine_hold
        .store(ticks_of(AFFINE_HOLD), Ordering::Relaxed);
    STARTED.store(true, Ordering::Release);
}

pub fn is_started() -> bool {
    STARTED.load(Ordering::Acquire)
}

fn current_ptr() -> *const Thread {
    // IRQs masked: preempted between reading TPIDR_EL1 and `current`, we could resume on
    // another CPU and read the thread running there. (Writing DAIF is slow under TCG, and
    // hot callers such as the kernel exit path already run masked.)
    let p = if cpu::irqs_enabled() {
        let daif = cpu::irq_save();
        let p = percpu::this().sched.current.load(Ordering::Acquire);
        cpu::daif_write(daif);
        p
    } else {
        percpu::this().sched.current.load(Ordering::Acquire)
    };
    assert!(!p.is_null(), "scheduler not initialised on this CPU");
    p
}

/// The running thread.
pub fn current() -> Arc<Thread> {
    let p = current_ptr();
    // SAFETY: `current` owns a strong reference that stays valid while this thread runs (only
    // the CPU running us changes it, during a switch away from us).
    unsafe {
        Arc::increment_strong_count(p);
        Arc::from_raw(p)
    }
}

pub fn current_id() -> ThreadId {
    // SAFETY: as in `current`.
    unsafe { (*current_ptr()).id() }
}

/// CPU a new thread is created on (its virtual runtime starts at that CPU's clock); the first
/// wake-up places it.
fn home_cpu() -> usize {
    let daif = cpu::irq_save();
    let id = percpu::id();
    cpu::daif_write(daif);
    id
}

fn prepare_new(t: &Thread) {
    let home = &percpu::get(t.cpu()).sched;
    // The live clock: the stored one lags on a CPU running one thread alone, and the first
    // wake-up would turn that lag into sleeper credit (up to `SLEEPER_BONUS`).
    let clock = home.update_min_vruntime(&home.rq.lock(), time::ticks());
    t.vruntime.store(clock, Ordering::Relaxed);
    // Unknown burst: never placed wake-affine before it has run once.
    t.burst.store(u64::MAX, Ordering::Relaxed);
}

/// Spawns a kernel thread named `name` running `f`; it may run on (and move to) any CPU.
pub fn spawn<F: FnOnce() + Send + 'static>(name: &str, f: F) -> Result<JoinHandle, SpawnError> {
    let t = Thread::new_kernel(name, home_cpu(), false, Box::new(f))?;
    prepare_new(&t);
    wake(&t);
    Ok(JoinHandle::new(t))
}

/// Spawns a kernel thread pinned to `cpu`.
pub fn spawn_on<F: FnOnce() + Send + 'static>(
    cpu: usize,
    name: &str,
    f: F,
) -> Result<JoinHandle, SpawnError> {
    if cpu >= percpu::MAX_CPUS || !percpu::get(cpu).is_online() {
        return Err(SpawnError::InvalidCpu);
    }
    let t = Thread::new_kernel(name, cpu, true, Box::new(f))?;
    prepare_new(&t);
    wake(&t);
    Ok(JoinHandle::new(t))
}

/// Creates a user thread (not started: call [`wake`] on it), pinned to `cpu` if that names an
/// online CPU, free to migrate otherwise. `f` runs in kernel mode on the new thread and is
/// expected to enter EL0 through `return_to_user`; the scheduler installs `ttbr0` whenever the
/// thread runs and switches its FP/SIMD state.
pub fn create_user<F: FnOnce() + Send + 'static>(
    cpu: Option<usize>,
    name: &str,
    user: Arc<crate::proc::UserThread>,
    ttbr0: u64,
    f: F,
) -> Result<Arc<Thread>, SpawnError> {
    let pin = cpu.filter(|&c| c < percpu::MAX_CPUS && percpu::get(c).is_online());
    let home = pin.unwrap_or_else(home_cpu);
    let t = Thread::new_user(name, home, pin.is_some(), Box::new(f), user, ttbr0)?;
    prepare_new(&t);
    Ok(t)
}

/// Makes sure `t` notices a state change soon: wakes it if blocked and interrupts it if it is
/// running (in user mode) on another CPU, so it passes through the kernel exit path. A thread
/// that migrates meanwhile goes through a switch, whose kernel exit path checks as well.
pub fn kick(t: &Arc<Thread>) {
    wake(t);
    let saved = cpu::irq_save();
    if t.state() == State::Running {
        let c = t.cpu();
        if c != percpu::id() {
            send_resched(c);
        }
    }
    irqctl::restore(saved);
}

fn send_resched(cpu: usize) {
    irq::send_ipi(cpu, Ipi::Reschedule);
}

/// Picks the next thread and switches to it. `yielding`: the running thread asked to go
/// behind every other runnable thread.
///
/// # Safety
/// IRQs masked, this CPU's run-queue lock held through a forgotten guard (released by
/// `finish_switch` in whichever thread runs next, or here if nothing changes).
unsafe fn schedule_locked(cpu: &'static PerCpu, yielding: bool) {
    let s = &cpu.sched;
    s.need_resched.store(false, Ordering::Relaxed);
    // SAFETY: we hold the run-queue lock.
    let rq = unsafe { s.rq.data_unchecked() };
    let prev_ptr = s.current.load(Ordering::Relaxed);
    let idle_ptr = s.idle.load(Ordering::Relaxed);
    // SAFETY: `current` holds a strong reference.
    let prev = unsafe { &*prev_ptr };
    let prev_idle = ptr::eq(prev_ptr, idle_ptr);
    let running = prev.state() == State::Running;
    let now = time::ticks();
    let slice = tune(&TUNE.slice);
    let mut expired = false;
    let gran = tune(&TUNE.gran);
    let stored = s.buddy.swap(ptr::null_mut(), Ordering::Relaxed);
    let handoff = s.handoff.swap(false, Ordering::Relaxed) && rq.get(stored).is_some();
    // The thread to watch: the buddy the wake-up path stored, else a woken thread at the front
    // (the earliest due of the others: due order is virtual-runtime order).
    let (buddy_ptr, buddy_v) = match rq.get(stored).or_else(|| woken_front(rq)) {
        Some(b) => (Arc::as_ptr(b), Some(vruntime(b))),
        None => (ptr::null(), None),
    };
    let front_v = rq.front().map(|f| vruntime(f));

    if running {
        let live = live_vruntime(prev, now);
        let switch = if rq.is_empty() {
            false
        } else if prev_idle {
            true
        } else {
            expired = now >= s.slice_start.load(Ordering::Relaxed) + slice;
            // The front is never above the buddy: this covers a buddy that is due too.
            let beaten = rq.front().is_some_and(|f| vruntime(f) + gran < live);
            yielding || expired || beaten || handoff
        };
        if !switch {
            // Keep running; arm the slice timer only if someone is waiting, and for the moment
            // the buddy is due if that comes first (`live` advances with the counter).
            let end = if rq.is_empty() {
                0
            } else {
                let end = s.slice_start.load(Ordering::Relaxed) + slice;
                match buddy_v {
                    Some(v) => {
                        s.buddy.store(buddy_ptr as *mut _, Ordering::Relaxed);
                        end.min(now + (v + gran + 1).saturating_sub(live))
                    }
                    None => end,
                }
            };
            s.slice_end.store(end, Ordering::Relaxed);
            timer::reprogram(cpu);
            // SAFETY: we own the lock (forgotten guard).
            unsafe { s.rq.force_unlock() };
            return;
        }
    }

    // The buddy goes ahead of the lowest queued thread as a hand-off, or when it is due against
    // the running thread and within `gran` of the lowest (further above, it would delay the
    // lowest by its whole run, and a chain of such wake-ups by a slice each). Otherwise (the
    // running thread blocked first, say) the lowest runs, and the buddy waits for its deadline
    // against that one.
    let pick_buddy = handoff
        || buddy_v.is_some_and(|v| {
            running
                && !prev_idle
                && v + gran < live_vruntime(prev, now)
                && front_v.is_none_or(|f| v <= f + gran)
        });

    // Close the outgoing slice. `run_start` first: see `Thread::cpu_time_ns`.
    let ran = now.saturating_sub(prev.run_start.load(Ordering::Relaxed));
    prev.run_start.store(now, Ordering::Release);
    prev.cpu_ticks.fetch_add(ran, Ordering::Release);
    if !prev_idle {
        prev.vruntime.fetch_add(ran, Ordering::Relaxed);
        let b = prev.burst.load(Ordering::Relaxed);
        prev.burst.store(b.saturating_add(ran), Ordering::Relaxed);
    }
    if running {
        if prev_idle {
            // SAFETY: drop `current`'s reference; `idle` keeps the thread alive.
            unsafe { Arc::decrement_strong_count(prev_ptr) };
        } else {
            prev.set_state(State::Runnable);
            if yielding && let Some(last) = rq.back() {
                let v = vruntime(prev).max(vruntime(last));
                prev.vruntime.store(v, Ordering::Relaxed);
            }
            // SAFETY: move `current`'s reference into the queue.
            rq.insert(unsafe { Arc::from_raw(prev_ptr) });
        }
    } else {
        // Blocked or exited: keep it alive until the switch is complete.
        s.reap.store(prev_ptr, Ordering::Relaxed);
    }

    let next = if pick_buddy {
        rq.take(buddy_ptr)
    } else {
        rq.pop_front()
    };
    let next_ptr = match next {
        Some(t) => Arc::into_raw(t) as *mut Thread,
        None => {
            // SAFETY: `idle` holds a strong reference; this one becomes `current`'s.
            unsafe { Arc::increment_strong_count(idle_ptr) };
            idle_ptr
        }
    };
    // SAFETY: we just took a strong reference for `current`.
    let next = unsafe { &*next_ptr };
    // Open the incoming slice before `current` changes: readers add the live slice of the
    // thread `current` points to (`Thread::cpu_time_ns`).
    next.run_start.store(now, Ordering::Release);
    next.set_state(State::Running);
    s.current.store(next_ptr, Ordering::Release);
    s.slice_start.store(now, Ordering::Relaxed);
    s.update_min_vruntime(rq, now);
    s.publish(rq);
    // Watch the buddy that did not run, else the next woken thread at the front, against the
    // incoming thread (its virtual runtime is its live one: its slice starts now).
    let mut end = if rq.is_empty() { 0 } else { now + slice };
    let watch = match rq.get(buddy_ptr) {
        Some(b) if !pick_buddy => Some(b),
        _ => woken_front(rq),
    };
    if let Some(b) = watch {
        s.buddy.store(Arc::as_ptr(b) as *mut _, Ordering::Relaxed);
        end = end.min(now + (vruntime(b) + gran + 1).saturating_sub(vruntime(next)));
    }
    s.slice_end.store(end, Ordering::Relaxed);
    timer::reprogram(cpu);
    if expired && rq.movable() > 0 {
        // Threads wait here: move one to a CPU running at least two fewer.
        balance::push(cpu, rq, prev_ptr, now);
    }

    let want = match next.ttbr0.load(Ordering::Relaxed) {
        0 => crate::mm::vm::kernel_only_ttbr0(),
        t => t,
    };
    if mmu::ttbr0() != want {
        mmu::set_ttbr0(want);
    }
    s.switches.fetch_add(1, Ordering::Relaxed);

    if !ptr::eq(next_ptr, prev_ptr) {
        // FP/SIMD: save the outgoing user thread; reload unless this CPU's registers still
        // hold the incoming thread's state (kernel threads never touch them).
        if let Some(fp) = &prev.fp {
            // SAFETY: only the CPU switching the thread touches its FP area, under the
            // run-queue lock that owns the thread; the box lives as long as the thread.
            unsafe { fpu::save(fp.get()) };
            s.fp_owner.store(prev.id(), Ordering::Relaxed);
        }
        if let Some(fp) = &next.fp {
            if s.fp_owner.load(Ordering::Relaxed) != next.id()
                || next.fp_cpu.load(Ordering::Relaxed) != cpu.id()
            {
                // SAFETY: as above, for the incoming thread.
                unsafe { fpu::restore(fp.get()) };
                s.fp_owner.store(next.id(), Ordering::Relaxed);
            }
            next.fp_cpu.store(cpu.id(), Ordering::Relaxed);
        }
        // The outgoing thread may resume on another CPU: complete the TLB/cache maintenance
        // it issued (`tlbi ... is` is only waited for by a `dsb` on the issuing CPU).
        if !prev.is_pinned() {
            cpu::dsb_ish();
        }
        // SAFETY: IRQs are masked, both contexts belong to live threads (prev is kept alive by
        // the queue, `reap` or `idle`), and the next thread releases the run-queue lock.
        unsafe { context::switch(prev.ctx.get(), next.ctx.get()) };
    }
    finish_switch();
}

/// Completes a switch on the incoming thread: releases the run-queue lock and drops the
/// reference of a thread that blocked or exited.
fn finish_switch() {
    let cpu = percpu::this();
    let reap = cpu.sched.reap.swap(ptr::null_mut(), Ordering::Relaxed);
    // SAFETY: the run-queue lock was taken (and its guard forgotten) by `schedule_locked`.
    unsafe { cpu.sched.rq.force_unlock() };
    if !reap.is_null() {
        // SAFETY: `reap` holds the reference `current` had; we are no longer on its stack.
        drop(unsafe { Arc::from_raw(reap) });
    }
}

/// Runs the scheduler on this CPU. IRQs must be masked.
fn schedule_irqs_off(yielding: bool) {
    let cpu = percpu::this();
    let g = cpu.sched.rq.lock_irqs_off();
    core::mem::forget(g);
    // SAFETY: IRQs are masked and we hold the run-queue lock through the forgotten guard.
    unsafe { schedule_locked(cpu, yielding) };
}

/// Entry of every new kernel thread (called by `thread_trampoline`).
#[unsafe(no_mangle)]
extern "C" fn thread_start(thread: *const Thread, _arg: usize) -> ! {
    finish_switch();
    preempt_point_irqs_off();
    cpu::irq_enable();
    // SAFETY: `thread` is the running thread (kept alive by `current`).
    let t = unsafe { &*thread };
    if let Some(f) = t.take_entry() {
        f();
    }
    if t.is_user() {
        // The entry closure prepared the user registers; it has returned, so nothing on this
        // stack needs dropping before we leave for EL0 for good.
        crate::proc::enter_user();
    }
    exit(0)
}

/// Gives up the CPU: every other runnable thread on this CPU runs first.
pub fn yield_now() {
    let saved = cpu::irq_save();
    schedule_irqs_off(true);
    irqctl::restore(saved);
}

/// Blocks the current thread until [`wake`] is called on it (returns immediately if a wakeup
/// is already pending). Callers re-check their wait condition: wakeups can be spurious.
pub fn block() {
    let saved = cpu::irq_save();
    let cpu = percpu::this();
    let g = cpu.sched.rq.lock_irqs_off();
    // SAFETY: `current` is valid while we run.
    let cur = unsafe { &*cpu.sched.current.load(Ordering::Relaxed) };
    if cur.wake_pending.swap(false, Ordering::AcqRel) {
        drop(g);
        irqctl::restore(saved);
        return;
    }
    assert!(!cur.is_idle(), "idle thread must not block");
    cur.set_state(State::Blocked);
    core::mem::forget(g);
    // SAFETY: IRQs masked, run-queue lock held through the forgotten guard.
    unsafe { schedule_locked(cpu, false) };
    irqctl::restore(saved);
}

/// Makes `t` runnable (or records a pending wakeup if it is not blocked), on the CPU the
/// placement policy picks. IRQ-safe.
pub fn wake(t: &Arc<Thread>) {
    let saved = cpu::irq_save();
    let ipi = wake_irqs_off(t, percpu::id());
    // After the run-queue locks are released (see the lock-order rules).
    if let Some(c) = ipi {
        send_resched(c);
    }
    irqctl::restore(saved);
}

/// [`wake`] with IRQs masked; returns the CPU to send a reschedule IPI to.
fn wake_irqs_off(t: &Arc<Thread>, me: usize) -> Option<usize> {
    // (target CPU, wake-affine), decided for the `cpu` the thread had when we looked.
    let mut choice: Option<(usize, bool)> = None;
    let mut short_burst = false;
    loop {
        let src = t.cpu();
        // Only a blocked thread needs a placement; the state is re-checked under the lock.
        if choice.is_none() && t.state() == State::Blocked {
            choice = Some(balance::select_cpu(t, me));
            // (A new thread's burst is `u64::MAX`.)
            short_burst = t.burst.load(Ordering::Relaxed) < tune(&TUNE.affine_burst);
        }
        let (dst, affine) = choice.unwrap_or((src, false));
        let (mut gs, mut gd) = balance::lock_pair(src, dst);
        if t.cpu() != src {
            // Moved while we waited for the lock: start over.
            choice = None;
            continue;
        }
        match t.state() {
            State::Blocked if choice.is_none() => {
                // It blocked after our lock-free look: place it properly.
                drop((gs, gd));
                continue;
            }
            State::Blocked => {}
            State::Exited => return None,
            State::Running | State::Runnable => {
                t.wake_pending.store(true, Ordering::Release);
                return None;
            }
        }
        let now = time::ticks();
        let from = percpu::get(src);
        let to = percpu::get(dst);
        // Live: a CPU running one thread alone never reschedules, so its stored clock lags.
        let from_min = from.sched.update_min_vruntime(&gs, now);
        let rq: &mut RunQueue = match gd.as_mut() {
            Some(g) => g,
            None => &mut gs,
        };
        rebase_vruntime(t, from_min, &to.sched, rq, now);
        if dst != src {
            t.cpu.store(dst, Ordering::Release);
            to.sched.migrations.fetch_add(1, Ordering::Relaxed);
        }
        t.burst.store(0, Ordering::Relaxed);
        let hold = if affine {
            now + tune(&TUNE.affine_hold)
        } else {
            0
        };
        t.affine_until.store(hold, Ordering::Relaxed);
        t.set_state(State::Runnable);
        rq.insert(t.clone());
        let s = &to.sched;
        s.publish(rq);
        // `t` becomes the target's buddy (unless a hand-off or a buddy due no earlier is
        // there): it runs once the running thread is `gran` ahead of it, now or at a deadline
        // the target's scheduler arms. Interrupt the target if it idles, for a hand-off (a
        // short-burst thread woken by the running thread here, not far ahead of it), if no
        // timer is armed there (it was running alone), or if that deadline comes at least
        // `gran` before the target's armed event: an interruption (an IPI if remote) that
        // would save less waits for that event, which picks `t` up.
        let need = s.running_idle() || {
            // SAFETY: `current` holds a strong reference while we hold the target's lock.
            let cur = unsafe { &*s.current.load(Ordering::Relaxed) };
            let (v, cur_v) = (vruntime(t), live_vruntime(cur, now));
            let gran = tune(&TUNE.gran);
            let handoff =
                short_burst && dst == me && !s.in_irq.load(Ordering::Relaxed) && v <= cur_v + gran;
            let old = rq.get(s.buddy.load(Ordering::Relaxed));
            let keep = !handoff
                && old.is_some_and(|b| s.handoff.load(Ordering::Relaxed) || vruntime(b) <= v);
            if !keep {
                s.buddy.store(Arc::as_ptr(t) as *mut _, Ordering::Relaxed);
                s.handoff.store(handoff, Ordering::Relaxed);
            }
            let end = s.slice_end.load(Ordering::Relaxed);
            let due = now + (v + gran + 1).saturating_sub(cur_v);
            handoff || end == 0 || due + gran < end
        };
        drop((gs, gd));
        if need {
            s.need_resched.store(true, Ordering::Release);
            if dst != me {
                return Some(dst);
            }
        }
        return None;
    }
}

/// Sleeps for at least `d`.
pub fn sleep(d: Duration) {
    sleep_until(Instant::now() + d);
}

pub fn sleep_until(deadline: Instant) {
    if Instant::now() >= deadline {
        return;
    }
    let id = timer::add_wake(deadline, current());
    while Instant::now() < deadline {
        block();
    }
    timer::cancel(id);
}

/// Terminates the current thread with `code` (reported to `JoinHandle::join`).
pub fn exit(code: i64) -> ! {
    let cur = current_ptr();
    // SAFETY: valid while we run.
    unsafe { (*cur).mark_exited(code) };
    cpu::irq_disable();
    let cpu = percpu::this();
    let g = cpu.sched.rq.lock_irqs_off();
    // SAFETY: as above.
    unsafe { (*cur).set_state(State::Exited) };
    core::mem::forget(g);
    // SAFETY: IRQs masked, run-queue lock held through the forgotten guard.
    unsafe { schedule_locked(cpu, false) };
    unreachable!("exited thread was scheduled again");
}

/// Preemption point used when IRQs are about to be re-enabled.
#[inline]
pub fn preempt_point_irqs_off() {
    if STARTED.load(Ordering::Relaxed) && percpu::this().sched.need_resched.load(Ordering::Relaxed)
    {
        schedule_irqs_off(false);
    }
}

/// Preemption point at the end of an IRQ (IRQs masked).
pub fn preempt_from_irq() {
    preempt_point_irqs_off();
}

/// Called by `irq::dispatch` around interrupt handlers (IRQs masked).
pub fn irq_enter() {
    let s = &percpu::this().sched;
    s.irqs.fetch_add(1, Ordering::Relaxed);
    s.in_irq.store(true, Ordering::Relaxed);
}

pub fn irq_exit() {
    percpu::this().sched.in_irq.store(false, Ordering::Relaxed);
}

/// Reschedule IPI handler.
pub fn ipi_reschedule() {
    let s = &percpu::this().sched;
    s.ipis.fetch_add(1, Ordering::Relaxed);
    s.need_resched.store(true, Ordering::Release);
}

/// Called by the timer interrupt: flags the end of the time slice, or the moment the buddy is
/// due to preempt (`slice_end` holds the earlier).
pub fn slice_check(now: u64) {
    let s = &percpu::this().sched;
    let end = s.slice_end.load(Ordering::Relaxed);
    if end != 0 && now >= end {
        s.slice_end.store(0, Ordering::Relaxed);
        s.need_resched.store(true, Ordering::Relaxed);
    }
}

/// The idle loop: run whatever is runnable, else try once to steal work from a busier CPU,
/// else sleep in `wfi` until an interrupt (one steal attempt per wake-up: never spins).
pub fn idle_loop() -> ! {
    let mut may_steal = true;
    loop {
        cpu::irq_disable();
        let cpu = percpu::this();
        let work = cpu.sched.need_resched.load(Ordering::Relaxed)
            || !cpu.sched.rq.lock_irqs_off().is_empty();
        if work {
            schedule_irqs_off(false);
            may_steal = true;
        } else if may_steal {
            may_steal = false;
            balance::steal(cpu);
        } else {
            // A pending interrupt ends WFI even with IRQs masked; it is taken right below.
            cpu::wfi();
            crate::irq::record_wfi_wakeup();
            may_steal = true;
        }
        cpu::irq_enable();
    }
}

#[derive(Clone, Copy, Debug)]
pub struct CpuStats {
    pub switches: u64,
    pub queued: usize,
    /// Runnable threads including the running one (idle thread excluded).
    pub load: u32,
    /// Time this CPU's idle thread has run.
    pub idle_ns: u64,
    /// Threads that moved to this CPU.
    pub migrations: u64,
    /// Interrupt exceptions taken / reschedule IPIs received.
    pub irqs: u64,
    pub ipis: u64,
}

pub fn cpu_stats(cpu: usize) -> CpuStats {
    let s = &percpu::get(cpu).sched;
    let idle = s.idle.load(Ordering::Acquire);
    let idle_ns = if idle.is_null() {
        0
    } else {
        // SAFETY: `idle` holds a strong reference for the lifetime of the CPU.
        unsafe { &*idle }.cpu_time_ns()
    };
    CpuStats {
        switches: s.context_switches(),
        queued: s.queued(),
        load: s.load.load(Ordering::Relaxed),
        idle_ns,
        migrations: s.migrations.load(Ordering::Relaxed),
        irqs: s.irqs.load(Ordering::Relaxed),
        ipis: s.ipis.load(Ordering::Relaxed),
    }
}
