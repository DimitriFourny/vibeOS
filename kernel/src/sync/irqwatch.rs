//! Self-test builds only: how long sections opened by [`SpinLock::lock`] or [`IrqGuard`] keep
//! IRQs masked, from the mask to the restore that re-enables them (time spent spinning for the
//! lock included). Each such guard carries a [`Mark`] (when and where it masked); nothing per
//! CPU, so a section that ends any other way (a guard forgotten across a context switch, an
//! exception return) simply is not measured. Not covered either: sections opened with a raw
//! `cpu::irq_save` (the scheduler's own) and interrupt handlers.
//!
//! The test runner arms it with a bound: a longer section panics at its end, naming where it
//! began, so the suite fails on the code that delays interrupts (and with them every timer and
//! wakeup on that CPU). Sections over [`REPORT_NS`] are logged even under the bound, and the
//! runner prints the longest.
//!
//! The bound is generous (10 ms on HVF, 25 ms under TCG): the guest cannot tell its own work
//! from time the host takes, so a host stall (QEMU's thread descheduled, a device exit that takes
//! milliseconds on a loaded host) counts as masked time; a tight bound would fail healthy runs.
//! It catches work that grows without limit; the tight checks of particular paths live in
//! dedicated tests that repeat a measurement before failing (`test::irqoff`).
//!
//! [`SpinLock::lock`]: super::SpinLock::lock
//! [`IrqGuard`]: super::IrqGuard

use core::panic::Location;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use crate::time;

/// Sections longer than this are logged once armed.
pub const REPORT_NS: u64 = 1_000_000;

/// Armed bound in nanoseconds; 0: not armed (boot, before the self-tests start).
static BOUND_NS: AtomicU64 = AtomicU64::new(0);
/// Sections longer than this are looked at even when they are not the longest yet: the lesser
/// of the bound and [`REPORT_NS`] once armed.
static CHECK_NS: AtomicU64 = AtomicU64::new(u64::MAX);
/// No section is measured while set (see [`pause`]).
static PAUSED: AtomicBool = AtomicBool::new(false);
/// Longest section since the last [`take_worst`] (a test's own window), and where it began.
static PERIOD: Worst = Worst::new();
/// Longest section since [`arm`] (the whole run).
static RUN: Worst = Worst::new();

struct Worst {
    ns: AtomicU64,
    at: AtomicUsize,
}

impl Worst {
    const fn new() -> Self {
        Worst {
            ns: AtomicU64::new(0),
            at: AtomicUsize::new(0),
        }
    }

    fn update(&self, ns: u64, at: &'static Location<'static>) {
        // Racing CPUs may pair a figure with the other's place; the panic in `record` names
        // its own.
        if self.ns.fetch_max(ns, Ordering::Relaxed) < ns {
            self.at
                .store(at as *const Location<'static> as usize, Ordering::Relaxed);
        }
    }

    fn get(&self, reset: bool) -> (u64, Option<&'static Location<'static>>) {
        let (at, ns) = if reset {
            (
                self.at.swap(0, Ordering::Relaxed),
                self.ns.swap(0, Ordering::Relaxed),
            )
        } else {
            (
                self.at.load(Ordering::Relaxed),
                self.ns.load(Ordering::Relaxed),
            )
        };
        // SAFETY: only `update` stores here, the address of a `'static` `Location`.
        let at = (at != 0).then(|| unsafe { &*(at as *const Location<'static>) });
        (ns, at)
    }
}

/// When and where a section masked IRQs.
#[derive(Clone, Copy)]
pub struct Mark {
    ticks: u64,
    at: &'static Location<'static>,
}

impl Mark {
    #[inline]
    #[track_caller]
    pub fn now() -> Self {
        Mark {
            ticks: time::ticks(),
            at: Location::caller(),
        }
    }
}

/// The section begun at `mark` ends now (IRQs still masked, about to be re-enabled).
#[inline]
pub fn ended(mark: Mark) {
    if PAUSED.load(Ordering::Relaxed) {
        return;
    }
    let ns = time::ticks_to_ns(time::ticks().saturating_sub(mark.ticks));
    if ns > PERIOD.ns.load(Ordering::Relaxed) || ns > CHECK_NS.load(Ordering::Relaxed) {
        record(ns, mark.at);
    }
}

#[cold]
fn record(ns: u64, at: &'static Location<'static>) {
    PERIOD.update(ns, at);
    RUN.update(ns, at);
    let bound = BOUND_NS.load(Ordering::Relaxed);
    if bound == 0 || ns <= REPORT_NS.min(bound) {
        return;
    }
    let (file, line) = (at.file(), at.line());
    if ns > bound {
        panic!(
            "IRQs masked for {} us from {file}:{line} (bound {} us)",
            ns / 1000,
            bound / 1000
        );
    }
    crate::warn!(
        "irqwatch: IRQs masked for {} us from {file}:{line}",
        ns / 1000
    );
}

/// Fails the run on any later section longer than `bound_ns` (> 0); starts the run's record
/// ([`worst`]) and a new period for [`take_worst`].
pub fn arm(bound_ns: u64) {
    BOUND_NS.store(bound_ns, Ordering::Relaxed);
    CHECK_NS.store(bound_ns.min(REPORT_NS), Ordering::Relaxed);
    RUN.get(true);
    PERIOD.get(true);
}

/// Stops (or resumes) measuring, on every CPU: for a test that masks IRQs at length on purpose.
pub fn pause(paused: bool) {
    PAUSED.store(paused, Ordering::Relaxed);
}

pub fn bound_ns() -> u64 {
    BOUND_NS.load(Ordering::Relaxed)
}

/// The longest section since the previous call (0 and `None` if none was measured), and
/// where it began; starts a new period.
pub fn take_worst() -> (u64, Option<&'static Location<'static>>) {
    PERIOD.get(true)
}

/// The longest section since [`arm`], and where it began.
pub fn worst() -> (u64, Option<&'static Location<'static>>) {
    RUN.get(false)
}
