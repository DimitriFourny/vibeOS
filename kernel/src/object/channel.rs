//! Channels: bidirectional message pipes. A message is up to `MSG_BYTES_MAX` bytes plus up to
//! `MSG_HANDLES_MAX` handles, moved atomically.
//!
//! Each endpoint owns the queue of messages travelling *towards* it. Queues are bounded
//! (`CHANNEL_QUEUE_MAX` messages); a writer facing a full queue gets `SHOULD_WAIT` and can wait
//! for `WRITABLE`. Unread bytes are also charged to the writing process
//! ([`Charge`]), so one process cannot pin unbounded kernel memory in queues.
//!
//! Signals of an endpoint: `READABLE` (its queue is non-empty), `WRITABLE` (the peer is open
//! and its queue has room), `PEER_CLOSED`.
//!
//! An endpoint closes when its last reference (handle, in-flight message, kernel user) drops;
//! the peer then sees `PEER_CLOSED` and queued messages towards the closed end are discarded
//! (closing the handles inside them).
//!
//! Endpoints parked in each other's queues can form cycles nobody holds a handle to any more
//! (`b1` queued towards `a1` and `a1` towards `b1`, then every handle closed); [`gc`] finds and
//! frees them.

mod gc;
#[cfg(feature = "selftest")]
mod gc_tests;

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use vibe_abi::{limits, obj, signals};

use super::handle::HandleEntry;
use super::{Error, KResult, KernelObject, ObjRef, SignalState, downcast_ref, new_koid};
use crate::sync::SpinLock;

pub use gc::collect_pending;

/// Per-process accounting of unread channel bytes.
pub struct Charge {
    bytes: AtomicUsize,
}

impl Charge {
    pub const fn new() -> Self {
        Self {
            bytes: AtomicUsize::new(0),
        }
    }

    pub fn bytes(&self) -> usize {
        self.bytes.load(Ordering::Relaxed)
    }

    fn try_charge(&self, n: usize) -> bool {
        self.bytes
            .try_update(Ordering::AcqRel, Ordering::Relaxed, |b| {
                (b + n <= limits::CHANNEL_BYTES_PER_PROCESS).then_some(b + n)
            })
            .is_ok()
    }

    fn release(&self, n: usize) {
        self.bytes.fetch_sub(n, Ordering::AcqRel);
    }
}

impl Default for Charge {
    fn default() -> Self {
        Self::new()
    }
}

/// Charged per handle parked in a message: an endpoint in flight can pin a full queue (about a
/// page) of kernel memory, and without a charge one process could hang an unbounded tree of
/// endpoints off a single handle.
pub const HANDLE_CHARGE: usize = 4096;
/// Smallest charge of a queued message (its slot in the queue plus a small data allocation):
/// without it, empty messages filling every queue of many processes exhaust the kernel heap.
pub const MSG_MIN_CHARGE: usize = 128;

pub struct Message {
    pub data: Vec<u8>,
    pub handles: Vec<HandleEntry>,
    charge: Option<Arc<Charge>>,
    /// Charged on top of `data.len()` (the minimum charge, [`Message::charge_handles`]).
    extra: usize,
}

impl Message {
    /// Builds a message, charging its size to `charge` (the writer). `LIMIT` if over budget.
    pub fn new(
        data: Vec<u8>,
        handles: Vec<HandleEntry>,
        charge: Option<Arc<Charge>>,
    ) -> KResult<Self> {
        let mut extra = 0;
        if let Some(c) = &charge {
            // A queued message costs kernel memory even when empty.
            let n = data.len().max(MSG_MIN_CHARGE);
            charge_with_reclaim(c, n)?;
            extra = n - data.len();
        }
        Ok(Self {
            data,
            handles,
            charge,
            extra,
        })
    }

