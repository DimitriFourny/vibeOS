//! Interrupt latency of kernel work that grows with user memory.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;

use crate::object::vmo::Vmo;
use crate::sched;
use crate::sync::irqwatch;
use crate::time::Instant;
use crate::{kprint, ktest};

/// Commits every page of a fresh anonymous VMO of `mib` MiB and drops it, while a sleeper on the
/// same CPU wakes every millisecond. Returns (drop time, longest IRQ-masked section during the
/// drop, the sleeper's worst lateness), in ns.
fn drop_vmo(mib: usize) -> (u64, u64, u64) {
    let vmo = Vmo::new_anon(mib << 20).expect("vmo");
    for i in 0..vmo.pages() {
        vmo.page(i).expect("commit");
    }
    let stop = Arc::new(AtomicBool::new(false));
    let late = Arc::new(AtomicU64::new(0));
    let (s, l) = (stop.clone(), late.clone());
    let cpu = crate::percpu::id();
    let sleeper = sched::spawn_on(cpu, "irqoff-sleeper", move || {
        while !s.load(Ordering::Relaxed) {
            let d = Instant::now() + Duration::from_millis(1);
            sched::sleep_until(d);
            l.fetch_max(Instant::now().as_nanos() - d.as_nanos(), Ordering::Relaxed);
        }
    })
    .expect("spawn");
    sched::sleep(Duration::from_millis(3));
    late.store(0, Ordering::Relaxed);
    irqwatch::take_worst();
    let t0 = Instant::now();
    drop(vmo);
    let took = t0.elapsed().as_nanos() as u64;
    let (masked, _) = irqwatch::take_worst();
    // One more period, so a wakeup the drop held back is counted.
    sched::sleep(Duration::from_millis(2));
    stop.store(true, Ordering::Relaxed);
    sleeper.join();
    (took, masked, late.load(Ordering::Relaxed))
}

// Dropping a VMO frees all its frames: that used to run under the VMO's page lock, so with
// interrupts masked for the whole tree (32-48 ms for an OOM-killed process's heap under TCG; every
// timer and wakeup on that CPU waited). The frames now go back in bounded batches with
// interrupts open in between: the longest masked section does not grow with the VMO.
ktest!(
    fn vmo_drop_keeps_interrupts_open() {
        /// Longest masked section allowed during a drop, whatever its size (any CPU's): a batch
        /// of frees takes a few us on HVF, tens under TCG. Freeing the whole tree under the lock
        /// took 25 ns a page on HVF (1.6 ms for 256 MiB), 280-360 ns under TCG (19-24 ms).
        const BOUND_NS: u64 = 500_000;
        /// As in `sched::tests::periodic_sleeper_not_delayed_by_spinners`.
        const LATE_NS: u64 = 5_000_000;
        sched::spawn_on(crate::percpu::id(), "irqoff", || {
            let (mut worst, mut late_worst) = (0, 0);
            for mib in [4, 64, 256] {
                let (took, masked, late) = drop_vmo(mib);
                kprint!(
                    "  drop of a {} MiB VMO ({} pages): {} us, IRQs masked at most {} us, 1 ms sleeper {} us late\n",
                    mib,
                    mib << 8,
                    took / 1000,
                    masked / 1000,
                    late / 1000
                );
                worst = worst.max(masked);
                late_worst = late_worst.max(late);
            }
            assert!(
                worst < BOUND_NS,
                "dropping a VMO masked IRQs for {} us",
                worst / 1000
            );
            assert!(
                late_worst < LATE_NS,
                "a sleeper woke {} us late during a VMO drop",
                late_worst / 1000
            );
        })
        .expect("spawn")
        .join();
    }
);
