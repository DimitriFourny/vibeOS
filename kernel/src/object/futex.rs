//! Futexes: block on a user address while it holds an expected value; `vibe-rt` builds its
//! mutexes and condition variables on them. Futexes are private to a process (keyed by
//! `(pid, address)`).
//!
//! The value check and the enqueue happen under the hash bucket lock, and wakers take the same
//! lock, so a wake between "value checked" and "thread blocked" is never lost.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use super::{Error, KResult};
use crate::sched::{self, Thread};
use crate::sync::SpinLock;
use crate::time::{Instant, timer};

const BUCKETS: usize = 64;

struct Waiter {
    pid: u64,
    addr: usize,
    thread: Arc<Thread>,
    woken: AtomicBool,
}

static TABLE: [SpinLock<Vec<Arc<Waiter>>>; BUCKETS] =
    [const { SpinLock::new(Vec::new()) }; BUCKETS];

fn bucket(pid: u64, addr: usize) -> &'static SpinLock<Vec<Arc<Waiter>>> {
    let h = (addr as u64 >> 2).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ pid;
    &TABLE[(h >> 32) as usize % BUCKETS]
}

/// Blocks while `load()` returns `expected`. `load` reads the user word (it may fault and
/// return `FAULT`); `cancel` is re-checked after every wakeup (process killed).
pub fn wait(
    pid: u64,
    addr: usize,
    expected: u32,
    load: impl FnOnce() -> KResult<u32>,
    deadline: Option<Instant>,
    mut cancel: impl FnMut() -> bool,
) -> KResult<()> {
    let me = sched::current();
    let w = Arc::new(Waiter {
        pid,
        addr,
        thread: me.clone(),
        woken: AtomicBool::new(false),
    });
    let b = bucket(pid, addr);
    {
        let mut q = b.lock();
        if load()? != expected {
            return Err(Error::SHOULD_WAIT);
        }
        q.try_reserve(1).map_err(|_| Error::NO_MEMORY)?;
        q.push(w.clone());
    }
    let tid = deadline.map(|d| timer::add_wake(d, me));
    let r = loop {
        if w.woken.load(Ordering::Acquire) {
            break Ok(());
        }
        if cancel() {
            break Err(Error::CANCELED);
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            break Err(Error::TIMED_OUT);
        }
        sched::block();
    };
    if let Some(t) = tid {
        timer::cancel(t);
    }
    if r.is_err() {
        let mut q = b.lock();
        if let Some(i) = q.iter().position(|x| Arc::ptr_eq(x, &w)) {
            q.swap_remove(i);
        } else if w.woken.load(Ordering::Acquire) {
            // Woken concurrently with the timeout/cancel: report the wakeup so it is not lost.
            return Ok(());
        }
    }
    r
}

/// Wakes up to `count` waiters on `(pid, addr)`; returns how many were woken.
pub fn wake(pid: u64, addr: usize, count: usize) -> usize {
    let b = bucket(pid, addr);
    let mut woken = 0;
    let mut q = b.lock();
    let mut i = 0;
    while i < q.len() && woken < count {
        if q[i].pid == pid && q[i].addr == addr {
            // `remove` keeps FIFO order among waiters.
            let w = q.remove(i);
            w.woken.store(true, Ordering::Release);
            sched::wake(&w.thread);
            woken += 1;
        } else {
            i += 1;
        }
    }
    woken
}

/// Number of threads blocked on futexes (statistics / tests).
pub fn waiters() -> usize {
    TABLE.iter().map(|b| b.lock().len()).sum()
}
