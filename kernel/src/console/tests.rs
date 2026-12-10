//! Console self-tests.

use alloc::vec::Vec;
use core::panic::Location;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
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
        no_masked_writes();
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
        no_masked_writes();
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
/// The watchdog's own bound with one CPU (10 ms on HVF, 60 ms under TCG).
fn irq_flood_bound_ns() -> u64 {
    if crate::test::emulated() {
        60_000_000
    } else {
        10_000_000
    }
}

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
        let bound = irq_flood_bound_ns();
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
            if best < bound {
                break;
            }
        }
        assert!(
            best < bound,
            "{} lines took {} us in an interrupt handler, at best of 3",
            IRQ_FLOOD_LINES,
            best / 1000
        );
        no_masked_writes();
    }
);

ktest!(
    fn a_kernel_line_wakes_the_idle_drain_thread() {
        // A kernel line in thread context with interrupts enabled wakes the sleeping drain
        // thread itself. One logged with interrupts masked cannot: it unmasks the UART's
        // transmit interrupt, latched since the last byte written, whose handler wakes the
        // thread. If it was not latched (not QEMU's PL011), the thread would have to look every
        // 20 ms.
        if !ASYNC.load(Ordering::Acquire) {
            crate::kprint!("  console output is synchronous here, skipped\n");
            return;
        }
        for i in 0..10 {
            assert!(drained(5000), "console never drained");
            // Let the drain thread go to sleep.
            crate::sched::sleep(Duration::from_millis(2));
            let t0 = Instant::now();
            if i % 2 == 0 {
                crate::info!("console-kick {i}, interrupts enabled");
            } else {
                let _irq = crate::sync::IrqGuard::new();
                crate::info!("console-kick {i}, interrupts masked");
            }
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
        no_masked_writes();
    }
);

ktest!(
    fn a_writer_waiting_to_queue_a_long_line_is_woken_once() {
        // A userspace write whose next line does not fit waits for the ring to drain to the
        // level that line needs, and is woken then, not at every burst on the way down.
        if !ASYNC.load(Ordering::Acquire) {
            crate::kprint!("  console output is synchronous here, skipped\n");
            return;
        }
        assert!(drained(5000), "console never drained");
        // The ring cannot drain while this thread holds the transmitter.
        HOLDING.store(false, Ordering::Release);
        let (uart, buf, n) = hold(b"console-room: the transmitter held while the ring fills\n");
        let writer = crate::sched::spawn("ktest-roomwriter", || {
            let mut short = [b'.'; 64];
            short[63] = b'\n';
            for _ in 0..(super::USER_LIMIT - 2048) / 64 {
                assert_eq!(write_bytes(&short), 64);
            }
            let mut long = alloc::vec![b'-'; 8192];
            long[8191] = b'\n';
            assert_eq!(write_bytes(&long), long.len());
        })
        .expect("spawn");
        let t0 = Instant::now();
        while waiting_level().is_none() {
            assert!(
                t0.elapsed() < Duration::from_secs(5),
                "the writer never waited"
            );
            crate::sched::sleep(Duration::from_millis(1));
        }
        let before = room_wakes();
        uart.write_fifo(&buf[..n]);
        TX_BUSY.store(false, Ordering::Release);
        writer.join();
        assert!(drained(5000), "console never drained");
        let wakes = room_wakes() - before;
        crate::kprint!("  the writer was woken {wakes} time(s)\n");
        assert!(wakes <= 3, "a waiting writer was woken {wakes} times");
        no_masked_writes();
    }
);

ktest!(
    fn text_without_a_newline_waits_for_some_room_only() {
        // `write_bytes` queues whole lines, but text with no newline in reach is queued in
        // pieces: a writer of such text waits for some room (a quarter of what userspace may
        // use), not for room for all of it.
        if !ASYNC.load(Ordering::Acquire) {
            crate::kprint!("  console output is synchronous here, skipped\n");
            return;
        }
        assert!(drained(5000), "console never drained");
        HOLDING.store(false, Ordering::Release);
        let (uart, buf, n) = hold(b"console-room: the transmitter held while the ring fills\n");
        let writer = crate::sched::spawn("ktest-roomwriter", || {
            let mut short = [b':'; 64];
            short[63] = b'\n';
            while QUEUED.load(Ordering::Acquire) + 64 <= super::USER_LIMIT {
                assert_eq!(write_bytes(&short), 64);
            }
            assert_eq!(write_bytes(&[b'~'; 4096]), 4096);
            assert_eq!(write_bytes(b"\n"), 1);
        })
        .expect("spawn");
        let t0 = Instant::now();
        let level = loop {
            if let Some(l) = waiting_level() {
                break l;
            }
            assert!(
                t0.elapsed() < Duration::from_secs(5),
                "the writer never waited"
            );
            crate::sched::sleep(Duration::from_millis(1));
        };
        uart.write_fifo(&buf[..n]);
        TX_BUSY.store(false, Ordering::Release);
        writer.join();
        assert!(drained(5000), "console never drained");
        assert!(
            level >= super::USER_LIMIT - super::USER_LIMIT / 4,
            "4 KiB with no newline waited for the ring to drain to {level} bytes"
        );
    }
);

static STARVE_STOP: AtomicBool = AtomicBool::new(false);
static STARVE_DONE: AtomicBool = AtomicBool::new(false);
static STARVE_WRITES: AtomicU64 = AtomicU64::new(0);

fn starve_write(b: &[u8]) {
    assert_eq!(write_bytes(b), b.len());
    STARVE_WRITES.fetch_add(1, Ordering::Relaxed);
}

/// Writer A writes 4 KiB of short lines again and again; meanwhile writer B writes `b`. B must
/// finish while A goes on (no writer starves another), and the waiting writers must not be
/// woken more than a few times per write whatever A does.
fn busy_writer_and(b: fn()) {
    if !ASYNC.load(Ordering::Acquire) {
        crate::kprint!("  console output is synchronous here, skipped\n");
        return;
    }
    assert!(drained(5000), "console never drained");
    STARVE_STOP.store(false, Ordering::Release);
    STARVE_DONE.store(false, Ordering::Release);
    STARVE_WRITES.store(0, Ordering::Release);
    let wakes0 = room_wakes();
    let a = crate::sched::spawn("ktest-busywriter", || {
        let mut chunk = [b'a'; 4096];
        for l in 0..64 {
            chunk[l * 64 + 63] = b'\n';
        }
        while !STARVE_STOP.load(Ordering::Acquire) {
            starve_write(&chunk);
        }
    })
    .expect("spawn");
    // A keeps the ring full from here on.
    crate::sched::sleep(Duration::from_millis(50));
    let t0 = Instant::now();
    let bt = crate::sched::spawn("ktest-otherwriter", move || {
        b();
        STARVE_DONE.store(true, Ordering::Release);
    })
    .expect("spawn");
    while t0.elapsed() < Duration::from_millis(1500) && !STARVE_DONE.load(Ordering::Acquire) {
        crate::sched::sleep(Duration::from_millis(2));
    }
    let done = STARVE_DONE.load(Ordering::Acquire);
    let took = t0.elapsed();
    // A goes on a little after B, as it would.
    crate::sched::sleep(Duration::from_millis(20));
    // Before joining: a writer that is never woken would hang the join.
    assert!(done, "a writer was starved by another for 1.5 s");
    STARVE_STOP.store(true, Ordering::Release);
    a.join();
    bt.join();
    // Measure complete calls, including warm-up and the tail. A timed snapshot can count
    // wake-ups for a call still in flight without counting that call; its position within
    // the 20 ms tail depends on emulation speed. B's separate calls count separately too:
    // each can wait for its turn and for room. Keep the same per-call ratio, not a time budget.
    let wakes = room_wakes() - wakes0;
    let writes = STARVE_WRITES.load(Ordering::Relaxed);
    crate::kprint!(
        "  the other writer finished after {} ms; {writes} writes, {wakes} wake-ups of waiting writers\n",
        took.as_millis()
    );
    assert!(drained(10000), "console never drained");
    assert!(
        wakes <= 4 * (writes + 1),
        "{wakes} wake-ups of waiting writers for {writes} writes"
    );
}

ktest!(
    fn a_busy_writer_does_not_starve_a_long_line() {
        busy_writer_and(|| {
            let mut l = alloc::vec![b'b'; 8192];
            l[8191] = b'\n';
            starve_write(&l);
        });
    }
);

ktest!(
    fn a_busy_writer_does_not_starve_text_without_newlines() {
        busy_writer_and(|| {
            let l = alloc::vec![b'c'; 4096];
            for _ in 0..4 {
                starve_write(&l);
            }
            starve_write(b"\n");
        });
    }
);

static ABA_STARTED: AtomicUsize = AtomicUsize::new(0);
static ABA_DONE: AtomicUsize = AtomicUsize::new(0);

/// A writer of `writes` 8 KiB lines (each needs the ring down to 4095 bytes).
fn aba_writer(writes: usize) -> crate::sched::JoinHandle {
    crate::sched::spawn("ktest-abawriter", move || {
        let mut line = alloc::vec![b'x'; 8192];
        line.push(b'\n');
        for _ in 0..writes {
            ABA_STARTED.fetch_add(1, Ordering::AcqRel);
            assert_eq!(write_bytes(&line), line.len());
            ABA_DONE.fetch_add(1, Ordering::AcqRel);
        }
    })
    .expect("spawn")
}

fn wait_for(what: &str, ms: u64, mut cond: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !cond() {
        assert!(
            t0.elapsed() < Duration::from_millis(ms),
            "waited {ms} ms for {what}: {}",
            state()
        );
        crate::sched::sleep(Duration::from_millis(1));
    }
}

/// The drain thread is held between its look at the armed level and its clearing of it (a
/// preemption there). Meanwhile the first writer in line finds the room there without being
/// woken (its condition held when it looked, or a spurious wake-up), queues its line and
/// leaves, and the same level is armed again: by the same writer for its next line
/// (`writers` 1), or by the next writer in line (`writers` 2). The drain thread's late
/// clearing must not leave that writer asleep with no level armed: the ring empties and
/// nothing would wake it, nor anyone behind it, ever.
fn the_level_survives_a_late_clearing(writers: usize) {
    if !ASYNC.load(Ordering::Acquire) {
        crate::kprint!("  console output is synchronous here, skipped\n");
        return;
    }
    assert!(drained(5000), "console never drained");
    let total = 2;
    ABA_STARTED.store(0, Ordering::Release);
    ABA_DONE.store(0, Ordering::Release);
    HOLDING.store(false, Ordering::Release);
    let (uart, buf, n) = hold(b"console-aba: the transmitter held while the ring fills\n");
    let mut filler = [b'.'; 64];
    filler[63] = b'\n';
    while super::lock().push(&filler, super::USER_LIMIT) != 0 {}
    let mut threads = alloc::vec![aba_writer(if writers == 1 { 2 } else { 1 })];
    wait_for("the first writer to wait for room", 5000, || {
        waiting_level().is_some()
    });
    if writers == 2 {
        threads.push(aba_writer(1));
        wait_for("the second writer to line up", 5000, || {
            ABA_STARTED.load(Ordering::Acquire) == 2
        });
        crate::sched::sleep(Duration::from_millis(5));
    }
    super::ROOM_PARK.store(1, Ordering::Release);
    uart.write_fifo(&buf[..n]);
    TX_BUSY.store(false, Ordering::Release);
    // The ring was filled behind the drain thread's back.
    let wake = super::lock().wake_drain();
    if wake {
        super::DRAIN.wake_all();
    }
    wait_for("the drain thread to reach the clearing", 5000, || {
        super::ROOM_PARK.load(Ordering::Acquire) == 2
    });
    super::ROOM.wake_all();
    wait_for("the first line", 2000, || {
        ABA_DONE.load(Ordering::Acquire) >= 1
    });
    // The first writer's level may still be armed: wait for the next write to queue on `ROOM`
    // (it arms as it does), then for it to go to sleep.
    wait_for("the level armed again", 2000, || {
        ABA_STARTED.load(Ordering::Acquire) == total && super::ROOM.has_waiters()
    });
    crate::sched::sleep(Duration::from_millis(5));
    super::ROOM_PARK.store(0, Ordering::Release);
    let t0 = Instant::now();
    while ABA_DONE.load(Ordering::Acquire) < total {
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "the writer waiting for room was never woken (level {:?}): {}",
            waiting_level(),
            state()
        );
        crate::sched::sleep(Duration::from_millis(1));
    }
    for t in threads {
        t.join();
    }
    assert!(drained(5000), "console never drained");
}

