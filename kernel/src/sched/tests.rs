//! Scheduler self-tests for placement, balancing and migration. They run on any number of
//! CPUs; on a uniprocessor the expectations become those of one CPU (no stealing, no IPIs).
//! Bounds are loose enough for TCG on a busy host; the measured values are printed.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::hint::spin_loop;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;

use super::{JoinHandle, State};
use crate::sync::{Mutex, Semaphore, SpinLock, WaitQueue};
use crate::time::Instant;
use crate::{kprint, ktest, percpu, sched};

fn ncpu() -> usize {
    percpu::online_count().max(1)
}

/// CPU-bound threads that spin until dropped.
struct Spinners {
    stop: Arc<AtomicBool>,
    hs: Vec<JoinHandle>,
}

impl Spinners {
    fn start(n: usize) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let hs = (0..n)
            .map(|_| {
                let stop = stop.clone();
                sched::spawn("spin", move || {
                    while !stop.load(Ordering::Relaxed) {
                        spin_loop();
                    }
                })
                .expect("spawn")
            })
            .collect();
        Self { stop, hs }
    }

    fn cpu_ns(&self) -> Vec<u64> {
        self.hs.iter().map(|h| h.thread().cpu_time_ns()).collect()
    }
}

impl Drop for Spinners {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for h in self.hs.drain(..) {
            h.join();
        }
    }
}

fn idle_ns() -> Vec<u64> {
    percpu::online_cpus()
        .map(|c| sched::cpu_stats(c.id()).idle_ns)
        .collect()
}

/// Per-thread CPU share (percent of the window), the per-CPU idle share and the window, after
/// letting placement and balancing settle.
fn shares(sp: &Spinners, settle: Duration, window: Duration) -> (Vec<u64>, Vec<u64>, u64) {
    sched::sleep(settle);
    let (a, ia, t0) = (sp.cpu_ns(), idle_ns(), Instant::now());
    sched::sleep(window);
    let (b, ib) = (sp.cpu_ns(), idle_ns());
    let w = t0.elapsed().as_nanos() as u64;
    let pct = |x: &u64, y: &u64| (y - x) * 100 / w;
    let threads = a.iter().zip(&b).map(|(x, y)| pct(x, y)).collect();
    let idle = ia.iter().zip(&ib).map(|(x, y)| pct(x, y)).collect();
    (threads, idle, w)
}

ktest!(
    fn spreads_cpu_bound_threads() {
        let n = ncpu();
        let sp = Spinners::start(n);
        let (sh, idle, _) = shares(&sp, Duration::from_millis(60), Duration::from_millis(200));
        drop(sp);
        kprint!("  {} spinners on {} CPUs: share {:?} %, idle {:?} %\n", n, n, sh, idle);
        for (i, s) in sh.iter().enumerate() {
            assert!(*s >= 85, "spinner {i} got only {s}% of a CPU: {sh:?}");
        }
        for (i, s) in idle.iter().enumerate() {
            assert!(*s <= 15, "cpu{i} idled {s}% with a spinner per CPU: {idle:?}");
        }
    }
);

ktest!(
    fn overcommitted_threads_share_fairly() {
        let n = ncpu();
        let sp = Spinners::start(2 * n);
        let (sh, _, _) = shares(&sp, Duration::from_millis(60), Duration::from_millis(300));
        drop(sp);
        kprint!("  {} spinners on {} CPUs: share {:?} %\n", 2 * n, n, sh);
        for (i, s) in sh.iter().enumerate() {
            assert!(
                (30..=70).contains(s),
                "spinner {i} got {s}% instead of ~50%: {sh:?}"
            );
        }
        let total: u64 = sh.iter().sum();
        assert!(
            total >= 85 * n as u64,
            "only {total}% of {n} CPUs used: {sh:?}"
        );
    }
);

