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
//! The bound is generous (10 ms on HVF, 15 ms under TCG): the guest cannot tell its own work
//! from time the host takes, so a host stall (QEMU's thread descheduled, a device exit that takes
//! milliseconds on a loaded host) counts as masked time; a tight bound would fail healthy runs.
//! It catches work that grows without limit; the tight checks of particular paths live in
//! dedicated tests that repeat a measurement before failing (`test::irqoff`).
//!
//! Cost: self-test builds are what every benchmark measures, so a section pays only what it
//! must. A guard opened with IRQs already masked (nested) reads nothing; one that masks them
//! reads the counter once, and its end reads it again and compares the ticks with one threshold.
//! Everything else (maxima, the bound, logging) runs only past that threshold. Measured on HVF
//! release (`channel_rtt_same_cpu` / `futex_handoff`): 974 / 226 ns without the watchdog; with
//! ISB-ordered counter reads in every guard and a conversion to nanoseconds (a 128-bit division)
//! per section, 1402 / 391 ns, of which the division was about 70 / 15 ns and the ISBs nearly all
//! the rest; carrying the `Mark` and `#[track_caller]`'s `Location` costs nothing measurable.
//! Unordered reads, as here, cost nothing measurable either.
//!
//! [`SpinLock::lock`]: super::SpinLock::lock
//! [`IrqGuard`]: super::IrqGuard

use core::arch::asm;
use core::panic::Location;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use crate::time;

/// Sections longer than this are logged once armed.
pub const REPORT_NS: u64 = 1_000_000;

/// Armed bound in nanoseconds; 0: not armed (boot, before the self-tests start).
static BOUND_NS: AtomicU64 = AtomicU64::new(0);
/// Sections longer than this many ticks must be looked at even when they are not the longest
/// yet: the lesser of the bound and [`REPORT_NS`] once armed.
static CHECK_TICKS: AtomicU64 = AtomicU64::new(u64::MAX);
/// No section is measured while set (see [`pause`]).
static PAUSED: AtomicBool = AtomicBool::new(false);
/// The one figure a section's end compares with, in ticks: the lesser of [`CHECK_TICKS`] and
/// the period's longest so far, or `u64::MAX` while paused. Kept up to date by the rare paths
/// that change any of them ([`relimit`]).
static LIMIT_TICKS: AtomicU64 = AtomicU64::new(0);
/// The period's longest section in ticks (its nanoseconds and place are in [`PERIOD`]).
static PERIOD_TICKS: AtomicU64 = AtomicU64::new(0);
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

/// The virtual counter, unordered: no ISB, unlike `time::ticks` (which keeps the read from moving
/// across the code it times). Here it may drift by a few instructions, nothing at the scale of a
/// bound in milliseconds, and an ISB per guard was most of the watchdog's cost.
#[inline(always)]
fn counter() -> u64 {
    let v: u64;
    // SAFETY: reading CNTVCT_EL0 has no side effects (EL1 always may).
    unsafe { asm!("mrs {0}, cntvct_el0", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

/// When and where a section masked IRQs.
#[derive(Clone, Copy)]
pub struct Mark {
    ticks: u64,
    at: &'static Location<'static>,
}

impl Mark {
    /// `masks`: this guard masked IRQs (they were enabled): only such a section is measured,
    /// so only it reads the counter.
    #[inline]
    #[track_caller]
    pub fn now(masks: bool) -> Self {
        Mark {
            ticks: if masks { counter() } else { 0 },
            at: Location::caller(),
        }
    }
}

/// The section begun at `mark` (one that masked IRQs) ends now: IRQs still masked, about to be
/// re-enabled.
#[inline]
pub fn ended(mark: Mark) {
    let t = counter().wrapping_sub(mark.ticks);
    if t > LIMIT_TICKS.load(Ordering::Relaxed) {
        record(t, mark.at);
    }
}

/// Recomputes [`LIMIT_TICKS`] after any of its inputs changed.
fn relimit() {
    let limit = if PAUSED.load(Ordering::Relaxed) {
        u64::MAX
    } else {
        CHECK_TICKS
            .load(Ordering::Relaxed)
            .min(PERIOD_TICKS.load(Ordering::Relaxed))
    };
    LIMIT_TICKS.store(limit, Ordering::Relaxed);
}

#[cold]
fn record(ticks: u64, at: &'static Location<'static>) {
    // Paused between the threshold's load and here.
    if PAUSED.load(Ordering::Relaxed) {
        return;
    }
    let ns = time::ticks_to_ns(ticks);
    if PERIOD_TICKS.fetch_max(ticks, Ordering::Relaxed) < ticks {
        relimit();
    }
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
    CHECK_TICKS.store(
        time::ns_to_ticks(bound_ns.min(REPORT_NS)),
        Ordering::Relaxed,
    );
    RUN.get(true);
    take_worst();
}

/// Stops (or resumes) measuring, on every CPU: for a test that masks IRQs at length on purpose.
/// Paused, a section still reads the counter twice and compares, but never records.
pub fn pause(paused: bool) {
    PAUSED.store(paused, Ordering::Relaxed);
    relimit();
}

pub fn bound_ns() -> u64 {
    BOUND_NS.load(Ordering::Relaxed)
}

/// The longest section since the previous call (0 and `None` if none was measured), and
/// where it began; starts a new period.
pub fn take_worst() -> (u64, Option<&'static Location<'static>>) {
    PERIOD_TICKS.store(0, Ordering::Relaxed);
    relimit();
    PERIOD.get(true)
}

/// The longest section since [`arm`], and where it began.
pub fn worst() -> (u64, Option<&'static Location<'static>>) {
    RUN.get(false)
}
