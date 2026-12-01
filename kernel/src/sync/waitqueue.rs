//! Wait queues: the blocking primitive everything else is built on.
//!
//! Wakeups are "sticky" (a wake that races ahead of the block is remembered), so the classic
//! check-enqueue-recheck-block sequence cannot lose a wakeup. Spurious wakeups are possible;
//! every wait re-evaluates its condition.

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use core::time::Duration;

use crate::sched::{self, Thread};
use crate::sync::{SpinLock, SpinLockGuard};
use crate::time::{self, Instant};

pub struct WaitQueue {
    waiters: SpinLock<VecDeque<Arc<Thread>>>,
}

impl Default for WaitQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl WaitQueue {
    pub const fn new() -> Self {
        Self {
            waiters: SpinLock::new(VecDeque::new()),
        }
    }

    /// Blocks the current thread until `cond` returns true. `cond` may be evaluated several
    /// times, possibly concurrently with wakers; it must be cheap and side-effect free unless
    /// the side effect is the acquisition itself (e.g. `try_lock`).
    pub fn wait_until(&self, cond: impl FnMut() -> bool) {
        self.wait_until_deadline(cond, None);
    }

    /// Like [`wait_until`](Self::wait_until) with a relative timeout. Returns `false` on timeout.
    pub fn wait_timeout(&self, cond: impl FnMut() -> bool, timeout: Duration) -> bool {
        self.wait_until_deadline(cond, Some(Instant::now() + timeout))
    }

    /// Core wait loop. Returns `true` when `cond` held, `false` when `deadline` passed first.
    pub fn wait_until_deadline(
        &self,
        mut cond: impl FnMut() -> bool,
        deadline: Option<Instant>,
    ) -> bool {
        if cond() {
            return true;
        }
        let me = sched::current();
        let timer = deadline.map(|d| time::timer::add_wake(d, me.clone()));
        let expired = |d: Option<Instant>| d.is_some_and(|d| Instant::now() >= d);
        let ok = loop {
            self.waiters.lock().push_back(me.clone());
            if cond() {
                self.remove(&me);
                break true;
            }
            if expired(deadline) {
                self.remove(&me);
                break false;
            }
            sched::block();
            self.remove(&me);
            if cond() {
                break true;
            }
            if expired(deadline) {
                break false;
            }
        };
        if let Some(t) = timer {
            time::timer::cancel(t);
        }
        ok
    }

    /// Condition-variable style wait on a spinlock-protected state: atomically enqueue, release
    /// the lock, block, re-acquire. Wakers must change the state and call `wake_*` while holding
    /// (or after releasing) the same lock. May wake spuriously: call it in a loop.
    pub fn wait_locked<'a, T>(&self, guard: SpinLockGuard<'a, T>) -> SpinLockGuard<'a, T> {
        let lock = guard.lock_ref();
        let me = sched::current();
        self.waiters.lock().push_back(me.clone());
        drop(guard);
        sched::block();
        self.remove(&me);
        lock.lock()
    }

    /// Wakes the longest waiter. Returns whether a thread was woken.
    pub fn wake_one(&self) -> bool {
        let t = self.waiters.lock().pop_front();
        match t {
            Some(t) => {
                sched::wake(&t);
                true
            }
            None => false,
        }
    }

    /// Wakes every waiter. Returns how many were woken.
    pub fn wake_all(&self) -> usize {
        let list = core::mem::take(&mut *self.waiters.lock());
        let n = list.len();
        for t in list.iter() {
            sched::wake(t);
        }
        n
    }

    pub fn has_waiters(&self) -> bool {
        !self.waiters.lock().is_empty()
    }

    fn remove(&self, t: &Arc<Thread>) {
        let mut w = self.waiters.lock();
        if let Some(i) = w.iter().position(|x| Arc::ptr_eq(x, t)) {
            w.remove(i);
        }
    }
}
