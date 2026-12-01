//! Synchronisation primitive self-tests (contention across threads and CPUs).

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;

use crate::ktest;
use crate::sched;
use crate::sync::{Event, Mutex, Semaphore, SpinLock, WaitQueue};

ktest!(
    fn mutex_contention() {
        const THREADS: usize = 6;
        const ITERS: usize = 2000;
        let m = Arc::new(Mutex::new(0usize));
        let hs: Vec<_> = (0..THREADS)
            .map(|_| {
                let m = m.clone();
                sched::spawn("mutex", move || {
                    for i in 0..ITERS {
                        let mut g = m.lock();
                        let v = *g;
                        if i % 64 == 0 {
                            // Hold the lock across a context switch to force real contention.
                            sched::yield_now();
                        }
                        *g = v + 1;
                    }
                })
                .expect("spawn")
            })
            .collect();
        for h in hs {
            h.join();
        }
        assert_eq!(*m.lock(), THREADS * ITERS);
    }
);

ktest!(
    fn spinlock_contention() {
        const THREADS: usize = 4;
        const ITERS: usize = 20_000;
        let l = Arc::new(SpinLock::new(0usize));
        let hs: Vec<_> = (0..THREADS)
            .map(|_| {
                let l = l.clone();
                sched::spawn("spin", move || {
                    for _ in 0..ITERS {
                        *l.lock() += 1;
                    }
                })
                .expect("spawn")
            })
            .collect();
        for h in hs {
            h.join();
        }
        assert_eq!(*l.lock(), THREADS * ITERS);
    }
);

ktest!(
    fn semaphore_producer_consumer() {
        const ITEMS: usize = 3000;
        let q = Arc::new((SpinLock::new(VecDeque::new()), Semaphore::new(0)));
        let consumers: Vec<_> = (0..3)
            .map(|_| {
                let q = q.clone();
                sched::spawn("consumer", move || {
                    let mut sum = 0usize;
                    loop {
                        q.1.acquire();
                        let item =
                            q.0.lock()
                                .pop_front()
                                .expect("semaphore count without item");
                        if item == usize::MAX {
                            break;
                        }
                        sum += item;
                    }
                    sched::exit(sum as i64)
                })
                .expect("spawn")
            })
            .collect();
        for i in 0..ITEMS {
            q.0.lock().push_back(i);
            q.1.release();
            if i % 256 == 0 {
                sched::yield_now();
            }
        }
        for _ in 0..3 {
            q.0.lock().push_back(usize::MAX);
            q.1.release();
        }
        let total: i64 = consumers.into_iter().map(|h| h.join()).sum();
        assert_eq!(total as usize, ITEMS * (ITEMS - 1) / 2);
    }
);

ktest!(
    fn event_wakes_all() {
        let ev = Arc::new(Event::new());
        let woke = Arc::new(AtomicUsize::new(0));
        let hs: Vec<_> = (0..5)
            .map(|_| {
                let (ev, woke) = (ev.clone(), woke.clone());
                sched::spawn("ev", move || {
                    ev.wait();
                    woke.fetch_add(1, Ordering::Relaxed);
                })
                .expect("spawn")
            })
            .collect();
        sched::sleep(Duration::from_millis(3));
        assert_eq!(woke.load(Ordering::Relaxed), 0);
        ev.set();
        for h in hs {
            h.join();
        }
        assert_eq!(woke.load(Ordering::Relaxed), 5);
        assert!(ev.wait_timeout(Duration::from_millis(1)));
        ev.reset();
        assert!(!ev.wait_timeout(Duration::from_millis(2)));
    }
);

ktest!(
    fn waitqueue_condvar_handoff() {
        // Ping-pong a token between threads through a spinlock-protected state + wait queue.
        const ROUNDS: usize = 500;
        let shared = Arc::new((SpinLock::new(0usize), WaitQueue::new()));
        let players: Vec<_> = (0..2)
            .map(|me| {
                let s = shared.clone();
                sched::spawn("pingpong", move || {
                    for _ in 0..ROUNDS {
                        let mut g = s.0.lock();
                        while *g % 2 != me {
                            g = s.1.wait_locked(g);
                        }
                        *g += 1;
                        drop(g);
                        s.1.wake_all();
                    }
                })
                .expect("spawn")
            })
            .collect();
        for p in players {
            p.join();
        }
        assert_eq!(*shared.0.lock(), 2 * ROUNDS);
    }
);
