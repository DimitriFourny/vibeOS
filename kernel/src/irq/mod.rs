//! Interrupt registration and dispatch (architecture-neutral layer over the GIC).
//!
//! ```ignore
//! fn my_irq(intid: u32, ctx: usize) { let dev = unsafe { &*(ctx as *const MyDev) }; ... }
//! irq::register_spec(spec, my_irq, dev as *const _ as usize)?; // from dtb::Node::interrupts()
//! ```
//! Handlers run in IRQ context with IRQs masked on this CPU: no blocking, keep them short
//! (wake a thread / signal an `Event` for the heavy lifting). Acknowledge/EOI is done by the core.

use core::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use vibe_abi::{CpuWakeStats, IRQ_CPUS_MAX, IRQ_NAME_MAX, IRQ_STATS_MAX, IrqEntry, IrqStats};

use crate::arch::gic;
use crate::dtb::{Fdt, IrqSpec, Trigger};
use crate::percpu::{CACHE_LINE, MAX_CPUS};

pub type Handler = fn(intid: u32, ctx: usize);

pub const MAX_IRQS: usize = 1020;

/// Software-generated interrupts used by the kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Ipi {
    /// Ask the target CPU to run its scheduler.
    Reschedule = 0,
    /// Stop the target CPU (panic).
    Stop = 1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IrqError {
    InvalidIrq,
    AlreadyRegistered,
}

struct Slot {
    handler: AtomicUsize,
    ctx: AtomicUsize,
    count: AtomicU64,
    name_len: AtomicU8,
    name: [AtomicU8; IRQ_NAME_MAX],
}

static HANDLERS: [Slot; MAX_IRQS] = [const {
    Slot {
        handler: AtomicUsize::new(0),
        ctx: AtomicUsize::new(0),
        count: AtomicU64::new(0),
        name_len: AtomicU8::new(0),
        name: [const { AtomicU8::new(0) }; IRQ_NAME_MAX],
    }
}; MAX_IRQS];

/// Cache-line isolated per-CPU wake-up counters (safe in IRQ, FIQ, and idle contexts).
#[repr(C, align(128))]
struct CpuCounters {
    timer_irqs: AtomicU64,
    ipis: AtomicU64,
    wfi_wakeups: AtomicU64,
}

impl CpuCounters {
    const fn new() -> Self {
        Self {
            timer_irqs: AtomicU64::new(0),
            ipis: AtomicU64::new(0),
            wfi_wakeups: AtomicU64::new(0),
        }
    }
}

const _: () = assert!(core::mem::align_of::<CpuCounters>() == CACHE_LINE);

static CPU_COUNTERS: [CpuCounters; MAX_CPUS] = [const { CpuCounters::new() }; MAX_CPUS];
static TIMER_INTID: AtomicU32 = AtomicU32::new(u32::MAX);

/// Brings up the interrupt controller from the device tree and installs the IPI handlers.
pub fn init(fdt: &Fdt) {
    let g = gic::init(fdt).unwrap_or_else(|e| panic!("irq: {e}"));
    crate::info!(
        "irq: GICv{} with {} interrupt lines",
        g.version(),
        g.num_irqs()
    );
    register_named(
        Ipi::Reschedule as u32,
        "ipi-resched",
        |_, _| crate::sched::ipi_reschedule(),
        0,
    )
    .expect("IPI slot");
    register_named(Ipi::Stop as u32, "ipi-stop", |_, _| crate::arch::cpu::halt(), 0)
        .expect("IPI slot");
}

/// Per-CPU interrupt controller setup for a secondary CPU.
pub fn init_cpu() {
    gic::get().init_cpu();
}

/// Installs `handler` for `intid` (does not enable it). `ctx` is passed back verbatim.
pub fn register(intid: u32, handler: Handler, ctx: usize) -> Result<(), IrqError> {
    let slot = HANDLERS.get(intid as usize).ok_or(IrqError::InvalidIrq)?;
    if slot.handler.load(Ordering::Acquire) != 0 {
        return Err(IrqError::AlreadyRegistered);
    }
    slot.ctx.store(ctx, Ordering::Relaxed);
    slot.handler
        .compare_exchange(0, handler as usize, Ordering::AcqRel, Ordering::Acquire)
        .map(|_| ())
        .map_err(|_| IrqError::AlreadyRegistered)
}

