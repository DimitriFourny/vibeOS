//! Counting semaphore.

use core::sync::atomic::{AtomicIsize, Ordering};
use core::time::Duration;

use crate::sync::WaitQueue;

pub struct Semaphore {
    count: AtomicIsize,
    waiters: WaitQueue,
}

impl Semaphore {
    pub const fn new(initial: isize) -> Self {
        Self {
            count: AtomicIsize::new(initial),
            waiters: WaitQueue::new(),
        }
    }

    /// Takes one unit, blocking while none is available.
    pub fn acquire(&self) {
        if !self.try_acquire() {
            self.waiters.wait_until(|| self.try_acquire());
        }
    }

    /// Takes one unit, giving up after `timeout`. Returns whether a unit was taken.
    pub fn acquire_timeout(&self, timeout: Duration) -> bool {
        self.try_acquire() || self.waiters.wait_timeout(|| self.try_acquire(), timeout)
    }

    pub fn try_acquire(&self) -> bool {
        let mut cur = self.count.load(Ordering::Relaxed);
        while cur > 0 {
            match self.count.compare_exchange_weak(
                cur,
                cur - 1,
                Ordering::Acquire,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(v) => cur = v,
            }
        }
        false
    }

    /// Returns one unit and wakes a waiter. Safe to call from IRQ handlers.
    pub fn release(&self) {
        self.count.fetch_add(1, Ordering::Release);
        self.waiters.wake_one();
    }

    pub fn count(&self) -> isize {
        self.count.load(Ordering::Relaxed)
    }
}