ktest!(
    fn a_late_clearing_does_not_strand_a_writer_that_armed_again() {
        the_level_survives_a_late_clearing(1);
    }
);

ktest!(
    fn a_late_clearing_does_not_strand_the_next_writer_in_line() {
        the_level_survives_a_late_clearing(2);
    }
);

// ---- what reaches the data register ---------------------------------------------------------

/// The last bytes written to the UART's data register (through `Pl011::write_fifo`).
const TAP: usize = 8192;
static TAP_BYTES: [AtomicU8; TAP] = [const { AtomicU8::new(0) }; TAP];
static TAP_END: AtomicUsize = AtomicUsize::new(0);
/// Data register writes made with interrupts masked (a console lock section included) once
/// output is asynchronous: the design makes none, ever.
static MASKED_WRITES: AtomicU64 = AtomicU64::new(0);

/// Called by `Pl011::write_fifo` with what it is about to write.
pub(super) fn writing(b: &[u8]) {
    if ASYNC.load(Ordering::Acquire)
        && !crate::arch::cpu::irqs_enabled()
        && !super::SYNC_HOLDER.load(Ordering::Relaxed)
    {
        MASKED_WRITES.fetch_add(1, Ordering::Relaxed);
    }
    let at = TAP_END.fetch_add(b.len(), Ordering::AcqRel);
    for (i, &c) in b.iter().enumerate() {
        TAP_BYTES[(at + i) % TAP].store(c, Ordering::Relaxed);
    }
}

