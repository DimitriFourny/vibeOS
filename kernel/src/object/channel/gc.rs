//! Collector for unreachable channel endpoints.
//!
//! An endpoint is kept alive by `HandleEntry`s: in handle tables (and transiently in kernel
//! code), or parked in messages queued on some endpoint. If endpoints are only referenced from
//! each other's queues (a cycle: `b1` queued towards `a1`, `a1` towards `b1`, every handle
//! closed), nobody can ever read them again, yet reference counting never frees them.
//!
//! Each endpoint counts its references in one atomic word ([`Channel::refs`]): `handles`
//! (entries outside queues), `inflight` (entries inside queues), and a modification counter
//! bumped by every update. An entry entering or leaving a queue moves between the first two
//! counts in a single atomic add, inside the queue's lock, so an existing reference is always
//! counted in exactly one of them.
//!
//! When an endpoint's last handle goes while queues still hold it, it becomes a *seed* (an
//! intrusive list, no allocation). [`collect_pending`] runs in thread context (at syscall exit
//! and after a process's handles are closed) and, for each batch of seeds, does trial
//! deletion over the candidates reachable from them through queues (`handles == 0`):
//!
//! 1. Scan: breadth-first from the seeds; each candidate's queue is read under its lock
//!    (bounded: `CHANNEL_QUEUE_MAX * MSG_HANDLES_MAX` entries), recording its `refs` word and
//!    `edges_ver`.
//! 2. A candidate referenced more often (`inflight`) than by the scanned queues is reachable
//!    from elsewhere: live, and so is everything reachable from it.
//! 3. Validate: every remaining (garbage) candidate's word and queue version are re-read; if
//!    nothing changed since the scan read them, the scan was a consistent snapshot of them
//!    (double collect) at an instant between the two passes: at that instant no handle and
//!    no queue outside the set referenced any of them. A candidate that did change is
//!    treated as live (with everything reachable from it) and queued as a seed again; the
//!    rest is validated again, so mutators touching some endpoints cannot keep the others
//!    from being collected.
//! 4. Collect: the garbage endpoints' queues are emptied and dropped through the channel
//!    graveyard (iterative, no recursion). The endpoints die with the last reference.
//!
//! Garbage stays garbage: once no handle and no live queue references an endpoint, nobody
//! can obtain one again — except a syscall that already holds a raw reference while another
//! thread closes the handle (a program racing with itself); such a call may then find the
//! queue emptied, which is memory-safe and only affects that program.
//!
//! Cost: proportional to the endpoints reachable from the seeds through queues (bounded by the
//! global channel budget), with IRQs masked only while one queue is read. Seeds only appear
//! when an endpoint loses its last handle while parked in a queue — rare outside of
//! connection set-up.
//!
//! Keeping up: one collector runs at a time, at syscall exits, so threads on many CPUs can make
//! garbage faster than it is collected. A charge that would fail on a channel budget therefore
//! first calls [`reclaim`]: it waits for a running collection, collects every pending seed
//! itself and drains the graveyard, then the charge is retried. Garbage pending collection
//! thus never makes a write fail: a program creating cycles in a loop is throttled to the
//! collector's speed instead.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use super::{Channel, Message, dispose, drain_graveyard, graveyard_busy, take_queue};
use crate::object::{ObjRef, downcast, downcast_ref};
use crate::sync::{SpinLock, WaitQueue};

/// `refs` layout: handles in bits 0..21, in-flight in 21..42, modification count in 42..64
/// (wraps; an ABA needs 4 million updates of one endpoint during a single scan).
const HANDLE: u64 = 1;
const INFLIGHT: u64 = 1 << 21;
const MOD: u64 = 1 << 42;
const FIELD: u64 = INFLIGHT - 1;

pub(super) const NEW_HANDLE: u64 = HANDLE + MOD;
pub(super) const DROP_HANDLE: u64 = MOD.wrapping_sub(HANDLE);
pub(super) const TO_QUEUE: u64 = (INFLIGHT + MOD).wrapping_sub(HANDLE);
pub(super) const FROM_QUEUE: u64 = (HANDLE + MOD).wrapping_sub(INFLIGHT);

