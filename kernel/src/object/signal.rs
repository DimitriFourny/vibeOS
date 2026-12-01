//! Signals and the one blocking primitive: wait for any of several objects to assert any of a
//! set of signal bits, with an optional deadline.
//!
//! Each waitable object owns a [`SignalState`]: its current bits plus the list of threads
//! currently waiting on it. Objects call [`SignalState::update`] whenever their state changes;
//! observers whose mask matches the new bits are woken. Waiters register on every object
//! *before* re-checking the bits and blocking, and wakeups are sticky in the scheduler, so a
//! signal raised at any point after registration is never lost.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use crate::sched::{self, Thread};
use crate::sync::SpinLock;
use crate::time::{Instant, timer};

/// A thread blocked in [`wait`]. Identity (pointer) distinguishes concurrent waits.
pub struct Waiter {
    thread: Arc<Thread>,
}

struct Observer {
    waiter: Arc<Waiter>,
    mask: u32,
}

pub struct SignalState {
    /// Mirror of the bits for lock-free reads; written only under `observers`' lock.
    bits: AtomicU32,
    observers: SpinLock<Vec<Observer>>,
}

impl SignalState {
    pub const fn new(initial: u32) -> Self {
        Self {
            bits: AtomicU32::new(initial),
            observers: SpinLock::new(Vec::new()),
        }
    }

    #[inline]
    pub fn get(&self) -> u32 {
        self.bits.load(Ordering::Acquire)
    }

    /// Clears `clear`, then sets `set`; wakes observers interested in any asserted bit.
    /// IRQ-safe.
    pub fn update(&self, clear: u32, set: u32) {
        let obs = self.observers.lock();
        let old = self.bits.load(Ordering::Relaxed);
        let new = (old & !clear) | set;
        if new == old {
            return;
        }
        self.bits.store(new, Ordering::Release);
        for o in obs.iter() {
            if o.mask & new != 0 {
                sched::wake(&o.waiter.thread);
            }
        }
    }

    /// Wakes every observer so it re-checks its wait (a handle it waits on was closed).
    pub fn poke(&self) {
        for o in self.observers.lock().iter() {
            sched::wake(&o.waiter.thread);
        }
    }

    fn add(&self, waiter: &Arc<Waiter>, mask: u32) -> bool {
        let mut obs = self.observers.lock();
        if obs.try_reserve(1).is_err() {
            return false;
        }
        obs.push(Observer {
            waiter: waiter.clone(),
            mask,
        });
        true
    }

    fn remove(&self, waiter: &Arc<Waiter>) {
        let mut obs = self.observers.lock();
        if let Some(i) = obs.iter().position(|o| Arc::ptr_eq(&o.waiter, waiter)) {
            obs.swap_remove(i);
        }
    }

    pub fn observer_count(&self) -> usize {
        self.observers.lock().len()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitOutcome {
    /// At least one object asserted a wanted signal.
    Satisfied,
    TimedOut,
    /// `cancel()` returned true (handle closed, process killed).
    Canceled,
}

fn any_satisfied(items: &[(&SignalState, u32)]) -> bool {
    items.iter().any(|(s, m)| s.get() & m != 0)
}

/// Blocks until one of `items` has a wanted signal, `deadline` passes, or `cancel()` is true
/// (re-evaluated after every wakeup; whoever makes it true must wake this thread).
/// An empty `items` is a plain interruptible sleep.
pub fn wait(
    items: &[(&SignalState, u32)],
    deadline: Option<Instant>,
    mut cancel: impl FnMut() -> bool,
) -> WaitOutcome {
    if any_satisfied(items) {
        return WaitOutcome::Satisfied;
    }
    let expired = || deadline.is_some_and(|d| Instant::now() >= d);
    if expired() {
        return WaitOutcome::TimedOut;
    }
    if cancel() {
        return WaitOutcome::Canceled;
    }
    let me = sched::current();
    let waiter = Arc::new(Waiter { thread: me.clone() });
    let mut registered = 0;
    let mut outcome = None;
    for (s, m) in items {
        if !s.add(&waiter, *m) {
            outcome = Some(WaitOutcome::Canceled);
            break;
        }
        registered += 1;
    }
    let tid = match (outcome, deadline) {
        (None, Some(d)) => Some(timer::add_wake(d, me)),
        _ => None,
    };
    let outcome = outcome.unwrap_or_else(|| {
        loop {
            if any_satisfied(items) {
                break WaitOutcome::Satisfied;
            }
            if cancel() {
                break WaitOutcome::Canceled;
            }
            if expired() {
                break WaitOutcome::TimedOut;
            }
            sched::block();
        }
    });
    if let Some(t) = tid {
        timer::cancel(t);
    }
    for (s, _) in &items[..registered] {
        s.remove(&waiter);
    }
    outcome
}
