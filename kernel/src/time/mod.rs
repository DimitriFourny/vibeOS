//! Time: monotonic clock from the ARM generic timer (nanoseconds since kernel entry) and
//! one-shot per-CPU timers ([`timer`]). The kernel is tickless: the hardware timer is only
//! armed for the next timer/time-slice deadline.

pub mod timer;

use core::ops::{Add, Sub};
use core::sync::atomic::{AtomicU64, Ordering};
use core::time::Duration;

use crate::arch::timer as hw;

static FREQ: AtomicU64 = AtomicU64::new(0);
static BOOT_TICKS: AtomicU64 = AtomicU64::new(0);

/// Records the counter frequency and the kernel-entry timestamp (first thing in `kmain`).
pub fn early_init(entry_ticks: u64) {
    FREQ.store(hw::frequency(), Ordering::Relaxed);
    BOOT_TICKS.store(entry_ticks, Ordering::Relaxed);
}

/// Counter frequency in Hz.
pub fn frequency() -> u64 {
    FREQ.load(Ordering::Relaxed)
}

/// Raw counter value.
#[inline]
pub fn ticks() -> u64 {
    hw::counter()
}

#[inline]
pub fn ticks_to_ns(t: u64) -> u64 {
    match FREQ.load(Ordering::Relaxed) {
        0 => 0,
        f => (t as u128 * 1_000_000_000 / f as u128) as u64,
    }
}

/// Rounds up, so a deadline converted to ticks never fires early.
#[inline]
pub fn ns_to_ticks(ns: u64) -> u64 {
    let f = FREQ.load(Ordering::Relaxed) as u128;
    ((ns as u128 * f).div_ceil(1_000_000_000)) as u64
}

/// Nanoseconds since kernel entry.
#[inline]
pub fn now_ns() -> u64 {
    ticks_to_ns(ticks().saturating_sub(BOOT_TICKS.load(Ordering::Relaxed)))
}

/// A point on the monotonic clock (nanoseconds since kernel entry).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Default, Hash)]
pub struct Instant(u64);

impl Instant {
    pub fn now() -> Self {
        Instant(now_ns())
    }

    pub const fn from_nanos(ns: u64) -> Self {
        Instant(ns)
    }

    pub const fn as_nanos(self) -> u64 {
        self.0
    }

    pub fn elapsed(self) -> Duration {
        Instant::now() - self
    }

    /// Absolute counter value at which this instant is reached.
    pub fn to_ticks(self) -> u64 {
        BOOT_TICKS.load(Ordering::Relaxed) + ns_to_ticks(self.0)
    }

    pub fn saturating_duration_since(self, earlier: Instant) -> Duration {
        Duration::from_nanos(self.0.saturating_sub(earlier.0))
    }
}

impl Add<Duration> for Instant {
    type Output = Instant;
    fn add(self, d: Duration) -> Instant {
        Instant(
            self.0
                .saturating_add(d.as_nanos().min(u64::MAX as u128) as u64),
        )
    }
}

impl Sub<Instant> for Instant {
    type Output = Duration;
    fn sub(self, earlier: Instant) -> Duration {
        self.saturating_duration_since(earlier)
    }
}
