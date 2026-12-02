//! A CPU's run queue: runnable threads ordered by virtual runtime, lowest (most deserving)
//! first, FIFO among equals. Queues hold a handful of threads, so a sorted `VecDeque` with a
//! linear insert from the back beats any tree: expired threads land at or near the back, woken
//! ones near the front.

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use core::sync::atomic::Ordering;

use super::Thread;

pub struct RunQueue {
    q: VecDeque<Arc<Thread>>,
    /// Queued threads that may migrate (not pinned): what idle CPUs look for.
    movable: usize,
}

fn vrun(t: &Thread) -> u64 {
    t.vruntime.load(Ordering::Relaxed)
}

impl RunQueue {
    pub const fn new() -> Self {
        Self {
            q: VecDeque::new(),
            movable: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.q.len()
    }

    pub fn is_empty(&self) -> bool {
        self.q.is_empty()
    }

    pub fn movable(&self) -> usize {
        self.movable
    }

    pub fn front(&self) -> Option<&Arc<Thread>> {
        self.q.front()
    }

    pub fn back(&self) -> Option<&Arc<Thread>> {
        self.q.back()
    }

    /// Inserts `t` after every queued thread whose virtual runtime is not larger.
    pub fn insert(&mut self, t: Arc<Thread>) {
        let v = vrun(&t);
        let at = self
            .q
            .iter()
            .rposition(|x| vrun(x) <= v)
            .map_or(0, |i| i + 1);
        if !t.is_pinned() {
            self.movable += 1;
        }
        self.q.insert(at, t);
    }

    pub fn pop_front(&mut self) -> Option<Arc<Thread>> {
        let t = self.q.pop_front()?;
        if !t.is_pinned() {
            self.movable -= 1;
        }
        Some(t)
    }

    /// The queued thread at address `t`, if any (none for null, without a scan).
    pub fn get(&self, t: *const Thread) -> Option<&Arc<Thread>> {
        if t.is_null() {
            return None;
        }
        self.q.iter().find(|x| core::ptr::eq(Arc::as_ptr(x), t))
    }

    /// Removes `t` (compared by address).
    pub fn take(&mut self, t: *const Thread) -> Option<Arc<Thread>> {
        let i = self.q.iter().position(|x| core::ptr::eq(Arc::as_ptr(x), t))?;
        let t = self.q.remove(i)?;
        if !t.is_pinned() {
            self.movable -= 1;
        }
        Some(t)
    }

    /// Removes the movable thread closest to the back (the one that would wait longest here)
    /// that `ok` accepts.
    pub fn take_movable(&mut self, mut ok: impl FnMut(&Thread) -> bool) -> Option<Arc<Thread>> {
        if self.movable == 0 {
            return None;
        }
        let i = self.q.iter().rposition(|t| !t.is_pinned() && ok(t))?;
        self.movable -= 1;
        self.q.remove(i)
    }
}
