//! Clock and timer self-tests.

use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;

use crate::sched;
use crate::sync::WaitQueue;
use crate::time::{Instant, timer};
use crate::{kprint, ktest};

ktest!(
    fn clock_monotonic() {
        let mut last = Instant::now();
        for _ in 0..10_000 {
            let n = Instant::now();
            assert!(n >= last, "clock went backwards");
            last = n;
        }
    }
);

ktest!(
    fn sleep_accuracy_10ms() {
        let mut worst = Duration::ZERO;
        for _ in 0..5 {
            let t = Instant::now();
            sched::sleep(Duration::from_millis(10));
            let e = t.elapsed();
            assert!(
                e >= Duration::from_millis(10),
                "slept only {} us",
                e.as_micros()
            );
            // Generous upper bound: on macOS hosts QEMU's own sleeps (WFI under HVF, every timer
            // under TCG) are subject to host timer coalescing, typically +50%.
            assert!(
                e < Duration::from_millis(40),
                "slept {} us for a 10 ms sleep",
                e.as_micros()
            );
            worst = worst.max(e);
        }
        kprint!("  sleep(10ms): worst {} us\n", worst.as_micros());
    }
);

static ORDER: AtomicUsize = AtomicUsize::new(0);
static FIRED: [AtomicUsize; 4] = [const { AtomicUsize::new(0) }; 4];

fn record(slot: usize) {
    FIRED[slot].store(ORDER.fetch_add(1, Ordering::AcqRel) + 1, Ordering::Release);
}

ktest!(
    fn timers_fire_in_order() {
        ORDER.store(0, Ordering::Relaxed);
        for f in &FIRED {
            f.store(0, Ordering::Relaxed);
        }
        let now = Instant::now();
        // Armed out of order; slot i should fire i-th. 10x margins prevent QEMU TCG host
        // scheduling stalls (>3 ms) from firing `cancelled` before `timer::cancel` runs.
        for (slot, ms) in [(2usize, 60u64), (0, 20), (3, 80), (1, 40)] {
            timer::add(
                now + Duration::from_millis(ms),
                timer::TimerAction::Call(record, slot),
            );
        }
        let cancelled = timer::add(
            now + Duration::from_millis(30),
            timer::TimerAction::Call(|_| panic!("cancelled timer fired"), 0),
        );
        assert!(timer::cancel(cancelled));
        sched::sleep(Duration::from_millis(100));
        for (i, f) in FIRED.iter().enumerate() {
            assert_eq!(
                f.load(Ordering::Acquire),
                i + 1,
                "timer {i} fired out of order"
            );
        }
    }
);

ktest!(
    fn waitqueue_timeout() {
        let wq = WaitQueue::new();
        let t = Instant::now();
        assert!(!wq.wait_timeout(|| false, Duration::from_millis(5)));
        assert!(t.elapsed() >= Duration::from_millis(5));
        assert!(wq.wait_timeout(|| true, Duration::from_millis(5)));
    }
);
