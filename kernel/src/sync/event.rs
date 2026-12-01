//! Manual-reset event: once `set`, every waiter (current and future) passes until `reset`.

use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;

use crate::sync::WaitQueue;

pub struct Event {
    flag: AtomicBool,
    waiters: WaitQueue,
}

impl Default for Event {
    fn default() -> Self {
        Self::new()
    }
}

impl Event {
    pub const fn new() -> Self {
        Self {
            flag: AtomicBool::new(false),
            waiters: WaitQueue::new(),
        }
    }

    /// Signals the event and wakes all waiters. Safe to call from IRQ handlers.
    pub fn set(&self) {
        self.flag.store(true, Ordering::Release);
        self.waiters.wake_all();
    }

    pub fn reset(&self) {
        self.flag.store(false, Ordering::Release);
    }

    pub fn is_set(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }

    pub fn wait(&self) {
        self.waiters.wait_until(|| self.is_set());
    }

    /// Returns `false` on timeout.
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        self.waiters.wait_timeout(|| self.is_set(), timeout)
    }
}