// Wakes a thread whose CPU is taken by a pinned spinner: it must run soon (elsewhere when
// another CPU idles).
ktest!(
    fn woken_thread_runs_promptly_elsewhere() {
        const ROUNDS: usize = 20;
        let sem = Arc::new(Semaphore::new(0));
        let posted = Arc::new(AtomicU64::new(0));
        let lat = Arc::new(AtomicU64::new(0));
        let ran_on = Arc::new(AtomicUsize::new(usize::MAX));
        let done = Arc::new(Semaphore::new(0));
        let (s2, p2, l2, r2, d2) = (
            sem.clone(),
            posted.clone(),
            lat.clone(),
            ran_on.clone(),
            done.clone(),
        );
        let t = sched::spawn("wakee", move || {
            for _ in 0..ROUNDS {
                s2.acquire();
                l2.store(
                    Instant::now().as_nanos() - p2.load(Ordering::Acquire),
                    Ordering::Relaxed,
                );
                let _irq = crate::sync::IrqGuard::new();
                r2.store(percpu::id(), Ordering::Relaxed);
                drop(_irq);
                // A long burst: not a request/reply partner, placement must not keep it close.
                let t0 = Instant::now();
                while t0.elapsed() < Duration::from_micros(300) {
                    spin_loop();
                }
                d2.release();
            }
        })
        .expect("spawn");
        let (mut moved, mut worst) = (0, 0);
        for round in 0..ROUNDS {
            while t.thread().state() != State::Blocked {
                sched::sleep(Duration::from_micros(100));
            }
            let c = t.thread().cpu();
            let stop = Arc::new(AtomicBool::new(false));
            let st = stop.clone();
            let hog = sched::spawn_on(c, "hog", move || {
                while !st.load(Ordering::Relaxed) {
                    spin_loop();
                }
            })
            .expect("spawn_on");
            sched::sleep(Duration::from_millis(2));
            posted.store(Instant::now().as_nanos(), Ordering::Release);
            sem.release();
            done.acquire();
            stop.store(true, Ordering::Relaxed);
            hog.join();
            let l = lat.load(Ordering::Relaxed);
            worst = worst.max(l);
            if ran_on.load(Ordering::Relaxed) != c {
                moved += 1;
            }
            assert!(
                l < 20_000_000,
                "round {round}: woken thread waited {} us",
                l / 1000
            );
        }
        t.join();
        kprint!(
            "  wakee left its busy CPU in {}/{} rounds, worst wake latency {} us\n",
            moved,
            ROUNDS,
            worst / 1000
        );
        // Three CPUs guarantee one is idle (hog, this thread, a free one).
        if ncpu() >= 3 {
            assert!(moved == ROUNDS, "wakee stayed behind the hog: {moved}/{ROUNDS}");
        }
    }
);

ktest!(
    fn pinned_threads_never_move() {
        let n = ncpu();
        let sp = Spinners::start(2 * n);
        let bad = Arc::new(AtomicUsize::new(0));
        let hs: Vec<_> = (0..n)
            .map(|c| {
                let bad = bad.clone();
                sched::spawn_on(c, "pinned", move || {
                    for i in 0..90u32 {
                        if percpu::id() != c {
                            bad.fetch_add(1, Ordering::Relaxed);
                        }
                        match i % 3 {
                            0 => sched::yield_now(),
                            1 => sched::sleep(Duration::from_micros(200)),
                            _ => {
                                let t0 = Instant::now();
                                while t0.elapsed() < Duration::from_micros(100) {
                                    spin_loop();
                                }
                            }
                        }
                    }
                })
                .expect("spawn_on")
            })
            .collect();
        for h in hs {
            assert!(h.thread().is_pinned());
            h.join();
        }
        drop(sp);
        assert_eq!(bad.load(Ordering::Relaxed), 0, "a pinned thread ran elsewhere");
    }
);

/// Rotates a pinned hog over the CPUs so free threads keep being pushed, stolen and placed
/// elsewhere while the closure runs.
fn with_bouncer(f: impl FnOnce()) -> u64 {
    let migrations = || -> u64 {
        percpu::online_cpus()
            .map(|c| sched::cpu_stats(c.id()).migrations)
            .sum()
    };
    let m0 = migrations();
    let stop = Arc::new(AtomicBool::new(false));
    let st = stop.clone();
    let bouncer = sched::spawn("bouncer", move || {
        let mut k = 0;
        while !st.load(Ordering::Relaxed) {
            let c = k % ncpu();
            k += 1;
            let st2 = Arc::new(AtomicBool::new(false));
            let s3 = st2.clone();
            let h = sched::spawn_on(c, "bhog", move || {
                while !s3.load(Ordering::Relaxed) {
                    spin_loop();
                }
            })
            .expect("spawn_on");
            sched::sleep(Duration::from_millis(3));
            st2.store(true, Ordering::Relaxed);
            h.join();
        }
    })
    .expect("spawn");
    f();
    stop.store(true, Ordering::Relaxed);
    bouncer.join();
    migrations() - m0
}