pub(super) fn handles(w: u64) -> u64 {
    w & FIELD
}

pub(super) fn inflight(w: u64) -> u64 {
    (w >> 21) & FIELD
}

const NO_INDEX: u32 = u32::MAX;

/// Per-endpoint collector state.
pub(super) struct Link {
    /// On the seed list.
    queued: AtomicBool,
    next: SpinLock<Option<Arc<Channel>>>,
    /// Index in the running collection (only touched by the collector, which runs alone).
    index: AtomicU32,
}

impl Link {
    pub(super) const fn new() -> Self {
        Self {
            queued: AtomicBool::new(false),
            next: SpinLock::new(None),
            index: AtomicU32::new(NO_INDEX),
        }
    }
}

static SEEDS: SpinLock<Option<Arc<Channel>>> = SpinLock::new(None);
static HAVE_SEEDS: AtomicBool = AtomicBool::new(false);
static RUNNING: AtomicBool = AtomicBool::new(false);
/// Threads in [`reclaim`] waiting for the collector or the graveyard drainer to finish.
static IDLE: WaitQueue = WaitQueue::new();
static IDLE_WAITERS: AtomicU32 = AtomicU32::new(0);
/// After a collection gave up (its snapshot kept changing), none starts before this time
/// (ns), so a graph mutated non-stop cannot turn every syscall exit into a scan.
static RETRY_AT: AtomicU64 = AtomicU64::new(0);

/// Queues `obj` (a channel) for the next collection.
pub(super) fn seed(obj: &ObjRef) {
    let Some(c) = downcast::<Channel>(obj.clone()) else {
        return;
    };
    push_seed(c);
}

fn push_seed(c: Arc<Channel>) {
    if c.gc.queued.swap(true, Ordering::AcqRel) {
        return;
    }
    let mut head = SEEDS.lock();
    *c.gc.next.lock() = head.take();
    *head = Some(c);
    HAVE_SEEDS.store(true, Ordering::Release);
}

fn take_seeds() -> Option<Arc<Channel>> {
    let mut head = SEEDS.lock();
    HAVE_SEEDS.store(false, Ordering::Relaxed);
    head.take()
}

/// Pops the next seed of a list taken with [`take_seeds`].
fn next_seed(list: &mut Option<Arc<Channel>>) -> Option<Arc<Channel>> {
    let c = list.take()?;
    *list = c.gc.next.lock().take();
    // Acquire: a seeder that found the flag still set (and so did not queue it again) made
    // its reference-count update before; the collection must see it.
    c.gc.queued.swap(false, Ordering::AcqRel);
    Some(c)
}

/// Collections in one call (each handles every seed present when it starts).
const ROUNDS: usize = 4;

/// Collects unreachable endpoints if any endpoint lost its last handle while queued since the
/// last run. Thread context, IRQs enabled, no locks held. Cheap when there is nothing to do.
#[inline]
pub fn collect_pending() {
    if HAVE_SEEDS.load(Ordering::Relaxed)
        && crate::time::now_ns() >= RETRY_AT.load(Ordering::Relaxed)
    {
        collect_slow();
    }
}

#[inline(never)]
fn collect_slow() {
    for _ in 0..ROUNDS {
        if RUNNING
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            // The running collector takes our seeds in its next round.
            return;
        }
        let progress = collect_round();
        release_running();
        if !progress || !HAVE_SEEDS.load(Ordering::Acquire) {
            return;
        }
    }
}

/// One round over the seeds pending now (`RUNNING` held). False if it made no progress: then
/// the syscall-exit path backs off for a millisecond.
fn collect_round() -> bool {
    let seeds = take_seeds();
    if seeds.is_none() {
        return false;
    }
    let progress = collect(seeds);
    if !progress {
        RETRY_AT.store(crate::time::now_ns() + 1_000_000, Ordering::Relaxed);
    }
    progress
}

