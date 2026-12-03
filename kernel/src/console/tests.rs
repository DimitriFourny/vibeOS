//! Console self-tests.

use core::panic::Location;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;

use super::{ASYNC, QUEUED, TX_BUSY, write_bytes};
use crate::ktest;
use crate::percpu::{self, MAX_CPUS};
use crate::sync::irqwatch;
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

/// Waits (up to `ms`) until everything queued has been taken off the ring.
fn drained(ms: u64) -> bool {
    let t0 = Instant::now();
    while QUEUED.load(Ordering::Acquire) != 0 || TX_BUSY.load(Ordering::Acquire) {
        if t0.elapsed() >= Duration::from_millis(ms) {
            return false;
        }
        crate::sched::sleep(Duration::from_millis(1));
    }
    true
}

/// The payload of flood line `seq` from source `t`, as `xtask` recomputes it (it checks that
/// every line arrived whole, once and in order).
fn payload(t: usize, seq: usize) -> [u8; 48] {
    core::array::from_fn(|i| b'a' + ((t * 31 + seq * 7 + i) % 26) as u8)
}

fn payload_str(p: &[u8; 48]) -> &str {
    core::str::from_utf8(p).unwrap_or("")
}

/// Kernel lines per flood thread, and userspace-like lines from the writer.
const FLOOD_LINES: usize = 120;
const UFLOOD_LINES: usize = 640;
/// Longest console lock section allowed during the flood (any CPU, the wait for the lock
/// included: IRQs are masked meanwhile), unless a like section with no console in it took
/// half as long or more on that machine meanwhile (the control below; twice it: one holder
/// waited for, then the section itself). Measured 4-17 us on HVF (1 and 4
/// CPUs) and 9-36 us on TCG with 1 CPU. With 4 TCG vCPUs every short section stretches,
/// console or not (the control measured 178-230 us, the console 122-145 us): QEMU's
/// multi-threaded TCG stops all vCPUs for some operations of any one of them, such as a
/// broadcast TLB invalidation. A host stall can exceed it, so a run fails only if all attempts
/// do. The old design wrote kernel lines to the UART under the lock: 200-220 us with one CPU,
/// 680-730 us with four (HVF).
const FLOOD_BOUND_NS: u64 = 100_000;

/// A section like the console's (an uncontended spinlock, a line's worth of bytes copied)
/// timed again and again on one CPU during the flood: what any short masked section costs
/// there, the console's design aside (vCPU stalls show here too).
static CONTROL: crate::sync::SpinLock<[u8; 256]> = crate::sync::SpinLock::new([0; 256]);
static CONTROL_STOP: AtomicBool = AtomicBool::new(false);
static CONTROL_WORST: AtomicU64 = AtomicU64::new(0);

fn control_sections() -> u64 {
    let mut worst = 0;
    let mut seq = 0u8;
    while !CONTROL_STOP.load(Ordering::Acquire) {
        for _ in 0..64 {
            let t0 = time::ticks();
            {
                let mut g = CONTROL.lock();
                for (i, b) in g.iter_mut().take(128).enumerate() {
                    *b = seq.wrapping_add(i as u8);
                }
            }
            worst = worst.max(time::ticks() - t0);
            seq = seq.wrapping_add(1);
        }
        crate::sched::yield_now();
    }
    time::ticks_to_ns(worst)
}

