//! Console self-tests.

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;

use super::{ASYNC, QUEUED, write_bytes};
use crate::ktest;
use crate::percpu::{self, MAX_CPUS};
use crate::time::timer::{self, TimerAction};
use crate::time::{self, Instant};

static STOP: AtomicBool = AtomicBool::new(false);
static ARMED: AtomicUsize = AtomicUsize::new(0);
static DEADLINE: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static WORST: AtomicU64 = AtomicU64::new(0);
static LATE: AtomicU64 = AtomicU64::new(0);
static SAMPLES: AtomicU64 = AtomicU64::new(0);

const PERIOD: Duration = Duration::from_micros(200);
/// A timer interrupt this much later than the worst one with the console idle means
/// interrupts were masked (or the vCPU stalled) about that long.
const LATE_NS: u64 = 2_000_000;
/// Lateness threshold in ns (idle baseline + `LATE_NS`), set before the flood.
static THRESHOLD: AtomicU64 = AtomicU64::new(u64::MAX);

fn arm(cpu: usize) {
    let d = Instant::now() + PERIOD;
    DEADLINE[cpu].store(d.to_ticks(), Ordering::Release);
    timer::add(d, TimerAction::Call(tick, cpu));
}

/// Timer callback (IRQ context): how late did the interrupt arrive?
fn tick(cpu: usize) {
    let late = time::ticks().saturating_sub(DEADLINE[cpu].load(Ordering::Acquire));
    let late_ns = late * 1_000_000_000 / time::frequency().max(1);
    WORST.fetch_max(late_ns, Ordering::Relaxed);
    SAMPLES.fetch_add(1, Ordering::Relaxed);
    if late_ns > THRESHOLD.load(Ordering::Relaxed) {
        LATE.fetch_add(1, Ordering::Relaxed);
    }
    if STOP.load(Ordering::Acquire) {
        ARMED.fetch_sub(1, Ordering::AcqRel);
    } else {
        arm(cpu);
    }
}

ktest!(
    fn console_output_keeps_interrupt_latency_low() {
        // What the transmit ring guarantees: no long interrupts-masked sections while output
        // drains, on any CPU. Measured on the timer interrupt itself (deadline -> handler),
        // so thread scheduling does not enter into it.
        if !ASYNC.load(Ordering::Acquire) {
            crate::kprint!("  console output is synchronous here, skipped\n");
            return;
        }
        STOP.store(false, Ordering::Release);
        for c in percpu::online_cpus() {
            let id = c.id();
            ARMED.fetch_add(1, Ordering::AcqRel);
            crate::sched::spawn_on(id, "ktest-irqlat", move || arm(id))
                .expect("spawn")
                .join();
        }
        // Idle baseline: the platform's own timer latency (host timer slack under HVF, a
        // millisecond or so under TCG).
        crate::sched::sleep(Duration::from_millis(20));
        let base = WORST.swap(0, Ordering::Relaxed);
        THRESHOLD.store(base + LATE_NS, Ordering::Relaxed);
        LATE.store(0, Ordering::Relaxed);
        SAMPLES.store(0, Ordering::Relaxed);
        // 32 KiB of blank lines in `DEBUG_WRITE`-sized writes: twice the ring, so the writer
        // blocks and the drain thread runs flat out for a while.
        let writer = crate::sched::spawn("ktest-flood", || {
            let mut chunk = [b' '; 4096];
            chunk[4095] = b'\n';
            for _ in 0..8 {
                write_bytes(&chunk);
            }
        })
        .expect("spawn");
        writer.join();
        let t0 = Instant::now();
        while QUEUED.load(Ordering::Acquire) != 0 && t0.elapsed() < Duration::from_secs(2) {
            crate::sched::sleep(Duration::from_millis(1));
        }
        STOP.store(true, Ordering::Release);
        while ARMED.load(Ordering::Acquire) != 0 {
            crate::sched::sleep(Duration::from_millis(1));
        }
        let (worst, late, n) = (
            WORST.load(Ordering::Relaxed),
            LATE.load(Ordering::Relaxed),
            SAMPLES.load(Ordering::Relaxed),
        );
        crate::kprint!(
            "  timer interrupt latency during 32 KiB of output: max {} us (idle {} us), {} of {} samples over {} us\n",
            worst / 1000,
            base / 1000,
            late,
            n,
            (base + LATE_NS) / 1000
        );
        // A few stray samples are tolerated (the host may deschedule the vCPU for a quantum).
        // Masking interrupts while writing (the old design: ~6 ms per 4 KiB under HVF) makes
        // most samples late.
        assert!(
            late <= (n / 10).max(1),
            "{} of {} timer interrupts more than 2 ms later than idle",
            late,
            n
        );
    }
);
