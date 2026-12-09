//! Scheduler self-tests for placement, balancing and migration. They run on any number of
//! CPUs; on a uniprocessor the expectations become those of one CPU (no stealing, no IPIs).
//! Functional checks (who runs where, ordering, fairness in relative terms) are hard failures
//! everywhere. Absolute latency and utilisation bounds are performance checks: they hold on
//! HVF/KVM, and under TCG (where the host's own load is part of every measurement) they are
//! widened by [`perf_ns`] / [`perf_pct`]. The measured values are always printed.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::hint::spin_loop;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;

use super::{JoinHandle, State, Thread};
use crate::arch::cpu;
use crate::sync::{Mutex, Semaphore, SpinLock, WaitQueue, irq as irqctl};
use crate::time::{self, Instant, timer};
use crate::{kprint, ktest, percpu, sched};

fn ncpu() -> usize {
    percpu::online_count().max(1)
}

/// A latency bound in ns for a performance check: `accel` on HVF/KVM, three times that under
/// TCG, where a loaded host stalls the vCPU threads for milliseconds at a time. Only for
/// bounds that are about speed; tests whose bound encodes a fixed structural delay (such as
/// a 15 ms spin in `second_woken_thread_preempts_once_due`) keep their fixed figure, which a
/// misordering exceeds (in every sample, hence the lower quartile under TCG).
fn perf_ns(accel: u64) -> u64 {
    if crate::test::emulated() {
        accel * 3
    } else {
        accel
    }
}

/// The figure a latency check compares with its bound: the worst sample on HVF/KVM; the lower
/// quartile under TCG, where several samples can include a stall of the host (measured: median
/// 248 us, max 23 ms in one run; 2 of 4 samples over 10 ms in another) while a scheduling
/// regression, which delays every wake-up behind a hog, still moves the lower quartile. `sorted` is ascending.
fn latency_figure(sorted: &[u64]) -> u64 {
    if crate::test::emulated() {
        sorted[sorted.len() / 4]
    } else {
        sorted[sorted.len() - 1]
    }
}

/// A utilisation bound in percent for a performance check: `accel` on HVF/KVM, `tcg` under
/// TCG. `tcg` must stay clear of what a functional failure gives (two spinners on one CPU
/// get 50 % each, a CPU left idle shows 100 % idle).
fn perf_pct(accel: u64, tcg: u64) -> u64 {
    if crate::test::emulated() { tcg } else { accel }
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
            assert!(
                *s >= perf_pct(85, 70),
                "spinner {i} got only {s}% of a CPU: {sh:?}"
            );
        }
        for (i, s) in idle.iter().enumerate() {
            assert!(
                *s <= 100 - perf_pct(85, 70),
                "cpu{i} idled {s}% with a spinner per CPU: {idle:?}"
            );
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
            total >= perf_pct(85, 70) * n as u64,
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
                l < perf_ns(20_000_000),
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
        let fig = latency_figure(&late);
        assert!(fig < 15_000_000, "sleeper woke {} us late", fig / 1000);
    }
);