/// One flood: a writer queues userspace output in 4 KiB writes (blocking while the ring is
/// full) and logs a marker after each, while one thread per CPU (three on one CPU) logs
/// lines. Returns the longest console lock section meanwhile, the longest IRQs-masked section
/// of any kind and where it began, and the number of logging threads.
fn flood(
    attempt: usize,
) -> (
    (u64, u64, u64),
    u64,
    Option<&'static Location<'static>>,
    usize,
) {
    let cpus: alloc::vec::Vec<usize> = percpu::online_cpus().map(|c| c.id()).collect();
    let threads = cpus.len().max(3);
    assert!(drained(5000), "console never drained before the flood");
    irqwatch::take_worst();
    super::take_longest_section();
    CONTROL_STOP.store(false, Ordering::Release);
    let control = crate::sched::spawn_on(*cpus.last().unwrap(), "ktest-control", || {
        let ns = control_sections();
        CONTROL_WORST.store(ns, Ordering::Release);
    })
    .expect("spawn");
    let writer = crate::sched::spawn("ktest-uflood", move || {
        let mut chunk = alloc::vec::Vec::with_capacity(4096);
        for seq in 0..UFLOOD_LINES {
            let mut line = [0u8; 96];
            let head = alloc::format!("console-uflood {attempt} {seq:05} ");
            line[..head.len()].copy_from_slice(head.as_bytes());
            line[head.len()..head.len() + 48].copy_from_slice(&payload(99, seq));
            let n = head.len() + 48;
            line[n] = b'\n';
            chunk.extend_from_slice(&line[..n + 1]);
            if chunk.len() + 96 > 4096 || seq + 1 == UFLOOD_LINES {
                assert_eq!(write_bytes(&chunk), chunk.len());
                chunk.clear();
                // Must come out after the line just written and before the next one.
                crate::info!("console-mark {attempt} {seq:05}");
            }
        }
    })
    .expect("spawn");
    let loggers: alloc::vec::Vec<_> = (0..threads)
        .map(|t| {
            let cpu = cpus[t % cpus.len()];
            crate::sched::spawn_on(cpu, "ktest-kflood", move || {
                for seq in 0..FLOOD_LINES {
                    let p = payload(t, seq);
                    crate::info!("console-flood {attempt} {t} {seq:04} {}", payload_str(&p));
                }
            })
            .expect("spawn")
        })
        .collect();
    writer.join();
    for l in loggers {
        l.join();
    }
    CONTROL_STOP.store(true, Ordering::Release);
    control.join();
    assert!(drained(5000), "console never drained after the flood");
    let (console, hold) = super::take_longest_section();
    let (worst, at) = irqwatch::take_worst();
    let control = CONTROL_WORST.load(Ordering::Acquire);
    ((console, hold, control), worst, at, threads)
}

ktest!(
    fn kernel_lines_from_every_cpu_during_a_full_ring() {
        // Kernel lines from several CPUs while userspace output keeps the ring full: they must
        // all come out, whole and in order (`xtask` checks the serial output against the
        // summary line below), none dropped (these callers may wait: `xtask` counts them), and
        // no console section may keep interrupts masked for more than a few register accesses.
        // Lines logged meanwhile with interrupts masked (the watchdog's reports of long sections
        // on a loaded host, say) may be dropped: counted and reported, as designed.
        if !ASYNC.load(Ordering::Acquire) {
            crate::kprint!("  console output is synchronous here, skipped\n");
            return;
        }
        let mut best = (u64::MAX, 0);
        let mut within = false;
        for attempt in 0..3 {
            let ((console, hold, control), worst, at, threads) = flood(attempt);
            crate::kprint!(
                "console flood {}: {} threads x {} kernel lines, {} user lines; console lock sections at most {} us (held {} us; a like section elsewhere {} us), IRQs masked at most {} us{}\n",
                attempt,
                threads,
                FLOOD_LINES,
                UFLOOD_LINES,
                console / 1000,
                hold / 1000,
                control / 1000,
                worst / 1000,
                at.map_or(alloc::string::String::new(), |l| alloc::format!(
                    " ({}:{})",
                    l.file(),
                    l.line()
                ))
            );
            best = best.min((console, control));
            if console < FLOOD_BOUND_NS.max(2 * control) {
                within = true;
                break;
            }
        }
        assert_eq!(super::stats().unreported, 0, "drops not reported");
        assert!(
            within,
            "console lock sections up to {} us during a flood (a like section elsewhere: {} us), at best of 3",
            best.0 / 1000,
            best.1 / 1000
        );
    }
);

static IRQ_FLOOD_DONE: AtomicBool = AtomicBool::new(false);
static IRQ_FLOOD_NS: AtomicU64 = AtomicU64::new(0);
const IRQ_FLOOD_LINES: usize = 300;
/// The watchdog's own bound with one CPU under HVF.
const IRQ_FLOOD_BOUND_NS: u64 = 10_000_000;

