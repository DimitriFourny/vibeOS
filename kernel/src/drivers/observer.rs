//! Readiness hook shared by the driver objects that userspace will wait on (`Display`,
//! `InputQueue`).
//!
//! The handle layer (`object::display`, `object::input_queue`) registers one callback per
//! object; the driver calls it whenever the object's state changes in a way that can make a
//! waiter ready (events queued, present completed, mode changed). The callback runs in
//! whatever context the change happened in — often an IRQ handler — so it must be short and
//! must not block: typically it sets a signal bit on the kernel object and wakes its waiters.
//! It must not call back into the object's registry (e.g. `input::subscribe`), which may be
//! locked around the call, nor into its own slot.
//!
//! The callback runs under the slot's lock, so once `set(None)` returns no call is in
//! progress or can start: the owner may then free whatever `ctx` points to.

use crate::sync::SpinLock;

/// `(callback, context)`; `context` is passed back verbatim.
#[derive(Clone, Copy)]
pub struct Observer {
    pub func: fn(ctx: usize),
    pub ctx: usize,
}

/// A single optional observer slot.
pub struct ObserverSlot(SpinLock<Option<Observer>>);

impl ObserverSlot {
    pub const fn new() -> Self {
        Self(SpinLock::new(None))
    }

    /// Installs (or with `None`, removes) the observer. Returns the previous one, which is not
    /// running any more (and will not be called again) when this returns.
    pub fn set(&self, obs: Option<Observer>) -> Option<Observer> {
        core::mem::replace(&mut *self.0.lock(), obs)
    }

    /// Calls the observer, if any. Under the slot lock: a concurrent `set` waits for the call
    /// to finish (the callback must not touch this slot).
    pub fn notify(&self) {
        let g = self.0.lock();
        if let Some(o) = *g {
            (o.func)(o.ctx);
        }
    }
}

impl Default for ObserverSlot {
    fn default() -> Self {
        Self::new()
    }
}

crate::ktest!(
    fn observer_slot_set_waits_for_running_notification() {
        use core::sync::atomic::{AtomicU32, Ordering};
        static SLOT: ObserverSlot = ObserverSlot::new();
        static STATE: AtomicU32 = AtomicU32::new(0);
        fn slow(_ctx: usize) {
            STATE.store(1, Ordering::Release);
            let t = crate::time::Instant::now();
            while t.elapsed() < core::time::Duration::from_millis(5) {
                core::hint::spin_loop();
            }
            STATE.store(2, Ordering::Release);
        }
        if crate::percpu::online_count() < 2 {
            crate::kprint!("  needs 2 CPUs, skipped\n");
            return;
        }
        // Both sides pinned to different CPUs: with free threads (which may migrate) they
        // could end up on one CPU and never overlap.
        let mut cpus = crate::percpu::online_cpus().map(|c| c.id());
        let (a, b) = (cpus.next().expect("cpu"), cpus.next().expect("second cpu"));
        STATE.store(0, Ordering::Release);
        SLOT.set(Some(Observer { func: slow, ctx: 0 }));
        let notifier = crate::sched::spawn_on(b, "ktest-notify", || SLOT.notify()).expect("spawn");
        let setter = crate::sched::spawn_on(a, "ktest-set", || {
            while STATE.load(Ordering::Acquire) == 0 {
                core::hint::spin_loop();
            }
            // The notification is running on the other CPU: removing the observer must wait
            // for it (its context could be freed right after `set` returns).
            SLOT.set(None);
            assert_eq!(
                STATE.load(Ordering::Acquire),
                2,
                "set(None) returned during a call"
            );
        })
        .expect("spawn");
        setter.join();
        notifier.join();
    }
);