/// What was written to the data register since [`TAP_END`] was `from` (at most [`TAP`] bytes).
fn tapped(from: usize) -> Vec<u8> {
    let end = TAP_END.load(Ordering::Acquire);
    (from.max(end.saturating_sub(TAP))..end)
        .map(|i| TAP_BYTES[i % TAP].load(Ordering::Relaxed))
        .collect()
}

fn occurrences(hay: &[u8], needle: &[u8]) -> usize {
    hay.windows(needle.len()).filter(|w| *w == needle).count()
}

/// `line` (ending in a newline) as the UART receives it.
fn on_the_wire(line: &[u8]) -> Vec<u8> {
    let mut v = line[..line.len() - 1].to_vec();
    v.extend_from_slice(b"\r\n");
    v
}

fn no_masked_writes() {
    assert_eq!(
        MASKED_WRITES.load(Ordering::Relaxed),
        0,
        "the UART's data register was written with interrupts masked"
    );
}

/// The console's state as the drain thread's wake-up depends on it.
fn state() -> alloc::string::String {
    let c = super::lock();
    alloc::format!(
        "queued {} drain_asleep {} imsc {:#x} RIS.TX {:?} tx_busy {}",
        c.len,
        c.drain_asleep,
        c.imsc,
        c.uart.map(|u| u.tx_irq_latched()),
        TX_BUSY.load(Ordering::Relaxed)
    )
}