    /// Charges `n` handles the message will carry ([`HANDLE_CHARGE`] each) to its writer.
    pub fn charge_handles(&mut self, n: usize) -> KResult<()> {
        let Some(c) = &self.charge else { return Ok(()) };
        let bytes = n * HANDLE_CHARGE;
        charge_with_reclaim(c, bytes)?;
        self.extra += bytes;
        Ok(())
    }

    /// The message enters a queue: its endpoint references now count as in flight. True if
    /// it carries endpoints (the queue's edges changed).
    fn enter_queue(&self) -> bool {
        let mut any = false;
        for e in &self.handles {
            if let Some(c) = downcast_ref::<Channel>(&e.obj) {
                c.refs.fetch_add(gc::TO_QUEUE, Ordering::AcqRel);
                any = true;
            }
        }
        any
    }

    /// The message leaves its queue (read, or discarded with the endpoint): its endpoint
    /// references count as plain handles again until they are dropped or inserted somewhere.
    fn leave_queue(&self) -> bool {
        let mut any = false;
        for e in &self.handles {
            if let Some(c) = downcast_ref::<Channel>(&e.obj) {
                c.refs.fetch_add(gc::FROM_QUEUE, Ordering::AcqRel);
                any = true;
            }
        }
        any
    }
}

impl Drop for Message {
    fn drop(&mut self) {
        if let Some(c) = &self.charge {
            c.release(self.data.len() + self.extra);
            GLOBAL.release(self.data.len() + self.extra);
        }
    }
}

/// Charges `n` bytes to `c` and to the global budget. If either is exhausted while
/// unreachable endpoints await collection, collects them first (synchronously, in the calling
/// thread) and retries: garbage never makes a write fail. `LIMIT` (process budget) or
/// `NO_MEMORY` (global budget) when the budget is really used.
fn charge_with_reclaim(c: &Charge, n: usize) -> KResult<()> {
    // Other threads may refill the budget with new garbage while we collect: a few rounds.
    let mut rounds = 0;
    loop {
        let err = if !c.try_charge(n) {
            Error::LIMIT
        } else if !GLOBAL.try_charge_global(n) {
            c.release(n);
            Error::NO_MEMORY
        } else {
            return Ok(());
        };
        if rounds == 8 || !gc::reclaim() {
            return Err(err);
        }
        rounds += 1;
    }
}

/// All unread bytes written by userspace, system-wide: at most 1/8 of RAM, so many processes
/// each within their own budget still cannot starve the kernel.
static GLOBAL: Charge = Charge::new();

impl Charge {
    fn try_charge_global(&self, n: usize) -> bool {
        let limit = crate::mm::frame::managed_pages() * crate::mm::PAGE_SIZE / 8;
        self.bytes
            .try_update(Ordering::AcqRel, Ordering::Relaxed, |b| {
                (b + n <= limit).then_some(b + n)
            })
            .is_ok()
    }
}

/// Unread userspace bytes in all channel queues.
pub fn global_bytes() -> usize {
    GLOBAL.bytes()
}

struct End {
    /// Messages travelling towards this end.
    queue: SpinLock<VecDeque<Message>>,
    signals: SignalState,
    closed: AtomicBool,
    /// Bumped (under `queue`'s lock) whenever a message carrying endpoints enters or leaves
    /// the queue, so the collector can tell its snapshot of the queue is still current.
    edges_ver: AtomicU64,
}

struct Pair {
    ends: [End; 2],
}

/// One endpoint of a channel.
pub struct Channel {
    koid: u64,
    pair: Arc<Pair>,
    side: usize,
    /// References to this endpoint by `HandleEntry`s, split into those parked in channel
    /// queues and all others, plus a modification count (layout in [`gc`]).
    refs: AtomicU64,
    gc: gc::Link,
}

static LIVE_ENDPOINTS: AtomicUsize = AtomicUsize::new(0);

pub fn live_endpoints() -> usize {
    LIVE_ENDPOINTS.load(Ordering::Relaxed)
}