/// Associates a short driver name with interrupt line `intid` (UTF-8, truncated cleanly).
pub fn set_name(intid: u32, name: &str) {
    let Some(slot) = HANDLERS.get(intid as usize) else {
        return;
    };
    let mut n = name.len().min(IRQ_NAME_MAX);
    while !name.is_char_boundary(n) {
        n -= 1;
    }
    // Store bytes before publishing `name_len` (`Release`) so readers see consistent bytes.
    slot.name_len.store(0, Ordering::Release);
    let src = name.as_bytes();
    for (i, dst) in slot.name.iter().enumerate() {
        let b = if i < n { src[i] } else { 0 };
        dst.store(b, Ordering::Relaxed);
    }
    slot.name_len.store(n as u8, Ordering::Release);
}

/// Installs `handler` for `intid` and records `name` for diagnostics.
pub fn register_named(
    intid: u32,
    name: &str,
    handler: Handler,
    ctx: usize,
) -> Result<(), IrqError> {
    register(intid, handler, ctx)?;
    set_name(intid, name);
    Ok(())
}

/// Records which interrupt ID represents the per-CPU timer and names its slot `"timer"`.
pub fn set_timer_irq(intid: u32) {
    TIMER_INTID.store(intid, Ordering::Release);
    set_name(intid, "timer");
}

/// Records one ARM generic timer FIQ tick on Apple AIC platforms (FIQ context).
#[inline]
pub fn record_fiq_timer() {
    let cpu = crate::percpu::id();
    if let Some(c) = CPU_COUNTERS.get(cpu) {
        c.timer_irqs.fetch_add(1, Ordering::Relaxed);
    }
    let tid = TIMER_INTID.load(Ordering::Acquire);
    if let Some(slot) = HANDLERS.get(tid as usize) {
        slot.count.fetch_add(1, Ordering::Relaxed);
    }
}

/// Records one exit from `WFI` in the scheduler idle loop (IRQs masked).
#[inline]
pub fn record_wfi_wakeup() {
    let cpu = crate::percpu::id();
    if let Some(c) = CPU_COUNTERS.get(cpu) {
        c.wfi_wakeups.fetch_add(1, Ordering::Relaxed);
    }
}

/// Device-tree flavoured registration: sets the trigger mode, installs the handler and enables
/// the interrupt (SPIs are routed to the boot CPU).
pub fn register_spec(spec: IrqSpec, handler: Handler, ctx: usize) -> Result<(), IrqError> {
    register(spec.intid, handler, ctx)?;
    set_trigger(spec.intid, spec.trigger);
    enable(spec.intid);
    Ok(())
}

/// Disables `intid` and removes its handler.
pub fn unregister(intid: u32) {
    if let Some(slot) = HANDLERS.get(intid as usize) {
        disable(intid);
        slot.handler.store(0, Ordering::Release);
    }
}

/// Enables `intid` (for PPIs/SGIs: on the calling CPU only).
pub fn enable(intid: u32) {
    gic::get().enable(intid);
}

pub fn disable(intid: u32) {
    gic::get().disable(intid);
}

pub fn set_trigger(intid: u32, trigger: Trigger) {
    gic::get().set_trigger(intid, trigger == Trigger::Edge);
}

/// Routes SPI `intid` to `cpu`.
pub fn set_affinity(intid: u32, cpu: usize) {
    gic::get().set_target(intid, cpu);
}

pub fn send_ipi(cpu: usize, ipi: Ipi) {
    gic::get().send_sgi(ipi as u32, cpu);
}

/// Called by the exception vectors: handles every pending interrupt.
pub fn dispatch() {
    let Some(g) = gic::try_get() else { return };
    crate::sched::irq_enter();
    let cpu = crate::percpu::id();
    let timer_intid = TIMER_INTID.load(Ordering::Acquire);
    while let Some(ack) = g.ack() {
        let slot = &HANDLERS[ack.intid as usize];
        slot.count.fetch_add(1, Ordering::Relaxed);
        if let Some(c) = CPU_COUNTERS.get(cpu) {
            if ack.intid < 16 {
                c.ipis.fetch_add(1, Ordering::Relaxed);
            } else if ack.intid == timer_intid {
                c.timer_irqs.fetch_add(1, Ordering::Relaxed);
            }
        }
        let h = slot.handler.load(Ordering::Acquire);
        if h != 0 {
            // SAFETY: non-zero slots only ever hold a `Handler` stored by `register`.
            let f: Handler = unsafe { core::mem::transmute::<usize, Handler>(h) };
            f(ack.intid, slot.ctx.load(Ordering::Relaxed));
        } else {
            crate::warn!("irq: unhandled interrupt {}, disabling", ack.intid);
            g.disable(ack.intid);
        }
        g.eoi(ack);
    }
    crate::sched::irq_exit();
}