// ---- synchronous output ---------------------------------------------------------------------

static SYNC_STOP: AtomicBool = AtomicBool::new(false);
static SYNC_ARMED: AtomicBool = AtomicBool::new(false);
static SYNC_PROGRESS: AtomicUsize = AtomicUsize::new(0);
static SYNC_IRQ_LINES: AtomicUsize = AtomicUsize::new(0);
static SYNC_FINISHED: AtomicBool = AtomicBool::new(false);
static SYNC_LOCK: crate::sync::SpinLock<u32> = crate::sync::SpinLock::new(0);
const SYNC_LINES: usize = 400;

/// Timer callback (IRQ context), every 300 us until stopped or its finite budget is spent.
fn sync_irq_line(remaining: usize) {
    crate::info!("console-sync: a line from a timer interrupt");
    // IRQ output must not disguise a stuck thread from the watchdog.
    SYNC_IRQ_LINES.fetch_add(1, Ordering::Relaxed);
    if remaining == 1 || SYNC_STOP.load(Ordering::Acquire) {
        SYNC_ARMED.store(false, Ordering::Release);
    } else {
        timer::add(
            Instant::now() + Duration::from_micros(300),
            TimerAction::Call(sync_irq_line, remaining - 1),
        );
    }
}

/// Panics if the phase does not move on for 5 s (on another CPU than the one that is stuck:
/// with one CPU, the hang is the failure).
fn sync_watchdog(not_on: usize) -> Option<crate::sched::JoinHandle> {
    let cpu = percpu::online_cpus()
        .map(|c| c.id())
        .find(|&c| c != not_on)?;
    SYNC_FINISHED.store(false, Ordering::Release);
    let h = crate::sched::spawn_on(cpu, "ktest-syncdog", || {
        let mut last = (usize::MAX, Instant::now());
        while !SYNC_FINISHED.load(Ordering::Acquire) {
            crate::sched::sleep(Duration::from_millis(20));
            let p = SYNC_PROGRESS.load(Ordering::Relaxed);
            if p != last.0 {
                last = (p, Instant::now());
            } else if last.1.elapsed() > Duration::from_secs(5) {
                panic!(
                    "synchronous console output stuck for 5 s (a line waits for the transmitter its own CPU holds): {}",
                    state()
                );
            }
        }
    })
    .expect("spawn");
    Some(h)
}

/// Runs `phase` with output synchronous (as before the drain thread starts, or for good if it
/// could not), its threads on CPU `cpu`, under [`sync_watchdog`]; then checks that everything
/// went out and drops were reported.
fn synchronously(phase: fn(usize)) {
    let cpu = percpu::online_cpus().next().unwrap().id();
    assert!(drained(5000), "console never drained");
    ASYNC.store(false, Ordering::Release);
    // The drain thread (asleep: the ring is empty) must not write anything either, as before it
    // exists: a line left queued with no one to write it would go unnoticed.
    super::FLUSHING.store(true, Ordering::Release);
    SYNC_PROGRESS.store(0, Ordering::Relaxed);
    let dog = sync_watchdog(cpu);
    phase(cpu);
    SYNC_FINISHED.store(true, Ordering::Release);
    if let Some(d) = dog {
        d.join();
    }
    // Before any other line (whose caller would write out what is left): every line queued
    // had a caller or a holder that wrote it.
    assert!(
        drained(2000),
        "synchronous output left lines queued with no one to write them: {}",
        state()
    );
    crate::info!("console-sync: done");
    assert!(drained(5000), "synchronous output left lines queued");
    let unreported = super::stats().unreported;
    ASYNC.store(true, Ordering::Release);
    end_flush();
    assert_eq!(unreported, 0, "drops not reported");
}