fn release_running() {
    RUNNING.store(false, Ordering::Release);
    wake_idle_waiters();
}

/// Wakes [`reclaim`] callers waiting for the collector / graveyard (called by both when they
/// finish; one relaxed load when nobody waits).
pub(super) fn wake_idle_waiters() {
    if IDLE_WAITERS.load(Ordering::Acquire) != 0 {
        IDLE.wake_all();
    }
}

/// A channel budget is exhausted: frees whatever garbage is pending, synchronously, in the
/// calling thread (thread context, no locks held). Returns true if the caller should retry
/// the charge (something may have been freed), false if there was nothing to collect.
pub fn reclaim() -> bool {
    if !HAVE_SEEDS.load(Ordering::Acquire) && !RUNNING.load(Ordering::Acquire) && !graveyard_busy()
    {
        return false;
    }
    let deadline = crate::time::Instant::now() + core::time::Duration::from_millis(100);
    loop {
        // Let a running collection or graveyard drain finish: it may be freeing our garbage,
        // and its charges are released only once the drained messages are dropped.
        wait_idle(deadline);
        drain_graveyard();
        if !HAVE_SEEDS.load(Ordering::Acquire) || crate::time::Instant::now() >= deadline {
            break;
        }
        if RUNNING
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            let progress = collect_round();
            release_running();
            // Seeds that keep failing validation (a program racing with itself) must not
            // keep us here.
            if !progress {
                break;
            }
        }
    }
    wait_idle(deadline);
    drain_graveyard();
    true
}

/// Waits (until `deadline`) for no collection to be running and the graveyard to be empty.
fn wait_idle(deadline: crate::time::Instant) {
    IDLE_WAITERS.fetch_add(1, Ordering::AcqRel);
    IDLE.wait_until_deadline(
        || !RUNNING.load(Ordering::Acquire) && !graveyard_busy(),
        Some(deadline),
    );
    IDLE_WAITERS.fetch_sub(1, Ordering::AcqRel);
}

struct Node {
    ch: Arc<Channel>,
    word: u64,
    ver: u64,
    internal: u64,
    live: bool,
}

/// One collection over the candidates reachable from `seeds`. False if it gave up (snapshot
/// kept changing, or no memory); the seeds are then queued again.
fn collect(mut seeds: Option<Arc<Channel>>) -> bool {
    let mut nodes: Vec<Node> = Vec::new();
    let mut edges: Vec<(u32, u32)> = Vec::new();
    let mut roots: Vec<Arc<Channel>> = Vec::new();
    let mut ok = true;
    while let Some(s) = next_seed(&mut seeds) {
        if ok && add(&mut nodes, &s).is_err() {
            ok = false;
        }
        if roots.try_reserve(1).is_ok() {
            roots.push(s);
        } else {
            push_seed(s);
            ok = false;
        }
    }
    let done = ok && scan_and_collect(&mut nodes, &mut edges);
    for n in &nodes {
        n.ch.gc.index.store(NO_INDEX, Ordering::Relaxed);
    }
    if !done {
        for s in roots {
            push_seed(s);
        }
    }
    // Garbage endpoints (no queue holds them any more) die here.
    drop(nodes);
    done
}

/// Adds `c` to the candidate set if it has no handle and sits in some queue.
fn add(nodes: &mut Vec<Node>, c: &Arc<Channel>) -> Result<Option<u32>, ()> {
    let i = c.gc.index.load(Ordering::Relaxed);
    if i != NO_INDEX {
        return Ok(Some(i));
    }
    let word = c.refs.load(Ordering::Acquire);
    if handles(word) != 0 || inflight(word) == 0 {
        return Ok(None);
    }
    nodes.try_reserve(1).map_err(|_| ())?;
    let i = nodes.len() as u32;
    nodes.push(Node {
        ch: c.clone(),
        word,
        ver: 0,
        internal: 0,
        live: false,
    });
    c.gc.index.store(i, Ordering::Relaxed);
    Ok(Some(i))
}