impl Channel {
    pub fn create() -> (Arc<Channel>, Arc<Channel>) {
        let end = || End {
            queue: SpinLock::new(VecDeque::new()),
            signals: SignalState::new(signals::WRITABLE),
            closed: AtomicBool::new(false),
            edges_ver: AtomicU64::new(0),
        };
        let pair = Arc::new(Pair {
            ends: [end(), end()],
        });
        LIVE_ENDPOINTS.fetch_add(2, Ordering::Relaxed);
        (
            Arc::new(Channel {
                koid: new_koid(),
                pair: pair.clone(),
                side: 0,
                refs: AtomicU64::new(0),
                gc: gc::Link::new(),
            }),
            Arc::new(Channel {
                koid: new_koid(),
                pair,
                side: 1,
                refs: AtomicU64::new(0),
                gc: gc::Link::new(),
            }),
        )
    }

    fn me(&self) -> &End {
        &self.pair.ends[self.side]
    }

    fn peer(&self) -> &End {
        &self.pair.ends[1 - self.side]
    }

    /// True if `other` is this endpoint or its peer.
    pub fn same_pair(&self, other: &Channel) -> bool {
        Arc::ptr_eq(&self.pair, &other.pair)
    }

    pub fn peer_closed(&self) -> bool {
        self.peer().closed.load(Ordering::Acquire)
    }

    /// Queues `msg` on the peer. The checks and the enqueue are atomic with respect to other
    /// writers; on error the message is handed back untouched so the caller can restore the
    /// handles it carried.
    pub fn write(&self, msg: Message) -> Result<(), (Error, Message)> {
        let peer = self.peer();
        let mut q = peer.queue.lock();
        if peer.closed.load(Ordering::Acquire) {
            return Err((Error::PEER_CLOSED, msg));
        }
        if q.len() >= limits::CHANNEL_QUEUE_MAX {
            return Err((Error::SHOULD_WAIT, msg));
        }
        if q.try_reserve(1).is_err() {
            return Err((Error::NO_MEMORY, msg));
        }
        if msg.enter_queue() {
            peer.edges_ver.fetch_add(1, Ordering::Release);
        }
        q.push_back(msg);
        let full = q.len() >= limits::CHANNEL_QUEUE_MAX;
        peer.signals.update(0, signals::READABLE);
        if full {
            self.me().signals.update(signals::WRITABLE, 0);
        }
        Ok(())
    }

    /// Checks whether the next message fits; returns its sizes `(bytes, handles)`.
    /// `Err(SHOULD_WAIT / PEER_CLOSED)` when the queue is empty.
    pub fn peek_sizes(&self) -> KResult<(usize, usize)> {
        let q = self.me().queue.lock();
        match q.front() {
            Some(m) => Ok((m.data.len(), m.handles.len())),
            None if self.peer_closed() => Err(Error::PEER_CLOSED),
            None => Err(Error::SHOULD_WAIT),
        }
    }

    /// Dequeues the next message if `accept(bytes, handles)` agrees (checked under the queue
    /// lock so a concurrent reader cannot swap the message in between).
    pub fn read_if(&self, accept: impl FnOnce(usize, usize) -> KResult<()>) -> KResult<Message> {
        let me = self.me();
        let mut q = me.queue.lock();
        let Some(front) = q.front() else {
            return Err(if self.peer_closed() {
                Error::PEER_CLOSED
            } else {
                Error::SHOULD_WAIT
            });
        };
        accept(front.data.len(), front.handles.len())?;
        let was_full = q.len() >= limits::CHANNEL_QUEUE_MAX;
        let msg = q.pop_front().expect("front exists");
        if msg.leave_queue() {
            me.edges_ver.fetch_add(1, Ordering::Release);
        }
        if q.is_empty() {
            me.signals.update(signals::READABLE, 0);
        }
        // Under the queue lock, so it cannot overtake a writer that just filled the queue
        // again and cleared WRITABLE.
        if was_full && !self.peer_closed() {
            self.peer().signals.update(0, signals::WRITABLE);
        }
        drop(q);
        Ok(msg)
    }