// Before the drain thread runs (or for good, if it could not start), lines are written out by
// whoever queues them. A line that finds the transmitter taken must not wait for it: its holder
// may be the thread this line's interrupt handler interrupted, a thread it preempted while
// holding a spinlock, or its own CPU further up the stack (the watchdog's report of a long
// section, from inside a console call). Each on one CPU, output made synchronous for the test.

ktest!(
    fn synchronous_line_while_this_cpu_holds_the_transmitter() {
        if !ASYNC.load(Ordering::Acquire) {
            crate::kprint!("  console output is synchronous here, skipped\n");
            return;
        }
        synchronously(|cpu| {
            crate::sched::spawn_on(cpu, "ktest-sync", || {
                let _irq = crate::sync::IrqGuard::new();
                let mut buf = [0; super::FIFO_DEPTH];
                let claim = {
                    let mut c = super::lock();
                    c.push(
                        b"console-sync: queued, then its first burst taken\n",
                        super::TX_RING,
                    );
                    c.claim(&mut buf, false)
                };
                let super::Claim::Got(uart, n) = claim else {
                    panic!("the transmitter was not free")
                };
                crate::info!("console-sync: logged while this CPU holds the transmitter");
                SYNC_PROGRESS.fetch_add(1, Ordering::Relaxed);
                super::write_held(uart, &mut buf, n);
            })
            .expect("spawn")
            .join();
        });
    }
);

ktest!(
    fn synchronous_lines_from_an_interrupt_handler_and_its_thread() {
        if !ASYNC.load(Ordering::Acquire) {
            crate::kprint!("  console output is synchronous here, skipped\n");
            return;
        }
        synchronously(|cpu| {
            crate::sched::spawn_on(cpu, "ktest-sync", || {
                SYNC_STOP.store(false, Ordering::Release);
                SYNC_ARMED.store(true, Ordering::Release);
                SYNC_IRQ_LINES.store(0, Ordering::Relaxed);
                // Under slow TCG, IRQ output can arrive faster than the synchronous holder
                // drains it, or the next timer can be due before IRQ dispatch returns. The
                // thread then cannot finish its log call to set SYNC_STOP. Bound the producer
                // independently of thread progress, while still interrupting real output.
                timer::add(
                    Instant::now() + Duration::from_micros(300),
                    TimerAction::Call(sync_irq_line, SYNC_LINES),
                );
                for i in 0..SYNC_LINES {
                    crate::info!("console-sync: thread line {i}, interrupts enabled");
                    SYNC_PROGRESS.fetch_add(1, Ordering::Relaxed);
                }
                SYNC_STOP.store(true, Ordering::Release);
                while SYNC_ARMED.load(Ordering::Acquire) {
                    crate::sched::sleep(Duration::from_millis(1));
                }
                let irq_lines = SYNC_IRQ_LINES.load(Ordering::Relaxed);
                assert!((1..=SYNC_LINES).contains(&irq_lines));
                assert_eq!(SYNC_PROGRESS.load(Ordering::Relaxed), SYNC_LINES);
            })
            .expect("spawn")
            .join();
        });
    }
);

ktest!(
    fn synchronous_lines_from_threads_one_holding_a_spinlock() {
        if !ASYNC.load(Ordering::Acquire) {
            crate::kprint!("  console output is synchronous here, skipped\n");
            return;
        }
        synchronously(|cpu| {
            let locked = crate::sched::spawn_on(cpu, "ktest-sync-locked", || {
                for i in 0..SYNC_LINES {
                    let mut g = SYNC_LOCK.lock();
                    *g += 1;
                    crate::info!("console-sync: line {i} logged with a spinlock held");
                    SYNC_PROGRESS.fetch_add(1, Ordering::Relaxed);
                }
            })
            .expect("spawn");
            let plain = crate::sched::spawn_on(cpu, "ktest-sync-plain", || {
                for i in 0..SYNC_LINES {
                    crate::info!("console-sync: line {i} logged with interrupts enabled");
                    SYNC_PROGRESS.fetch_add(1, Ordering::Relaxed);
                }
            })
            .expect("spawn");
            locked.join();
            plain.join();
        });
    }
);

static MASKED_NS: AtomicU64 = AtomicU64::new(0);

