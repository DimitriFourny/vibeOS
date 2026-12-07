//! One-shot timers, kept per CPU in a deadline-ordered map. Timer callbacks run in IRQ context
//! on the CPU that armed them, even if the arming thread has migrated since: a `Wake` action
//! just wakes the thread wherever it lives now, and `TimerId` names the CPU for `cancel`.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use crate::arch::timer as hw;
use crate::dtb::Fdt;
use crate::percpu::{self, PerCpu};
use crate::sched::{self, Thread};
use crate::sync::{IrqGuard, SpinLock};
use crate::time::{Instant, ticks};

pub enum TimerAction {
    /// Wake a thread (sleep / wait timeouts).
    Wake(Arc<Thread>),
    /// Call `f(arg)` in IRQ context. Must be short and must not block.
    Call(fn(usize), usize),
}

pub struct CpuTimers {
    queue: SpinLock<BTreeMap<(u64, u64), TimerAction>>,
    seq: AtomicU64,
}

impl CpuTimers {
    pub const fn new() -> Self {
        Self {
            queue: SpinLock::new(BTreeMap::new()),
            seq: AtomicU64::new(0),
        }
    }
}

impl Default for CpuTimers {
    fn default() -> Self {
        Self::new()
    }
}

/// Handle for [`cancel`].
#[derive(Clone, Copy, Debug)]
pub struct TimerId {
    cpu: usize,
    key: (u64, u64),
}

static TIMER_IRQ: AtomicU32 = AtomicU32::new(0);

/// Arms `action` for `deadline` on the current CPU.
pub fn add(deadline: Instant, action: TimerAction) -> TimerId {
    let _irq = IrqGuard::new();
    let cpu = percpu::this();
    let key = (
        deadline.to_ticks(),
        cpu.timers.seq.fetch_add(1, Ordering::Relaxed),
    );
    cpu.timers.queue.lock().insert(key, action);
    reprogram(cpu);
    TimerId { cpu: cpu.id(), key }
}

/// Arms a wakeup of `thread` at `deadline`.
pub fn add_wake(deadline: Instant, thread: Arc<Thread>) -> TimerId {
    add(deadline, TimerAction::Wake(thread))
}

/// Cancels a pending timer. Returns false if it already fired (or was cancelled).
pub fn cancel(id: TimerId) -> bool {
    // A stale hardware deadline only causes one harmless extra interrupt.
    let action = percpu::get(id.cpu).timers.queue.lock().remove(&id.key);
    // Dropped outside the lock: it may hold the last reference to a thread.
    action.is_some()
}

/// Cancels a pending [`TimerAction::Call`] timer and returns its argument, so the caller can
/// release whatever it points to. `None` if the timer already fired (or was not a `Call`).
pub fn cancel_take(id: TimerId) -> Option<usize> {
    let action = percpu::get(id.cpu).timers.queue.lock().remove(&id.key);
    match action {
        Some(TimerAction::Call(_, arg)) => Some(arg),
        _ => None,
    }
}

/// Programs this CPU's hardware timer for the earliest of: next timer, time-slice end.
/// Must run on `cpu` with IRQs masked.
pub fn reprogram(cpu: &PerCpu) {
    let next = cpu.timers.queue.lock().first_key_value().map(|(k, _)| k.0);
    let slice = cpu.sched.slice_end();
    let deadline = match (next, slice) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    match deadline {
        Some(t) => hw::set_deadline(t),
        None => hw::disarm(),
    }
}

fn timer_irq(_intid: u32, _ctx: usize) {
    let cpu = percpu::this();
    let now = ticks();
    loop {
        let action = {
            let mut q = cpu.timers.queue.lock_irqs_off();
            match q.first_key_value() {
                Some((k, _)) if k.0 <= now => q.pop_first().map(|(_, a)| a),
                _ => None,
            }
        };
        match action {
            Some(TimerAction::Wake(t)) => sched::wake(&t),
            Some(TimerAction::Call(f, arg)) => f(arg),
            None => break,
        }
    }
    sched::slice_check(now);
    reprogram(cpu);
}

/// Finds the EL1 virtual timer interrupt and installs the handler (once, on the boot CPU).
pub fn init(fdt: &Fdt) {
    if crate::arch::gic::is_apple_aic() {
        // On Apple Silicon (AIC), the ARM generic timer is routed directly to the CPU FIQ line.
        // Record counters under PPI 27 so Apple AIC exposes the same `"timer"` row as GIC.
        crate::irq::set_timer_irq(27);
        hw::disarm();
        init_cpu();
        return;
    }
    let node = fdt
        .find_compatible("arm,armv8-timer")
        .next()
        .expect("no arm,armv8-timer node in device tree");
    // interrupts: secure phys, non-secure phys, virtual, hypervisor.
    let spec = node
        .interrupts()
        .nth(2)
        .expect("timer node without virtual timer interrupt");
    TIMER_IRQ.store(spec.intid, Ordering::Relaxed);
    hw::disarm();
    crate::irq::register(spec.intid, timer_irq, 0).expect("timer IRQ already taken");
    crate::irq::set_timer_irq(spec.intid);
    crate::irq::set_trigger(spec.intid, spec.trigger);
    init_cpu();
}

/// Enables the (banked) timer interrupt on the calling CPU.
pub fn init_cpu() {
    hw::deny_el0_access();
    hw::disarm();
    if !crate::arch::gic::is_apple_aic() {
        crate::irq::enable(TIMER_IRQ.load(Ordering::Relaxed));
    }
}

/// Handles a timer FIQ on Apple AIC platforms.
pub fn handle_fiq() {
    if hw::is_pending() {
        crate::irq::record_fiq_timer();
        timer_irq(0, 0);
    }
}