    pub fn queued(&self) -> usize {
        self.me().queue.lock().len()
    }
}

/// Empties `end`'s queue (its lock held by the caller as `q`), moving the endpoint references
/// inside out of the in-flight count.
fn take_queue(end: &End, q: &mut VecDeque<Message>) -> VecDeque<Message> {
    let mut edges = false;
    for m in q.iter() {
        edges |= m.leave_queue();
    }
    if edges {
        end.edges_ver.fetch_add(1, Ordering::Release);
    }
    core::mem::take(q)
}

/// A `HandleEntry` referring to `obj` was created (cloned, or built from an object).
#[inline]
pub(super) fn entry_created(obj: &ObjRef) {
    if let Some(c) = downcast_ref::<Channel>(obj) {
        c.refs.fetch_add(gc::NEW_HANDLE, Ordering::AcqRel);
    }
}

/// A `HandleEntry` referring to `obj` (not parked in a queue) is being dropped.
#[inline]
pub(super) fn entry_dropped(obj: &ObjRef) {
    if let Some(c) = downcast_ref::<Channel>(obj) {
        let old = c.refs.fetch_add(gc::DROP_HANDLE, Ordering::AcqRel);
        let new = old.wrapping_add(gc::DROP_HANDLE);
        if gc::handles(new) == 0 && gc::inflight(new) != 0 {
            // Its last handle is gone but queues still reference it: it may now be part of
            // an unreachable cycle.
            gc::seed(obj);
        }
    }
}

/// Messages waiting to be dropped by whoever is draining (see [`dispose`]).
static GRAVEYARD: SpinLock<Vec<VecDeque<Message>>> = SpinLock::new(Vec::new());
static DRAINING: AtomicBool = AtomicBool::new(false);

/// Drops queued messages without unbounded recursion: nested endpoint drops only push onto
/// the graveyard while an outer frame drains it.
fn dispose(q: VecDeque<Message>) {
    if q.is_empty() {
        return;
    }
    let mut q = Some(q);
    {
        let mut g = GRAVEYARD.lock();
        if g.try_reserve(1).is_ok() {
            g.push(q.take().expect("queue"));
        }
    }
    if let Some(q) = q {
        // Could not even queue it (out of memory): drop in place.
        drop(q);
        return;
    }
    drain_graveyard();
}

/// Drops whatever the graveyard holds (unless another thread is already at it: it re-checks
/// the list after releasing the flag).
fn drain_graveyard() {
    loop {
        if DRAINING
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        loop {
            let next = GRAVEYARD.lock().pop();
            match next {
                Some(batch) => drop(batch),
                None => break,
            }
        }
        DRAINING.store(false, Ordering::Release);
        gc::wake_idle_waiters();
        if GRAVEYARD.lock().is_empty() {
            return;
        }
    }
}

/// Messages waiting in the graveyard, or someone dropping them.
fn graveyard_busy() -> bool {
    DRAINING.load(Ordering::Acquire) || !GRAVEYARD.lock().is_empty()
}

impl Drop for Channel {
    fn drop(&mut self) {
        LIVE_ENDPOINTS.fetch_sub(1, Ordering::Relaxed);
        let me = self.me();
        let pending = {
            let mut q = me.queue.lock();
            me.closed.store(true, Ordering::Release);
            take_queue(me, &mut q)
        };
        // Dropped outside the lock, and iteratively: messages may carry channels whose queues
        // carry channels... a chain built by userspace must not recurse on the kernel stack.
        dispose(pending);
        self.peer()
            .signals
            .update(signals::WRITABLE, signals::PEER_CLOSED);
    }
}

impl KernelObject for Channel {
    fn obj_type(&self) -> u32 {
        obj::CHANNEL
    }
    fn koid(&self) -> u64 {
        self.koid
    }
    fn signals(&self) -> Option<&SignalState> {
        Some(&self.me().signals)
    }
}