fn scan_and_collect(nodes: &mut Vec<Node>, edges: &mut Vec<(u32, u32)>) -> bool {
    // 1. Scan.
    let mut targets: Vec<Arc<Channel>> = Vec::new();
    let mut i = 0;
    while i < nodes.len() {
        let ch = nodes[i].ch.clone();
        let end = ch.me();
        {
            let q = end.queue.lock();
            nodes[i].ver = end.edges_ver.load(Ordering::Acquire);
            for m in q.iter() {
                for e in &m.handles {
                    if let Some(c) = downcast_ref::<Channel>(&e.obj) {
                        if targets.try_reserve(1).is_err() {
                            return false;
                        }
                        let raw = downcast::<Channel>(e.obj.clone()).expect("channel");
                        debug_assert!(core::ptr::eq(&*raw, c));
                        targets.push(raw);
                    }
                }
            }
        }
        for t in targets.drain(..) {
            match add(nodes, &t) {
                Ok(Some(j)) => {
                    if edges.try_reserve(1).is_err() {
                        return false;
                    }
                    edges.push((i as u32, j));
                }
                Ok(None) => {}
                Err(()) => return false,
            }
        }
        i += 1;
    }
    drop(targets);
    // 2. Trial deletion: references from outside the candidates' queues make a node live.
    for &(_, t) in edges.iter() {
        nodes[t as usize].internal += 1;
    }
    edges.sort_unstable();
    let mut stack: Vec<u32> = Vec::new();
    if stack.try_reserve(nodes.len()).is_err() {
        return false;
    }
    for (k, n) in nodes.iter_mut().enumerate() {
        if inflight(n.word) > n.internal {
            n.live = true;
            stack.push(k as u32);
        }
    }
    while let Some(k) = stack.pop() {
        let from = edges.partition_point(|&(f, _)| f < k);
        for &(f, t) in &edges[from..] {
            if f != k {
                break;
            }
            let n = &mut nodes[t as usize];
            if !n.live {
                n.live = true;
                stack.push(t);
            }
        }
    }
    if nodes.iter().all(|n| n.live) {
        return true;
    }
    // 3. Validate the snapshot of the garbage set. Live nodes need no check: any change to
    //    the references *to* a garbage node changes its word, and an edge counted from a
    //    garbage queue is backed by that queue's version. A node that changed becomes live
    //    (with all it reaches; that only ever keeps more) and a seed again; the remaining set
    //    is validated again.
    loop {
        let mut changed = false;
        for (k, n) in nodes.iter_mut().enumerate() {
            if n.live {
                continue;
            }
            let same = n.ch.refs.load(Ordering::Acquire) == n.word && {
                let end = n.ch.me();
                let _q = end.queue.lock();
                end.edges_ver.load(Ordering::Acquire) == n.ver
            };
            if !same {
                changed = true;
                push_seed(n.ch.clone());
                n.live = true;
                stack.push(k as u32);
            }
        }
        if !changed {
            break;
        }
        while let Some(k) = stack.pop() {
            let from = edges.partition_point(|&(f, _)| f < k);
            for &(f, t) in &edges[from..] {
                if f != k {
                    break;
                }
                let n = &mut nodes[t as usize];
                if !n.live {
                    n.live = true;
                    stack.push(t);
                }
            }
        }
        if nodes.iter().all(|n| n.live) {
            return false;
        }
    }
    // 4. Collect: empty every garbage queue, then drop the contents.
    let mut batches: Vec<alloc::collections::VecDeque<Message>> = Vec::new();
    let garbage = nodes.iter().filter(|n| !n.live).count();
    if batches.try_reserve(garbage).is_err() {
        return false;
    }
    for n in nodes.iter().filter(|n| !n.live) {
        let end = n.ch.me();
        let mut q = end.queue.lock();
        batches.push(take_queue(end, &mut q));
    }
    for b in batches {
        dispose(b);
    }
    true
}
