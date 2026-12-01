//! A FIFO (ticket) sleeping mutex.
//!
//! A disk filesystem is one big lock held for one operation at a time (vibe-fs is not
//! internally synchronized and sleeps on device I/O under it). The plain [`crate::sync::Mutex`]
//! lets the releasing thread barge back in, so a process streaming writes in a loop could
//! starve everyone else. Tickets hand the lock over in arrival order: a waiter is delayed by
//! at most one operation of each thread queued ahead of it.
//!
//! Thread context only (never from IRQ handlers). Waiting is not interruptible: a ticket,
//! once taken, is always served.

use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicU64, Ordering};

use crate::sync::WaitQueue;

pub struct FairMutex<T> {
    next: AtomicU64,
    serving: AtomicU64,
    waiters: WaitQueue,
    data: UnsafeCell<T>,
}

// SAFETY: access to `data` is serialised by the ticket protocol (only the holder of the
// ticket equal to `serving` touches it).
unsafe impl<T: Send> Sync for FairMutex<T> {}
// SAFETY: moving the mutex moves the value.
unsafe impl<T: Send> Send for FairMutex<T> {}

pub struct FairGuard<'a, T> {
    m: &'a FairMutex<T>,
}

impl<T> FairMutex<T> {
    pub const fn new(value: T) -> Self {
        Self {
            next: AtomicU64::new(0),
            serving: AtomicU64::new(0),
            waiters: WaitQueue::new(),
            data: UnsafeCell::new(value),
        }
    }

    pub fn lock(&self) -> FairGuard<'_, T> {
        let t = self.next.fetch_add(1, Ordering::Relaxed);
        if self.serving.load(Ordering::Acquire) != t {
            self.waiters
                .wait_until(|| self.serving.load(Ordering::Acquire) == t);
        }
        FairGuard { m: self }
    }

    /// Threads holding or waiting for the lock.
    pub fn queued(&self) -> u64 {
        self.next
            .load(Ordering::Relaxed)
            .wrapping_sub(self.serving.load(Ordering::Relaxed))
    }
}

impl<T> Deref for FairGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: the guard proves we hold the current ticket.
        unsafe { &*self.m.data.get() }
    }
}

impl<T> DerefMut for FairGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the guard proves we hold the current ticket.
        unsafe { &mut *self.m.data.get() }
    }
}

impl<T> Drop for FairGuard<'_, T> {
    fn drop(&mut self) {
        self.m.serving.fetch_add(1, Ordering::Release);
        // Every waiter re-checks its own ticket; only the next one proceeds. Waiters are the
        // few threads using the filesystem concurrently, so waking all of them is cheap.
        self.m.waiters.wake_all();
    }
}