/// Captures a bounded, lock-free snapshot of non-zero IRQ counters and per-CPU wake-ups.
pub fn snapshot() -> IrqStats {
    let mut out = IrqStats::zeroed();
    out.uptime_ns = crate::time::now_ns();
    let cpus = crate::percpu::online_count().min(IRQ_CPUS_MAX).min(MAX_CPUS);
    out.cpu_count = cpus as u32;
    for (dst, src) in out.cpus[..cpus].iter_mut().zip(&CPU_COUNTERS[..cpus]) {
        *dst = CpuWakeStats {
            timer_irqs: src.timer_irqs.load(Ordering::Relaxed),
            ipis: src.ipis.load(Ordering::Relaxed),
            wfi_wakeups: src.wfi_wakeups.load(Ordering::Relaxed),
        };
    }

    let mut len = 0usize;
    let mut overflow = 0u32;
    for (intid, slot) in HANDLERS.iter().enumerate() {
        let count = slot.count.load(Ordering::Relaxed);
        if count == 0 {
            continue;
        }
        let name_len = (slot.name_len.load(Ordering::Acquire) as usize).min(IRQ_NAME_MAX);
        let mut name = [0u8; IRQ_NAME_MAX];
        for (dst, src) in name[..name_len].iter_mut().zip(&slot.name[..name_len]) {
            *dst = src.load(Ordering::Relaxed);
        }
        let entry = IrqEntry {
            intid: intid as u32,
            name_len: name_len as u32,
            count,
            name,
        };
        if len < IRQ_STATS_MAX {
            out.irqs[len] = entry;
            len += 1;
        } else {
            // Keep the highest-count interrupt lines when more than `IRQ_STATS_MAX` fired.
            let (min_idx, min_entry) = out.irqs[..len]
                .iter()
                .enumerate()
                .min_by_key(|(_, e)| (e.count, core::cmp::Reverse(e.intid)))
                .unwrap();
            if entry.count > min_entry.count {
                out.irqs[min_idx] = entry;
            }
            overflow = overflow.saturating_add(1);
        }
    }

    out.irqs[..len].sort_unstable_by(|a, b| b.count.cmp(&a.count).then(a.intid.cmp(&b.intid)));
    out.irq_count = len as u32;
    out.overflow_irqs = overflow;
    out
}

crate::ktest!(
    fn irq_microscope_counters() {
        let _irq = crate::sync::IrqGuard::new();
        let cpu = crate::percpu::id();
        let wfi_before = CPU_COUNTERS[cpu].wfi_wakeups.load(Ordering::Relaxed);
        record_wfi_wakeup();
        let wfi_after = CPU_COUNTERS[cpu].wfi_wakeups.load(Ordering::Relaxed);
        assert_eq!(wfi_after, wfi_before + 1);

        // High reserved slots unused on hardware: verify naming truncation and sorting.
        let s_lo = 1000usize;
        let s_hi = 1001usize;
        assert_eq!(HANDLERS[s_lo].count.load(Ordering::Relaxed), 0);
        assert_eq!(HANDLERS[s_hi].count.load(Ordering::Relaxed), 0);
        set_name(s_lo as u32, "driver-name-exceeding-sixteen-bytes");
        set_name(s_hi as u32, "hi-test");
        HANDLERS[s_lo].count.store(10, Ordering::Relaxed);
        HANDLERS[s_hi].count.store(u64::MAX, Ordering::Relaxed);

        let snap = snapshot();
        assert!(snap.cpu_count >= 1);
        assert!((snap.irq_count as usize) <= IRQ_STATS_MAX);
        assert_eq!(snap.irqs[0].intid, s_hi as u32);
        assert_eq!(snap.irqs[0].count, u64::MAX);
        assert!(snap.cpus[0].timer_irqs > 0);
        assert!(snap.irqs[..snap.irq_count as usize].iter().any(|e| {
            let n = (e.name_len as usize).min(IRQ_NAME_MAX);
            &e.name[..n] == b"timer" && e.count > 0
        }));
        let lo_entry = snap.irqs[..snap.irq_count as usize]
            .iter()
            .find(|e| e.intid == s_lo as u32)
            .expect("test slot missing");
        assert_eq!(lo_entry.name_len as usize, IRQ_NAME_MAX);

        // Clean up synthetic test slots so userspace sees only real interrupt lines.
        HANDLERS[s_lo].count.store(0, Ordering::Relaxed);
        HANDLERS[s_lo].name_len.store(0, Ordering::Release);
        HANDLERS[s_hi].count.store(0, Ordering::Relaxed);
        HANDLERS[s_hi].name_len.store(0, Ordering::Release);
    }
);