ktest!(
    fn exit_while_being_moved() {
        let before = {
            churn_waves();
            crate::test::settled_free_bytes()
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
        crate::test::expect_free_back(before, 8 * 4096, "threads exiting while moved");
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
        let fig = latency_figure(&late);
        assert!(fig < BOUND_NS, "sleeper woke {} us late", fig / 1000);
        assert!(
            share >= perf_pct(90, 70),
            "spinners got only {share}% of the CPUs"
        );
    }
);

/// Virtual runtimes (us above the queue's clock) set up by [`sleep_behind_hogs`].
#[derive(Clone, Copy)]
struct Layout {
    p: u64,
    q: u64,
    me: u64,
}

/// Runs on the spinners' CPU with `p` and `q` queued there: arms a wake-up `d` from now, sets
/// the virtual runtimes of `p`, `q` and the running thread to `at` above the queue's clock (`p`
/// lowest, so it runs when we block), then sleeps. Returns how late the wake-up ran. IRQs stay
/// masked from arming to blocking, so nothing reorders the queue in between (a raw `irq_save`,
/// not an `IrqGuard`: the sleep is not an IRQ-off section).
fn sleep_behind_hogs(p: &Thread, q: &Thread, at: Layout, d: Duration) -> u64 {
    let saved = cpu::irq_save();
    let me = sched::current();
    let deadline = Instant::now() + d;
    let id = timer::add_wake(deadline, me.clone());
    {
        let s = &percpu::this().sched;
        let mut rq = s.rq.lock_irqs_off();
        let base = s.min_vruntime.load(Ordering::Relaxed);
        let us = |x: u64| base + time::ns_to_ticks(x * 1000);
        let p = rq.take(p).expect("P queued on this CPU");
        let q = rq.take(q).expect("Q queued on this CPU");
        p.vruntime.store(us(at.p), Ordering::Relaxed);
        q.vruntime.store(us(at.q), Ordering::Relaxed);
        me.vruntime.store(us(at.me), Ordering::Relaxed);
        rq.insert(p);
        rq.insert(q);
    }
    while Instant::now() < deadline {
        sched::block();
    }
    irqctl::restore(saved);
    timer::cancel(id);
    Instant::now().as_nanos() - deadline.as_nanos()
}

/// Fresh threads, one per round, each doing one timed sleep of `d` behind two pinned hogs P and
/// Q laid out as `at` on the last CPU; returns how late each woke.
fn fresh_sleepers_behind_hogs(at: Layout, d: Duration) -> (usize, Vec<u64>) {
    const ROUNDS: usize = 5;
    let c = percpu::online_cpus().last().expect("a CPU").id();
    let stop = Arc::new(AtomicBool::new(false));
    let hog = |name| {
        let st = stop.clone();
        sched::spawn_on(c, name, move || {
            while !st.load(Ordering::Relaxed) {
                spin_loop();
            }
        })
        .expect("spawn_on")
    };
    let (p, q) = (hog("P"), hog("Q"));
    let mut late = Vec::with_capacity(ROUNDS);
    for _ in 0..ROUNDS {
        let out = Arc::new(AtomicU64::new(0));
        let (o, pt, qt) = (out.clone(), p.thread().clone(), q.thread().clone());
        sched::spawn_on(c, "fresh", move || {
            o.store(sleep_behind_hogs(&pt, &qt, at, d), Ordering::Relaxed);
        })
        .expect("spawn_on")
        .join();
        late.push(out.load(Ordering::Relaxed));
    }
    stop.store(true, Ordering::Relaxed);
    p.join();
    q.join();
    (c, late)
}

/// Worst lateness allowed in the two tests below. Measured: a few us on HVF (plus the 0.9 ms
/// the second one has to wait); under TCG the host's timer slack, up to half of each delay on
/// macOS, makes it 1 to 2 ms.
const WOKEN_BOUND_NS: u64 = 5_000_000;

// The timed wake-up of a fresh thread behind two hogs, built directly on one CPU: P runs (its
// slice just begun), Q waits level with the queue's clock, the thread is barely above Q (a new
// thread after its first steps). Two ms into P's slice the thread is more than
// `WAKE_GRANULARITY` behind P, so the wake-up preempts P; the CPU must go to the woken thread.
// It used to go to the queue's front, Q, which took a fresh slice that the woken thread waited
// out (10 ms; 15 ms under TCG on a macOS host).
ktest!(
    fn wake_preemption_runs_the_woken_thread() {
        let at = Layout {
            p: 0,
            q: 10,
            me: 20,
        };
        let (c, late) = fresh_sleepers_behind_hogs(at, Duration::from_millis(2));
        let mut sorted = late.clone();
        sorted.sort_unstable();
        let worst = latency_figure(&sorted);
        kprint!(
            "  woken thread level with the waiting hog on cpu{}: late {:?} us\n",
            c,
            late.iter().map(|l| l / 1000).collect::<Vec<_>>()
        );
        assert!(
            worst < WOKEN_BOUND_NS,
            "woken thread ran {} us late behind a hog",
            worst / 1000
        );
    }
);

// As above, but the woken thread is not yet `WAKE_GRANULARITY` behind the running hog when
// its timer fires (it slept 1 ms, 0.9 ms above P's start; Q is far above): it must preempt P
// once it is, 0.9 ms later, not wait for the rest of P's slice (9 ms) as it used to.
ktest!(
    fn woken_thread_preempts_once_due() {
        let at = Layout {
            p: 0,
            q: 5000,
            me: 900,
        };
        let (c, late) = fresh_sleepers_behind_hogs(at, Duration::from_millis(1));
        let mut sorted = late.clone();
        sorted.sort_unstable();
        let worst = latency_figure(&sorted);
        kprint!(
            "  woken thread not yet due to preempt on cpu{}: late {:?} us\n",
            c,
            late.iter().map(|l| l / 1000).collect::<Vec<_>>()
        );
        assert!(
            worst < WOKEN_BOUND_NS,
            "woken thread ran {} us late behind a hog",
            worst / 1000
        );
    }
);

/// A spinner pinned to `c` until `stop`.
fn pinned_hog(c: usize, name: &str, stop: &Arc<AtomicBool>) -> JoinHandle {
    let st = stop.clone();
    sched::spawn_on(c, name, move || {
        while !st.load(Ordering::Relaxed) {
            spin_loop();
        }
    })
    .expect("spawn_on")
}

/// A thread pinned to `c` that stays blocked until `go` is set and it is woken, then runs `f`.
fn gated(c: usize, go: &Arc<AtomicBool>, f: impl FnOnce() + Send + 'static) -> JoinHandle {
    let g = go.clone();
    sched::spawn_on(c, "gated", move || {
        while !g.load(Ordering::Acquire) {
            sched::block();
        }
        f();
    })
    .expect("spawn_on")
}

fn wait_blocked(ts: &[&Arc<Thread>]) {
    for t in ts {
        while t.state() != State::Blocked {
            sched::sleep(Duration::from_micros(200));
        }
    }
}

/// Runs `f` on the calling thread with this CPU's run queue locked and IRQs masked, passing the
/// queue and a function turning us above the queue's clock into a virtual runtime; `queued`
/// threads are taken out first and put back after (their order follows their new runtimes).
fn with_queue(queued: &[&Arc<Thread>], f: impl FnOnce(&dyn Fn(u64) -> u64)) {
    let s = &percpu::this().sched;
    let mut rq = s.rq.lock_irqs_off();
    let base = s.min_vruntime.load(Ordering::Relaxed);
    let taken: Vec<_> = queued
        .iter()
        .map(|t| rq.take(Arc::as_ptr(t)).expect("queued on this CPU"))
        .collect();
    f(&|us| base + time::ns_to_ticks(us * 1000));
    for t in taken {
        rq.insert(t);
    }
}

// The lowest queued thread L (at the queue's clock) behind a chain of woken threads 15 ms
// above it, built directly on one CPU: the running thread is 40 ms up, so the first woken
// thread is due against it, and each next one (woken 1.5 ms after the previous starts) is due
// against the previous. A due woken thread may go first only within `WAKE_GRANULARITY` of the
// lowest: L must run at the first wake-up. When any due woken thread went first, L waited for
// the whole chain (about 17 ms here; 75 ms in a longer variant).
ktest!(
    fn woken_threads_far_above_do_not_delay_the_lowest() {
        const K: usize = 8;
        let tcg = crate::test::emulated();
        let bound_ns = perf_ns(10_000_000);
        let step_us: u64 = if tcg { 5_000 } else { 1_500 };
        let spin_ns: u64 = if tcg { 15_000_000 } else { 5_000_000 };
        let ctl_timeout_ms: u64 = if tcg { 200 } else { 100 };
        let c = percpu::online_cpus().last().expect("a CPU").id();
        let mut waits = Vec::new();
        for _ in 0..3 {
            let stop = Arc::new(AtomicBool::new(false));
            let (setup, first) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
            let (st, su, fi) = (stop.clone(), setup.clone(), first.clone());
            let l = sched::spawn_on(c, "L", move || {
                while !st.load(Ordering::Relaxed) {
                    let s = su.load(Ordering::Acquire);
                    if s != 0 && fi.load(Ordering::Relaxed) == 0 {
                        fi.store(Instant::now().as_nanos(), Ordering::Relaxed);
                    }
                    spin_loop();
                }
            })
            .expect("spawn_on");
            // Worker i wakes worker i + 1 by a timer `step_us` after it starts, then spins for
            // `spin_ns` of its own CPU time (or until stopped).
            let go = Arc::new(AtomicBool::new(false));
            let chain: Arc<SpinLock<Vec<Arc<Thread>>>> = Arc::new(SpinLock::new(Vec::new()));
            let ws: Vec<_> = (0..K)
                .map(|i| {
                    let (ch, st) = (chain.clone(), stop.clone());
                    gated(c, &go, move || {
                        if let Some(n) = ch.lock().get(i + 1).cloned() {
                            timer::add_wake(Instant::now() + Duration::from_micros(step_us), n);
                        }
                        let me = sched::current();
                        let t0 = me.cpu_time_ns();
                        while me.cpu_time_ns() - t0 < spin_ns && !st.load(Ordering::Relaxed) {
                            spin_loop();
                        }
                    })
                })
                .collect();
            *chain.lock() = ws.iter().map(|w| w.thread().clone()).collect();
            let wts: Vec<_> = ws.iter().map(|w| w.thread().clone()).collect();
            wait_blocked(&wts.iter().collect::<Vec<_>>());
            let (lt, go2, su2, fi2) =
                (l.thread().clone(), go.clone(), setup.clone(), first.clone());
            sched::spawn_on(c, "ctl", move || {
                sched::sleep(Duration::from_millis(1));
                let saved = cpu::irq_save();
                let me = sched::current();
                with_queue(&[&lt], |us| {
                    lt.vruntime.store(us(0), Ordering::Relaxed);
                    for w in &wts {
                        w.vruntime.store(us(15_000), Ordering::Relaxed);
                    }
                    me.vruntime.store(us(40_000), Ordering::Relaxed);
                });
                go2.store(true, Ordering::Release);
                let now = Instant::now();
                timer::add_wake(now + Duration::from_millis(2), wts[0].clone());
                su2.store(now.as_nanos(), Ordering::Release);
                irqctl::restore(saved);
                let t0 = Instant::now();
                while fi2.load(Ordering::Relaxed) == 0
                    && t0.elapsed() < Duration::from_millis(ctl_timeout_ms)
                {
                    spin_loop();
                }
            })
            .expect("spawn_on")
            .join();
            stop.store(true, Ordering::Relaxed);
            for w in ws {
                w.join();
            }
            l.join();
            waits.push(
                first
                    .load(Ordering::Relaxed)
                    .saturating_sub(setup.load(Ordering::Relaxed)),
            );
        }
        kprint!(
            "  lowest thread behind a chain of woken threads on cpu{}: waited {:?} us\n",
            c,
            waits.iter().map(|w| w / 1000).collect::<Vec<_>>()
        );
        let mut sorted = waits.clone();
        sorted.sort_unstable();
        let worst = latency_figure(&sorted);
        assert!(
            worst < bound_ns,
            "the lowest thread waited {} us",
            worst / 1000
        );
    }
);

// Two woken threads on one CPU, built directly: P runs at the queue's clock, Q waits far
// above; A wakes 0.5 ms short of preempting P and then spins 15 ms; B wakes 0.2 ms after A,
// 0.4 ms above it. A becomes the CPU's buddy; B must get its own deadline once A runs (it is
// due when A is `WAKE_GRANULARITY` ahead of it, about 1.7 ms after B's wake-up; 3.4 to 4.9 ms
// under TCG). It used to wait for all of A's spin.
ktest!(
    fn second_woken_thread_preempts_once_due() {
        let c = percpu::online_cpus().last().expect("a CPU").id();
        let stop = Arc::new(AtomicBool::new(false));
        let (p, q) = (pinned_hog(c, "P", &stop), pinned_hog(c, "Q", &stop));
        let mut late = Vec::new();
        for _ in 0..4 {
            let go = Arc::new(AtomicBool::new(false));
            let a = gated(c, &go, || {
                let t0 = Instant::now();
                while t0.elapsed() < Duration::from_millis(15) {
                    spin_loop();
                }
            });
            wait_blocked(&[a.thread()]);
            let out = Arc::new(AtomicU64::new(0));
            let (o, pt, qt, at) = (
                out.clone(),
                p.thread().clone(),
                q.thread().clone(),
                a.thread().clone(),
            );
            let go2 = go.clone();
            sched::spawn_on(c, "B", move || {
                let saved = cpu::irq_save();
                let me = sched::current();
                let da = Instant::now() + Duration::from_millis(1);
                let db = da + Duration::from_micros(200);
                let ida = timer::add_wake(da, at.clone());
                let idb = timer::add_wake(db, me.clone());
                with_queue(&[&pt, &qt], |us| {
                    pt.vruntime.store(us(0), Ordering::Relaxed);
                    qt.vruntime.store(us(5000), Ordering::Relaxed);
                    at.vruntime.store(us(500), Ordering::Relaxed);
                    me.vruntime.store(us(900), Ordering::Relaxed);
                });
                go2.store(true, Ordering::Release);
                while Instant::now() < db {
                    sched::block();
                }
                irqctl::restore(saved);
                timer::cancel(ida);
                timer::cancel(idb);
                o.store(Instant::now().as_nanos() - db.as_nanos(), Ordering::Relaxed);
            })
            .expect("spawn_on")
            .join();
            a.join();
            late.push(out.load(Ordering::Relaxed));
        }
        stop.store(true, Ordering::Relaxed);
        p.join();
        q.join();
        kprint!(
            "  second woken thread on cpu{}: late {:?} us\n",
            c,
            late.iter().map(|l| l / 1000).collect::<Vec<_>>()
        );
        let mut sorted = late.clone();
        sorted.sort_unstable();
        let worst = latency_figure(&sorted);
        assert!(
            worst < 8_000_000,
            "second woken thread ran {} us late",
            worst / 1000
        );
    }
);

// A woken thread W that is not due yet must not jump the queue when the running thread blocks:
// built directly on one CPU, L waits at the queue's clock, W wakes 5 ms above it, level with
// the running thread R (W would be due 1 ms later), and R blocks right after W's wake-up. L
// must run, until W is due against it (L 6 ms ahead of where it was); W must not run first.
// (Under TCG the host's timer slack can make W due by its wake-up; then it is the rule that a
// due woken thread goes first only within `WAKE_GRANULARITY` of the lowest that holds it back.)
ktest!(
    fn undue_woken_thread_waits_when_the_running_one_blocks() {
        let c = percpu::online_cpus().last().expect("a CPU").id();
        let mut ran = Vec::new();
        for _ in 0..3 {
            let stop = Arc::new(AtomicBool::new(false));
            let l = pinned_hog(c, "L", &stop);
            let (l0, l_at_w) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
            let go = Arc::new(AtomicBool::new(false));
            let (lt, law) = (l.thread().clone(), l_at_w.clone());
            let w = gated(c, &go, move || {
                law.store(lt.cpu_time_ns(), Ordering::Relaxed);
            });
            wait_blocked(&[w.thread()]);
            let (lt, wt, go2, l02) = (
                l.thread().clone(),
                w.thread().clone(),
                go.clone(),
                l0.clone(),
            );
            sched::spawn_on(c, "R", move || {
                let saved = cpu::irq_save();
                let me = sched::current();
                with_queue(&[&lt], |us| {
                    lt.vruntime.store(us(0), Ordering::Relaxed);
                    wt.vruntime.store(us(5000), Ordering::Relaxed);
                    me.vruntime.store(us(5000), Ordering::Relaxed);
                });
                go2.store(true, Ordering::Release);
                let id = timer::add_wake(Instant::now() + Duration::from_micros(100), wt.clone());
                l02.store(lt.cpu_time_ns(), Ordering::Relaxed);
                irqctl::restore(saved);
                let t0 = Instant::now();
                while wt.state() == State::Blocked && t0.elapsed() < Duration::from_millis(50) {
                    spin_loop();
                }
                timer::cancel(id);
                sched::sleep(Duration::from_millis(30));
            })
            .expect("spawn_on")
            .join();
            w.join();
            stop.store(true, Ordering::Relaxed);
            l.join();
            ran.push(
                l_at_w
                    .load(Ordering::Relaxed)
                    .saturating_sub(l0.load(Ordering::Relaxed)),
            );
        }
        kprint!(
            "  lowest thread ran {:?} us before an undue woken thread on cpu{}\n",
            ran.iter().map(|r| r / 1000).collect::<Vec<_>>(),
            c
        );
        let least = ran.iter().copied().min().unwrap_or(0);
        assert!(
            least >= 3_000_000,
            "the undue woken thread went first ({} us)",
            least / 1000
        );
    }
);
