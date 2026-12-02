//! Synchronisation primitives.
//!
//! * [`SpinLock`] — IRQ-safe ticket lock, for short critical sections (usable from IRQs).
//! * [`WaitQueue`] — the blocking building block: block / wake_one / wake_all, with timeouts.
//! * [`Mutex`] — sleeping mutex for long critical sections (thread context only).
//! * [`Semaphore`], [`Event`] — counting semaphore and manual-reset event.
//! * [`Once`] — write-once global.
//! * [`IrqGuard`] — mask local IRQs for a scope.

pub mod event;
pub mod irq;
#[cfg(feature = "selftest")]
pub mod irqwatch;
pub mod mutex;
pub mod once;
pub mod semaphore;
pub mod spinlock;
pub mod waitqueue;

#[allow(unused_imports)] // used by self-tests only, for now
pub use event::Event;
pub use irq::IrqGuard;
#[allow(unused_imports)]
pub use mutex::{Mutex, MutexGuard};
pub use once::Once;
pub use semaphore::Semaphore;
pub use spinlock::{SpinLock, SpinLockGuard};
pub use waitqueue::WaitQueue;