ktest!(
    fn a_masked_synchronous_holder_writes_only_what_was_queued() {
        // A line logged with interrupts masked that takes the transmitter writes what was
        // queued then, not what other CPUs queue while it writes: they could keep its
        // interrupts masked for as long as they log. The flood queues its lines without
        // writing them (as lines do that find the transmitter taken), a little at a time, so
        // the masked line finds the transmitter free and little queued, and the flood goes
        // on while it writes.
        let cpus: Vec<usize> = percpu::online_cpus().map(|c| c.id()).collect();
        if !ASYNC.load(Ordering::Acquire) || cpus.len() < 2 {
            crate::kprint!("  needs asynchronous output and 2 CPUs, skipped\n");
            return;
        }
        synchronously(|cpu| {
            let other = percpu::online_cpus()
                .map(|c| c.id())
                .find(|&c| c != cpu)
                .unwrap();
            // The flood ends by its own clock: an unbounded holder keeps its CPU's interrupts
            // masked for as long as the flood goes on, timer interrupts included.
            let flooder = crate::sched::spawn_on(other, "ktest-sync-flood", || {
                let t0 = Instant::now();
                while t0.elapsed() < Duration::from_millis(200) {
                    if QUEUED.load(Ordering::Acquire) < 512 {
                        super::lock().push(
                            b"console-sync: flood line, queued and left to the transmitter's holder\n",
                            super::TX_RING,
                        );
                        SYNC_PROGRESS.fetch_add(1, Ordering::Relaxed);
                    }
                    core::hint::spin_loop();
                }
                // Writes out what the flood left.
                crate::info!("console-sync: flood over");
            })
            .expect("spawn");
            crate::sched::sleep(Duration::from_millis(20));
            let holder = crate::sched::spawn_on(cpu, "ktest-sync-masked", || {
                let t0 = Instant::now();
                {
                    let mut g = SYNC_LOCK.lock();
                    *g += 1;
                    crate::info!("console-sync: logged with a spinlock held during a flood");
                }
                MASKED_NS.store(t0.elapsed().as_nanos() as u64, Ordering::Release);
            })
            .expect("spawn");
            flooder.join();
            holder.join();
        });
        let ns = MASKED_NS.load(Ordering::Acquire);
        crate::kprint!("  the masked line took {} us\n", ns / 1000);
        assert!(
            ns < 20_000_000,
            "a line logged with interrupts masked kept them masked {} us",
            ns / 1000
        );
    }
);

static STRAND_LINE: AtomicUsize = AtomicUsize::new(0);

/// The holder's side of [`lines_queued_during_a_bounded_holder_are_written`]: queues 256
/// bytes that nobody writes, then logs a line with interrupts masked, which takes the
/// transmitter with that as its bound. Short enough that its section stays under the
/// interrupt watchdog's report (1 ms), whose line would write out what it left.
fn strand_holder() {
    let filler = [b'.'; 63];
    for _ in 0..4 {
        let mut c = super::lock();
        c.push(&filler, super::TX_RING);
        c.push(b"\n", super::TX_RING);
    }
    let _irq = crate::sync::IrqGuard::new();
    crate::info!("console-sync: a bounded holder's line");
    SYNC_PROGRESS.fetch_add(1, Ordering::Relaxed);
}

/// The other side: once the bounded holder writes, logs one line, interrupts masked or not
/// (`STRAND_LINE` 1 or 2).
fn strand_logger() {
    let t0 = Instant::now();
    while !(TX_BUSY.load(Ordering::Acquire) && super::lock().holder_end.is_some()) {
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "the bounded holder was never seen writing"
        );
        core::hint::spin_loop();
    }
    if STRAND_LINE.load(Ordering::Relaxed) == 1 {
        let _irq = crate::sync::IrqGuard::new();
        crate::info!("console-sync: logged with interrupts masked during a bounded holder");
    } else {
        crate::info!("console-sync: logged with interrupts enabled during a bounded holder");
    }
    SYNC_PROGRESS.fetch_add(1, Ordering::Relaxed);
}

ktest!(
    fn lines_queued_during_a_bounded_holder_are_written() {
        // A holder with interrupts masked writes only up to its bound; a line queued on another
        // CPU while it writes must still go out with no later line to carry it: one logged with
        // interrupts masked extends the bound, one logged with them enabled waits and writes
        // the rest itself.
        let cpus: Vec<usize> = percpu::online_cpus().map(|c| c.id()).collect();
        if !ASYNC.load(Ordering::Acquire) || cpus.len() < 2 {
            crate::kprint!("  needs asynchronous output and 2 CPUs, skipped\n");
            return;
        }
        synchronously(|cpu| {
            let other = percpu::online_cpus()
                .map(|c| c.id())
                .find(|&c| c != cpu)
                .unwrap();
            for round in [1, 2] {
                STRAND_LINE.store(round, Ordering::Relaxed);
                let logger = crate::sched::spawn_on(other, "ktest-sync-strand", strand_logger)
                    .expect("spawn");
                let holder = crate::sched::spawn_on(cpu, "ktest-sync-bounded", strand_holder)
                    .expect("spawn");
                holder.join();
                logger.join();
                assert!(
                    drained(1000),
                    "a line logged with interrupts {} while a bounded holder wrote was left queued: {}",
                    if round == 1 { "masked" } else { "enabled" },
                    state()
                );
            }
        });
    }
);

