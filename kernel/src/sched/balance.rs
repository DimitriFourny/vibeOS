//! Where threads run: placement at wake-up/creation, pushing at slice expiry, stealing by
//! idle CPUs.
//!
//! All of them read the counters every CPU publishes under its run-queue lock (`load`, `queued`,
//! `movable`) without locking: a stale value only costs a less than ideal choice, which the
//! next wake-up, idle entry or slice expiry corrects. With at most `MAX_CPUS` (8) CPUs a scan
//! is a handful of loads.

use core::sync::atomic::Ordering;

use super::rq::RunQueue;
use super::{CpuSched, TUNE, Thread, rebase_vruntime, send_resched, tune};
use crate::percpu::{self, MAX_CPUS, PerCpu};
use crate::sync::SpinLockGuard;
use crate::time;

type RqGuard = SpinLockGuard<'static, RunQueue>;

/// Locks the run queues of `a` and `b` (once if equal) in ascending CPU order, the only
/// order in which two run-queue locks are ever taken. IRQs must be masked. Returns `a`'s
/// guard first.
pub(super) fn lock_pair(a: usize, b: usize) -> (RqGuard, Option<RqGuard>) {
    let la = &percpu::get(a).sched.rq;
    if a == b {
        return (la.lock_irqs_off(), None);
    }
    let lb = &percpu::get(b).sched.rq;
    if a < b {
        let ga = la.lock_irqs_off();
        (ga, Some(lb.lock_irqs_off()))
    } else {
        let gb = lb.lock_irqs_off();
        (la.lock_irqs_off(), Some(gb))
    }
}

fn load(c: usize) -> u32 {
    percpu::get(c).sched.load.load(Ordering::Relaxed)
}

/// First online idle CPU after `start` (round robin, so concurrent wake-ups spread).
fn find_idle(start: usize) -> Option<usize> {
    (1..=MAX_CPUS)
        .map(|i| (start + i) % MAX_CPUS)
        .find(|&c| percpu::get(c).is_online() && load(c) == 0)
}

/// Picks the CPU a blocked (or new) thread should be queued on when `me` wakes it; the flag
/// says the choice was wake-affine (idle CPUs then leave it alone for a moment).
pub(super) fn select_cpu(t: &Thread, me: usize) -> (usize, bool) {
    let prev = t.cpu();
    if t.is_pinned() || percpu::online_count() <= 1 {
        return (prev, false);
    }
    let this = &percpu::get(me).sched;
    if this.in_irq.load(Ordering::Relaxed) {
        // An interrupt woke this CPU from idle: run the thread here, no IPI needed.
        if this.load.load(Ordering::Relaxed) == 0 {
            return (me, false);
        }
    } else if t.burst.load(Ordering::Relaxed) < tune(&TUNE.affine_burst)
        && this.load.load(Ordering::Relaxed) == 1
        && this.queued.load(Ordering::Relaxed) == 0
    {
        // The waker runs alone here and `t` only ever runs briefly: request/reply. The waker
        // is about to block, so `t` runs here at once and no IPI is spent.
        return (me, true);
    }
    if load(prev) == 0 {
        return (prev, false);
    }
    if let Some(c) = find_idle(prev) {
        return (c, false);
    }
    let mut best = (prev, load(prev));
    for c in percpu::online_cpus() {
        let l = load(c.id());
        if l < best.1 {
            best = (c.id(), l);
        }
    }
    (best.0, false)
}

/// Slice expiry on `me` with threads still queued (its run-queue lock held, IRQs masked):
/// if another CPU runs at least two fewer threads, moves one movable queued thread there.
/// Only `try_lock` (we already hold a run-queue lock, possibly of a higher CPU): on contention
/// an idle target is asked to steal instead, else the next expiry tries again. `prev` is
/// being switched out by `me` (its context is not saved yet) and must not move.
pub(super) fn push(me: &'static PerCpu, rq: &mut RunQueue, prev: *const Thread, now: u64) {
    let my = me.id();
    let my_load = me.sched.load.load(Ordering::Relaxed);
    let mut target: Option<(usize, u32)> = None;
    for c in percpu::online_cpus() {
        let l = load(c.id());
        if c.id() != my && l + 2 <= my_load && target.is_none_or(|(_, b)| l < b) {
            target = Some((c.id(), l));
        }
    }
    let Some((dst, _)) = target else {
        return;
    };
    let to = percpu::get(dst);
    let Some(mut g) = to.sched.rq.try_lock() else {
        if load(dst) == 0 {
            send_resched(dst);
        }
        return;
    };
    let Some(t) = rq.take_movable(|t| {
        !core::ptr::eq(t, prev) && now >= t.affine_until.load(Ordering::Relaxed)
    }) else {
        return;
    };
    me.sched.publish(rq);
    rebase_vruntime(
        &t,
        me.sched.min_vruntime.load(Ordering::Relaxed),
        &to.sched,
        &g,
        now,
    );
    t.cpu.store(dst, Ordering::Release);
    g.insert(t);
    to.sched.publish(&g);
    to.sched.migrations.fetch_add(1, Ordering::Relaxed);
    // No timer armed there: it runs one thread alone, or its timer fired and is not handled
    // yet (it reschedules then anyway).
    let wake = to.sched.running_idle() || to.sched.slice_end.load(Ordering::Relaxed) == 0;
    drop(g);
    if wake {
        to.sched.need_resched.store(true, Ordering::Release);
        send_resched(dst);
    }
}

/// Called by `me`'s idle loop (IRQs masked, no lock held): moves one movable thread from the
/// busiest CPU that has threads waiting to `me`'s queue. Returns whether `me` has work now.
pub(super) fn steal(me: &'static PerCpu) -> bool {
    let my = me.id();
    let mut src: Option<(usize, u32)> = None;
    for c in percpu::online_cpus() {
        let s = &c.sched;
        let l = s.load.load(Ordering::Relaxed);
        // `load >= 2`: more runnable threads than that CPU can run at once. A CPU with one
        // queued thread and an idle `current` was told to run it already.
        if c.id() != my
            && s.movable.load(Ordering::Relaxed) > 0
            && l >= 2
            && src.is_none_or(|(_, b)| l > b)
        {
            src = Some((c.id(), l));
        }
    }
    let Some((sid, _)) = src else {
        return false;
    };
    let (mut gm, gs) = lock_pair(my, sid);
    let Some(mut gs) = gs else {
        return false;
    };
    if !gm.is_empty() {
        return true;
    }
    let from: &CpuSched = &percpu::get(sid).sched;
    if gs.len() + (!from.running_idle() as usize) < 2 {
        return false;
    }
    let now = time::ticks();
    let Some(t) = gs.take_movable(|t| now >= t.affine_until.load(Ordering::Relaxed)) else {
        return false;
    };
    let from_min = from.update_min_vruntime(&gs, now);
    from.publish(&gs);
    rebase_vruntime(&t, from_min, &me.sched, &gm, now);
    t.cpu.store(my, Ordering::Release);
    gm.insert(t);
    me.sched.publish(&gm);
    me.sched.migrations.fetch_add(1, Ordering::Relaxed);
    true
}