/// Timer callback (IRQ context): more kernel lines than the ring holds, at once.
fn irq_flood(_: usize) {
    let t0 = time::ticks();
    for seq in 0..IRQ_FLOOD_LINES {
        let p = payload(77, seq);
        crate::info!("console-irqflood {seq:04} {}", payload_str(&p));
    }
    IRQ_FLOOD_NS.store(time::ticks_to_ns(time::ticks() - t0), Ordering::Release);
    IRQ_FLOOD_DONE.store(true, Ordering::Release);
}

ktest!(
    fn kernel_lines_dropped_in_irq_context_are_counted_and_reported() {
        // With interrupts masked a line cannot wait for room: when the ring is full it is
        // dropped, counted, and the count is reported in the output, before the next line.
        if !ASYNC.load(Ordering::Acquire) {
            crate::kprint!("  console output is synchronous here, skipped\n");
            return;
        }
        // The handler's own time is the masked time these lines cost: no UART write in it. The
        // old design wrote each line out there (27 KiB, 42 ms on HVF, 15 ms on TCG); the
        // watchdog does not see it (each line's own section was short).
        let mut best = u64::MAX;
        for _ in 0..3 {
            assert!(drained(5000), "console never drained");
            let before = super::stats();
            IRQ_FLOOD_DONE.store(false, Ordering::Release);
            timer::add(
                Instant::now() + Duration::from_millis(1),
                TimerAction::Call(irq_flood, 0),
            );
            while !IRQ_FLOOD_DONE.load(Ordering::Acquire) {
                crate::sched::sleep(Duration::from_millis(1));
            }
            assert!(drained(5000), "console never drained after the IRQ flood");
            let after = super::stats();
            let dropped = after.dropped - before.dropped;
            let handler = IRQ_FLOOD_NS.load(Ordering::Acquire);
            crate::kprint!(
                "console irqflood: {} lines, {} dropped; the handler took {} us\n",
                IRQ_FLOOD_LINES,
                dropped,
                handler / 1000
            );
            assert!(dropped > 0, "a 21 KiB burst of lines fit a 16 KiB ring?");
            assert!(dropped < IRQ_FLOOD_LINES as u64);
            assert_eq!(after.unreported, 0, "drops not reported");
            best = best.min(handler);
            // Measured 0.06-0.09 ms on HVF, 0.7 ms on TCG with 1 CPU, 5-6 ms with 4 (every short
            // section stretches there: see `FLOOD_BOUND_NS`); retried only past the bound.
            if best < IRQ_FLOOD_BOUND_NS {
                break;
            }
        }
        assert!(
            best < IRQ_FLOOD_BOUND_NS,
            "{} lines took {} us in an interrupt handler, at best of 3",
            IRQ_FLOOD_LINES,
            best / 1000
        );
    }
);

ktest!(
    fn a_kernel_line_wakes_the_idle_drain_thread() {
        // A kernel line never wakes a thread itself: it unmasks the UART's transmit interrupt,
        // latched since the last byte written, whose handler wakes the drain thread. If it was
        // not latched (not QEMU's PL011), the drain thread would have to look every 20 ms.
        if !ASYNC.load(Ordering::Acquire) {
            crate::kprint!("  console output is synchronous here, skipped\n");
            return;
        }
        for i in 0..10 {
            assert!(drained(5000), "console never drained");
            // Let the drain thread go to sleep.
            crate::sched::sleep(Duration::from_millis(2));
            let t0 = Instant::now();
            crate::info!("console-kick {i}");
            assert!(drained(100), "a kernel line stayed queued for 100 ms");
            let took = t0.elapsed();
            assert!(
                took < Duration::from_millis(15),
                "a kernel line took {} us to go out",
                took.as_micros()
            );
        }
        assert_eq!(
            super::stats().polls,
            0,
            "the transmit interrupt was not latched"
        );
    }
);