ktest!(
    fn sync_primitives_under_migration() {
        const THREADS: usize = 6;
        const ITERS: usize = 3000;
        let moved = with_bouncer(|| {
            let m = Arc::new(Mutex::new(0usize));
            let wq = Arc::new(WaitQueue::new());
            let turn = Arc::new(AtomicUsize::new(0));
            let mut hs: Vec<_> = (0..THREADS)
                .map(|_| {
                    let m = m.clone();
                    sched::spawn("mtx", move || {
                        for i in 0..ITERS {
                            let mut g = m.lock();
                            let v = *g;
                            if i % 128 == 0 {
                                sched::yield_now();
                            }
                            *g = v + 1;
                        }
                    })
                    .expect("spawn")
                })
                .collect();
            // Two threads alternating through a wait queue (ping-pong).
            for me in 0..2 {
                let (wq, turn) = (wq.clone(), turn.clone());
                hs.push(
                    sched::spawn("pp", move || {
                        for _ in 0..ITERS {
                            wq.wait_until(|| turn.load(Ordering::Acquire) % 2 == me);
                            turn.fetch_add(1, Ordering::AcqRel);
                            wq.wake_all();
                        }
                    })
                    .expect("spawn"),
                );
            }
            for h in hs {
                h.join();
            }
            assert_eq!(*m.lock(), THREADS * ITERS);
            assert_eq!(turn.load(Ordering::Relaxed), 2 * ITERS);
        });
        kprint!("  {} migrations during the run\n", moved);
    }
);

ktest!(
    fn timers_fire_on_time_for_moving_threads() {
        const N: usize = 100;
        let n = ncpu();
        let sp = Spinners::start(2 * n);
        let samples = Arc::new(SpinLock::new(Vec::with_capacity(N)));
        let seen = Arc::new(AtomicU64::new(0));
        let (s2, out) = (seen.clone(), samples.clone());
        let moved = with_bouncer(|| {
            let h = sched::spawn("sleeper", move || {
                for _ in 0..N {
                    let d = Instant::now() + Duration::from_millis(1);
                    sched::sleep_until(d);
                    let l = Instant::now().as_nanos() - d.as_nanos();
                    out.lock().push(l);
                    let _irq = crate::sync::IrqGuard::new();
                    s2.fetch_or(1 << percpu::id(), Ordering::Relaxed);
                }
            })
            .expect("spawn");
            h.join();
        });
        drop(sp);
        let mut late = core::mem::take(&mut *samples.lock());
        late.sort_unstable();
        let (med, p99, max) = (late[N / 2], late[N * 99 / 100], late[N - 1]);
        kprint!(
            "  sleeps with {} spinners: late median {} us, p99 {} us, max {} us; CPUs {:#b}, {} migrations\n",
            2 * n,
            med / 1000,
            p99 / 1000,
            max / 1000,
            seen.load(Ordering::Relaxed),
            moved
        );
        assert!(p99 < 15_000_000, "sleeper woke {} us late (p99)", p99 / 1000);
    }
);

ktest!(
    fn exit_while_being_moved() {
        let before = {
            churn_waves();
            sched::sleep(Duration::from_millis(2));
            crate::test::free_bytes_exact()
        };
        let moved = with_bouncer(churn_waves);
        sched::sleep(Duration::from_millis(2));
        let after = crate::test::free_bytes_exact();
        kprint!(
            "  {} migrations, free bytes {} -> {}\n",
            moved,
            before,
            after
        );
        assert!(
            after + 8 * 4096 >= before,
            "threads leaked frames: {before} -> {after}"
        );
    }
);