// ---- the drain thread's wake-up -------------------------------------------------------------

ktest!(
    fn a_late_transmit_interrupt_does_not_stop_output() {
        // A kernel line logged with interrupts masked kicks the sleeping drain thread through
        // the UART's transmit interrupt. Replays an interleaving: the drain thread was on its
        // way to sleep, finds the line and writes it itself, sleeps; only then is the
        // interrupt delivered (held back here at the interrupt controller; delivery to another
        // vCPU takes time). The next line must still wake the thread.
        if !ASYNC.load(Ordering::Acquire) {
            crate::kprint!("  console output is synchronous here, skipped\n");
            return;
        }
        let Some(intid) = crate::fs::console::uart_intid() else {
            crate::kprint!("  no UART interrupt, skipped\n");
            return;
        };
        assert!(drained(5000), "console never drained");
        crate::sched::sleep(Duration::from_millis(5));
        crate::irq::disable(intid);
        {
            let _irq = crate::sync::IrqGuard::new();
            crate::info!("console-late: line A");
        }
        super::DRAIN.wake_all();
        let a = drained(1000);
        crate::sched::sleep(Duration::from_millis(5));
        let before = state();
        crate::irq::enable(intid);
        crate::sched::sleep(Duration::from_millis(5));
        let after = state();
        {
            let _irq = crate::sync::IrqGuard::new();
            crate::info!("console-late: line B");
        }
        let b = drained(500);
        assert!(a, "line A stayed queued");
        assert!(
            b,
            "line B stayed queued for 500 ms (before the interrupt: {before}; after it: {after}; now: {})",
            state()
        );
        no_masked_writes();
    }
);

// ---- flush and the transmitter's holder -----------------------------------------------------

static HOLDING: AtomicBool = AtomicBool::new(false);
static HELD: crate::sync::SpinLock<([u8; super::FIFO_DEPTH], usize)> =
    crate::sync::SpinLock::new(([0; super::FIFO_DEPTH], 0));

/// Queues `line` and claims the transmitter with its first burst (kept in [`HELD`]).
fn hold(line: &[u8]) -> (super::Pl011, [u8; super::FIFO_DEPTH], usize) {
    let mut buf = [0; super::FIFO_DEPTH];
    let claim = {
        let mut c = super::lock();
        c.push(line, super::TX_RING);
        c.claim(&mut buf, false)
    };
    let super::Claim::Got(uart, n) = claim else {
        panic!("the transmitter was not free")
    };
    *HELD.lock() = (buf, n);
    HOLDING.store(true, Ordering::Release);
    (uart, buf, n)
}

fn held() -> Vec<u8> {
    let h = HELD.lock();
    h.0[..h.1].to_vec()
}

const LIVE: &[u8] = b"console-hold: a live holder's line 0123456789abcdefghijklmnopqrstuvwxyz\n";
const STOPPED: &[u8] =
    b"console-hold: a stopped holder's line 0123456789abcdefghijklmnopqrstuvwxyz\n";

ktest!(
    fn flush_waits_for_a_live_holder() {
        // A holder of the transmitter whose data register write takes long (the host's end of
        // the serial line full, its reader stopped for a while) is alive: a flush (power off)
        // waits for it, and then writes everything out. Taking its burst and sending it again
        // would put those bytes out twice, in the middle of later output; giving up would lose
        // the end of the output (the test runner's verdict, say).
        if !ASYNC.load(Ordering::Acquire) {
            crate::kprint!("  console output is synchronous here, skipped\n");
            return;
        }
        assert!(drained(5000), "console never drained");
        let from = TAP_END.load(Ordering::Acquire);
        HOLDING.store(false, Ordering::Release);
        let holder = crate::sched::spawn("ktest-holder", || {
            let (uart, buf, n) = hold(LIVE);
            let t0 = Instant::now();
            while t0.elapsed() < Duration::from_millis(1500) {
                core::hint::spin_loop();
            }
            uart.write_fifo(&buf[..n]);
            TX_BUSY.store(false, Ordering::Release);
        })
        .expect("spawn");
        while !HOLDING.load(Ordering::Acquire) {
            crate::sched::sleep(Duration::from_millis(1));
        }
        let t0 = Instant::now();
        super::flush();
        let took = t0.elapsed();
        let left = (
            QUEUED.load(Ordering::Acquire),
            TX_BUSY.load(Ordering::Acquire),
        );
        holder.join();
        end_flush();
        let out = tapped(from);
        let burst = held();
        assert_eq!(
            left,
            (0, false),
            "the flush returned after {} ms with output queued or the transmitter held",
            took.as_millis()
        );
        assert_eq!(
            occurrences(&out, &burst),
            1,
            "the holder's burst {:?} went out {} times (the flush took {} us)",
            core::str::from_utf8(&burst),
            occurrences(&out, &burst),
            took.as_micros()
        );
        assert_eq!(
            occurrences(&out, &on_the_wire(LIVE)),
            1,
            "the line went out cut"
        );
        no_masked_writes();
    }
);

