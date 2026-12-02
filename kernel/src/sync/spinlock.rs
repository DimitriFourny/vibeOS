//! IRQ-safe ticket spinlock.
//!
//! `lock()` masks IRQs on the local CPU for the lifetime of the guard, so a lock may be shared
//! between thread and interrupt context without deadlocking. Re-enabling IRQs on guard drop is
//! a preemption point (see [`crate::sync::irq::restore`]).

use core::cell::UnsafeCell;
use core::fmt;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicU32, Ordering};

use crate::arch::cpu;
use crate::sync::irq::{self, Mark};

pub struct SpinLock<T: ?Sized> {
    next: AtomicU32,
    serving: AtomicU32,
    data: UnsafeCell<T>,
}

// SAFETY: the lock serialises all access to `data`; `T: Send` is enough because only one CPU
// touches the value at a time.
unsafe impl<T: ?Sized + Send> Sync for SpinLock<T> {}
// SAFETY: moving the lock moves the value; same requirement as `T`.
unsafe impl<T: ?Sized + Send> Send for SpinLock<T> {}

pub struct SpinLockGuard<'a, T: ?Sized> {
    lock: &'a SpinLock<T>,
    /// Saved DAIF to restore on drop (and when IRQs were masked); `None` when the caller
    /// manages IRQ state itself.
    irq: Option<(u64, Mark)>,
}

impl<T> SpinLock<T> {
    pub const fn new(value: T) -> Self {
        Self {
            next: AtomicU32::new(0),
            serving: AtomicU32::new(0),
            data: UnsafeCell::new(value),
        }
    }

    pub fn into_inner(self) -> T {
        self.data.into_inner()
    }

    /// The value, through exclusive access to the lock (no locking needed).
    pub fn get_mut(&mut self) -> &mut T {
        self.data.get_mut()
    }
}

impl<T: ?Sized> SpinLock<T> {
    /// Acquires the lock with local IRQs masked until the guard is dropped.
    #[inline]
    #[cfg_attr(feature = "selftest", track_caller)]
    pub fn lock(&self) -> SpinLockGuard<'_, T> {
        let saved = cpu::irq_save();
        let mark = Mark::now(saved);
        self.acquire();
        SpinLockGuard {
            lock: self,
            irq: Some((saved, mark)),
        }
    }

    /// Acquires the lock without touching the IRQ mask. The caller must already run with IRQs
    /// masked (IRQ handlers, the scheduler), otherwise an interrupt taking the same lock on this
    /// CPU deadlocks.
    #[inline]
    pub fn lock_irqs_off(&self) -> SpinLockGuard<'_, T> {
        debug_assert!(!cpu::irqs_enabled());
        self.acquire();
        SpinLockGuard {
            lock: self,
            irq: None,
        }
    }

    #[cfg_attr(feature = "selftest", track_caller)]
    pub fn try_lock(&self) -> Option<SpinLockGuard<'_, T>> {
        let saved = cpu::irq_save();
        let mark = Mark::now(saved);
        let ticket = self.serving.load(Ordering::Relaxed);
        if self
            .next
            .compare_exchange(
                ticket,
                ticket.wrapping_add(1),
                Ordering::Acquire,
                Ordering::Relaxed,
            )
            .is_ok()
        {
            Some(SpinLockGuard {
                lock: self,
                irq: Some((saved, mark)),
            })
        } else {
            irq::restore(saved);
            None
        }
    }

    pub fn is_locked(&self) -> bool {
        self.next.load(Ordering::Relaxed) != self.serving.load(Ordering::Relaxed)
    }

    #[inline]
    fn acquire(&self) {
        let ticket = self.next.fetch_add(1, Ordering::Relaxed);
        while self.serving.load(Ordering::Acquire) != ticket {
            core::hint::spin_loop();
        }
    }

    /// Releases a lock whose guard was leaked with `mem::forget` (used by the scheduler to hand
    /// the run-queue lock across a context switch).
    ///
    /// # Safety
    /// The caller must logically own the lock (a forgotten guard) and nobody may use that
    /// guard afterwards.
    pub unsafe fn force_unlock(&self) {
        self.serving.fetch_add(1, Ordering::Release);
    }

    /// Raw access to the protected value without locking.
    ///
    /// # Safety
    /// The caller must hold the lock (e.g. through a forgotten guard).
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn data_unchecked(&self) -> &mut T {
        // SAFETY: the caller guarantees exclusive access through the held lock.
        unsafe { &mut *self.data.get() }
    }
}

impl<T: ?Sized> Deref for SpinLockGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: the guard proves the lock is held.
        unsafe { &*self.lock.data.get() }
    }
}

impl<T: ?Sized> DerefMut for SpinLockGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the guard proves the lock is held exclusively.
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<'a, T: ?Sized> SpinLockGuard<'a, T> {
    /// The lock this guard belongs to (used by condition-variable style waits).
    pub fn lock_ref(&self) -> &'a SpinLock<T> {
        self.lock
    }
}

impl<T: ?Sized> Drop for SpinLockGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        self.lock.serving.fetch_add(1, Ordering::Release);
        if let Some((saved, mark)) = self.irq {
            irq::restore_marked(saved, mark);
        }
    }
}

impl<T: ?Sized + fmt::Debug> fmt::Debug for SpinLock<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SpinLock { .. }")
    }
}