/// Waves of short threads that yield, sleep and exit while queues are unbalanced.
fn churn_waves() {
    let count = Arc::new(AtomicUsize::new(0));
    for _ in 0..4 {
        let hs: Vec<_> = (0..48)
            .map(|i| {
                let c = count.clone();
                sched::spawn("churn", move || {
                    for k in 0..(i % 5) {
                        if k % 2 == 0 {
                            sched::yield_now();
                        } else {
                            sched::sleep(Duration::from_micros(50));
                        }
                    }
                    c.fetch_add(1, Ordering::Relaxed);
                })
                .expect("spawn")
            })
            .collect();
        for h in hs {
            h.join();
        }
    }
    assert_eq!(count.load(Ordering::Relaxed), 4 * 48);
}

ktest!(
    fn cpu_time_monotonic_and_bounded() {
        let n = ncpu();
        let sp = Spinners::start(n + 1);
        let (i0, c0, t0) = (idle_ns(), sp.cpu_ns(), Instant::now());
        // Sample one moving thread's CPU time from here: it must never go backwards.
        let watched = sp.hs[0].thread().clone();
        let moved = with_bouncer(|| {
            let mut last = 0;
            let end = Instant::now() + Duration::from_millis(150);
            while Instant::now() < end {
                let v = watched.cpu_time_ns();
                assert!(v >= last, "cpu time went backwards: {last} -> {v}");
                last = v;
                if v.is_multiple_of(7) {
                    sched::yield_now();
                }
            }
        });
        let (i1, c1) = (idle_ns(), sp.cpu_ns());
        let wall = t0.elapsed().as_nanos() as u64;
        drop(sp);
        let used: u64 = c0.iter().zip(&c1).map(|(a, b)| b - a).sum::<u64>()
            + i0.iter().zip(&i1).map(|(a, b)| b - a).sum::<u64>();
        kprint!(
            "  spinners + idle: {} ms of {} CPU-ms ({} migrations)\n",
            used / 1_000_000,
            wall * n as u64 / 1_000_000,
            moved
        );
        // Other threads (this one, the bouncer) ran too: the sum may only fall short.
        assert!(
            used <= wall * n as u64 + 1_000_000,
            "accounted {used} ns of {wall} ns x {n} CPUs"
        );
    }
);

// The coordinator's trace: a 1 ms periodic sleeper woken by its timer behind CPU-bound
// threads used to wait for the running hog's whole 10 ms slice. A woken sleeper now has at most
// `SLEEPER_BONUS` of credit and preempts a hog that is `WAKE_GRANULARITY` ahead of it, so it
// runs within microseconds; the hogs still get the CPUs (the credit is bounded, debt is kept).
// Two spinners per CPU (1, 4 and 8 CPUs: whatever this boot has).
ktest!(
    fn periodic_sleeper_not_delayed_by_spinners() {
        const N: usize = 200;
        /// Worst lateness allowed: half a slice (measured: a few us on HVF, < 1 ms on TCG).
        const BOUND_NS: u64 = 5_000_000;
        let n = ncpu();
        let sp = Spinners::start(2 * n);
        sched::sleep(Duration::from_millis(30));
        let (c0, t0) = (sp.cpu_ns(), Instant::now());
        let samples = Arc::new(SpinLock::new(Vec::with_capacity(N)));
        let out = samples.clone();
        sched::spawn("sleeper", move || {
            for _ in 0..N {
                let d = Instant::now() + Duration::from_millis(1);
                sched::sleep_until(d);
                let l = Instant::now().as_nanos() - d.as_nanos();
                out.lock().push(l);
            }
        })
        .expect("spawn")
        .join();
        let (c1, wall) = (sp.cpu_ns(), t0.elapsed().as_nanos() as u64);
        drop(sp);
        let mut late = core::mem::take(&mut *samples.lock());
        late.sort_unstable();
        let (med, p99, max) = (late[N / 2], late[N * 99 / 100], late[N - 1]);
        let spun: u64 = c0.iter().zip(&c1).map(|(a, b)| b - a).sum();
        let share = spun * 100 / (wall * n as u64);
        kprint!(
            "  1 ms sleeper vs {} spinners on {} CPUs: late median {} us, p99 {} us, max {} us; spinners got {}% of the CPUs\n",
            2 * n,
            n,
            med / 1000,
            p99 / 1000,
            max / 1000,
            share
        );
        assert!(max < BOUND_NS, "sleeper woke {} us late", max / 1000);
        assert!(share >= 90, "spinners got only {share}% of the CPUs");
    }
);
