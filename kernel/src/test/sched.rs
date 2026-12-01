//! Scheduler self-tests.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;

use crate::mm::frame;
use crate::sched::{self, State};
use crate::time::Instant;
use crate::{kprint, ktest, percpu};

ktest!(
    fn thread_join_exit_code() {
        let h = sched::spawn("t-exit", || sched::exit(42)).expect("spawn");
        assert_eq!(h.join(), 42);
        let h = sched::spawn("t-ret", || {}).expect("spawn");
        assert_eq!(h.join(), 0);
        // Join after the thread is long gone.
        let h = sched::spawn("t-late", || sched::exit(7)).expect("spawn");
        sched::sleep(Duration::from_millis(2));
        assert!(h.thread().has_exited());
        assert_eq!(h.thread().state(), State::Exited);
        assert_eq!(h.join(), 7);
    }
);

fn churn(n: usize) {
    let count = Arc::new(AtomicUsize::new(0));
    let handles: Vec<_> = (0..n)
        .map(|_| {
            let c = count.clone();
            sched::spawn("churn", move || {
                c.fetch_add(1, Ordering::Relaxed);
                sched::yield_now();
            })
            .expect("spawn")
        })
        .collect();
    for h in handles {
        h.join();
    }
    assert_eq!(count.load(Ordering::Relaxed), n);
}

ktest!(
    fn thread_churn_no_leak() {
        churn(64);
        sched::sleep(Duration::from_millis(1));
        let after_first = frame::stats().free_pages;
        churn(64);
        sched::sleep(Duration::from_millis(1));
        let after_second = frame::stats().free_pages;
        assert!(
            after_second + 2 >= after_first,
            "thread churn leaks frames: {after_first} -> {after_second} free pages"
        );
    }
);

ktest!(
    fn preemption_busy_threads() {
        static STOP: AtomicBool = AtomicBool::new(false);
        static COUNTS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
        STOP.store(false, Ordering::Relaxed);
        // Both on this CPU: neither yields, so only timer preemption lets both (and us) run.
        let cpu = percpu::id();
        let spin = |i: usize| {
            move || {
                while !STOP.load(Ordering::Relaxed) {
                    COUNTS[i].fetch_add(1, Ordering::Relaxed);
                }
            }
        };
        let a = sched::spawn_on(cpu, "busy0", spin(0)).expect("spawn");
        let b = sched::spawn_on(cpu, "busy1", spin(1)).expect("spawn");
        sched::sleep(Duration::from_millis(30));
        let (a1, b1) = (
            COUNTS[0].load(Ordering::Relaxed),
            COUNTS[1].load(Ordering::Relaxed),
        );
        let t = Instant::now();
        sched::sleep(Duration::from_millis(50));
        let woke_late = t.elapsed();
        let (a2, b2) = (
            COUNTS[0].load(Ordering::Relaxed),
            COUNTS[1].load(Ordering::Relaxed),
        );
        STOP.store(true, Ordering::Relaxed);
        a.join();
        b.join();
        assert!(
            a2 > a1 && b2 > b1,
            "a busy thread starved: {a1}->{a2}, {b1}->{b2}"
        );
        // The sleeper must not wait for busy threads to give up the CPU voluntarily.
        assert!(
            woke_late < Duration::from_millis(50 + 25),
            "sleeper delayed to {} us",
            woke_late.as_micros()
        );
        kprint!("  busy counts in 50 ms: {} / {}\n", a2 - a1, b2 - b1);
    }
);

ktest!(
    fn spawn_on_every_cpu() {
        let n = percpu::online_count();
        let hits = Arc::new(AtomicUsize::new(0));
        let hs: Vec<_> = percpu::online_cpus()
            .map(|c| {
                let id = c.id();
                let hits = hits.clone();
                sched::spawn_on(id, "percpu", move || {
                    assert_eq!(percpu::id(), id, "thread ran on the wrong CPU");
                    hits.fetch_add(1, Ordering::Relaxed);
                })
                .expect("spawn_on")
            })
            .collect();
        for h in hs {
            h.join();
        }
        assert_eq!(hits.load(Ordering::Relaxed), n);
    }
);

ktest!(
    fn cross_cpu_wake_storm() {
        use crate::sync::{Event, Semaphore};
        const ROUNDS: usize = 3000;
        let n = percpu::online_count();
        // Ping-pong a token between two CPUs (same CPU when uniprocessor).
        let sems = Arc::new((Semaphore::new(0), Semaphore::new(0)));
        let s1 = sems.clone();
        let ping = sched::spawn_on(0, "ping", move || {
            for _ in 0..ROUNDS {
                s1.0.release();
                s1.1.acquire();
            }
        })
        .expect("spawn");
        let s2 = sems.clone();
        let pong = sched::spawn_on(1 % n, "pong", move || {
            for _ in 0..ROUNDS {
                s2.0.acquire();
                s2.1.release();
            }
        })
        .expect("spawn");
        // Timed waiters on every CPU racing their timeouts against a toggling event.
        static DONE: AtomicBool = AtomicBool::new(false);
        DONE.store(false, Ordering::Relaxed);
        let ev = Arc::new(Event::new());
        let outcomes = Arc::new((AtomicUsize::new(0), AtomicUsize::new(0)));
        let waiters: Vec<_> = (0..2 * n)
            .map(|i| {
                let (ev, out) = (ev.clone(), outcomes.clone());
                sched::spawn_on(i % n, "racer", move || {
                    for k in 0..200 {
                        let d = Duration::from_micros(100 + (k * 37 % 400) as u64);
                        if ev.wait_timeout(d) {
                            out.0.fetch_add(1, Ordering::Relaxed)
                        } else {
                            out.1.fetch_add(1, Ordering::Relaxed)
                        };
                    }
                })
                .expect("spawn")
            })
            .collect();
        let ev2 = ev.clone();
        let toggler = sched::spawn("toggler", move || {
            while !DONE.load(Ordering::Relaxed) {
                ev2.set();
                sched::yield_now();
                ev2.reset();
                sched::sleep(Duration::from_micros(150));
            }
        })
        .expect("spawn");
        ping.join();
        pong.join();
        for w in waiters {
            w.join();
        }
        DONE.store(true, Ordering::Relaxed);
        toggler.join();
        let (hit, timeout) = (
            outcomes.0.load(Ordering::Relaxed),
            outcomes.1.load(Ordering::Relaxed),
        );
        assert_eq!(hit + timeout, 2 * n * 200);
        kprint!(
            "  {} CPUs: {} ping-pongs, timed waits {} signalled / {} timed out\n",
            n,
            ROUNDS,
            hit,
            timeout
        );
    }
);