const SLOW: &[u8] =
    b"console-hold: a slow holder's line, one burst at a time 0123456789abcdefghijklmnopqrstuvwxyz\n";

ktest!(
    fn a_flush_waits_for_a_holder_that_makes_progress() {
        // The wait for the holder counts from its last progress (a burst taken off the ring),
        // not from the flush's start: a holder whose every write is slow gets the time it
        // needs, however long the whole takes.
        if !ASYNC.load(Ordering::Acquire) {
            crate::kprint!("  console output is synchronous here, skipped\n");
            return;
        }
        assert!(drained(5000), "console never drained");
        let from = TAP_END.load(Ordering::Acquire);
        HOLDING.store(false, Ordering::Release);
        let holder = crate::sched::spawn("ktest-slowholder", || {
            let (uart, mut buf, mut n) = hold(SLOW);
            loop {
                let t0 = Instant::now();
                while t0.elapsed() < Duration::from_millis(150) {
                    core::hint::spin_loop();
                }
                uart.write_fifo(&buf[..n]);
                match super::lock().next_burst(&mut buf) {
                    Some((_, k)) => n = k,
                    None => break,
                }
            }
        })
        .expect("spawn");
        while !HOLDING.load(Ordering::Acquire) {
            crate::sched::sleep(Duration::from_millis(1));
        }
        set_holder_wait(400_000_000);
        let t0 = Instant::now();
        super::flush();
        let took = t0.elapsed();
        set_holder_wait(0);
        let left = (
            QUEUED.load(Ordering::Acquire),
            TX_BUSY.load(Ordering::Acquire),
        );
        holder.join();
        end_flush();
        assert_eq!(
            left,
            (0, false),
            "the flush gave up on a holder making progress after {} ms",
            took.as_millis()
        );
        assert_eq!(
            occurrences(&tapped(from), &on_the_wire(SLOW)),
            1,
            "the slow holder's line did not go out whole, once"
        );
        no_masked_writes();
    }
);

ktest!(
    fn a_flush_gives_a_stopped_holder_a_second_and_a_panic_takes_its_burst() {
        // A holder that never releases the transmitter (a CPU stopped by a panic elsewhere,
        // simulated: the thread exits holding it). A plain flush waits for it, bounded, and
        // never takes its burst; the panic path's flush takes it after a moment and sends it
        // again (it may never have been written), then the rest.
        if !ASYNC.load(Ordering::Acquire) {
            crate::kprint!("  console output is synchronous here, skipped\n");
            return;
        }
        assert!(drained(5000), "console never drained");
        let from = TAP_END.load(Ordering::Acquire);
        crate::sched::spawn("ktest-stopped", || {
            hold(STOPPED);
        })
        .expect("spawn")
        .join();
        let burst = held();
        // A second instead of the real wait (tens of seconds).
        set_holder_wait(1_000_000_000);
        let t0 = Instant::now();
        super::flush();
        let plain = t0.elapsed();
        set_holder_wait(0);
        let stolen = occurrences(&tapped(from), &burst);
        let t0 = Instant::now();
        super::flush_inner(true);
        let panicking = t0.elapsed();
        end_flush();
        let out = tapped(from);
        crate::kprint!(
            "  plain flush gave up after {} ms, the panic flush took {} us\n",
            plain.as_millis(),
            panicking.as_micros()
        );
        assert_eq!(
            stolen, 0,
            "a plain flush took the transmitter from its holder"
        );
        assert!(
            plain >= Duration::from_millis(900) && plain < Duration::from_secs(3),
            "a plain flush waited {} ms for a stopped holder",
            plain.as_millis()
        );
        assert_eq!(
            occurrences(&out, &on_the_wire(STOPPED)),
            1,
            "the stopped holder's line did not go out whole, once"
        );
        no_masked_writes();
    }
);

/// How long a plain flush waits for the transmitter's holder (0: the real wait).
fn set_holder_wait(ns: u64) {
    super::HOLDER_WAIT_TEST.store(ns, Ordering::Relaxed);
}

/// The fill level the writer waiting for room waits for, if one does.
fn waiting_level() -> Option<usize> {
    ((super::ROOM_LEVEL.load(Ordering::Acquire) & super::LEVEL_MASK) as usize).checked_sub(1)
}

/// Wake-ups of writers waiting for room so far.
fn room_wakes() -> u64 {
    super::ROOM_WAKES.load(Ordering::Relaxed)
}

/// Lets the drain thread run again after a test's flush.
fn end_flush() {
    super::FLUSHING.store(false, Ordering::Release);
    super::DRAIN.wake_all();
}
