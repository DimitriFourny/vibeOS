//! One-shot timer objects: assert `SIGNALED` when their deadline passes.
//!
//! Built on the per-CPU kernel timers (`time::timer`): the pending kernel timer holds a `Weak`
//! reference, so an armed timer never keeps a closed timer object alive. A generation number
//! makes a firing that races with `set` harmless.

use alloc::boxed::Box;
use alloc::sync::{Arc, Weak};

use vibe_abi::{obj, signals};

use super::{KernelObject, SignalState, new_koid};
use crate::sync::SpinLock;
use crate::time::Instant;
use crate::time::timer::{self, TimerAction, TimerId};

struct Pending {
    generation: u64,
    id: Option<TimerId>,
}

pub struct Timer {
    koid: u64,
    signals: SignalState,
    pending: SpinLock<Pending>,
}

type Token = (Weak<Timer>, u64);

fn fire(arg: usize) {
    // SAFETY: `arg` came from `Box::into_raw` in `Timer::set`; the kernel timer carrying it
    // fired exactly once, so we own the box now.
    let token = unsafe { Box::from_raw(arg as *mut Token) };
    if let Some(t) = token.0.upgrade() {
        let mut p = t.pending.lock();
        if p.generation == token.1 {
            p.id = None;
            t.signals.update(0, signals::SIGNALED);
        }
    }
}

impl Timer {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            koid: new_koid(),
            signals: SignalState::new(0),
            pending: SpinLock::new(Pending {
                generation: 0,
                id: None,
            }),
        })
    }

    fn disarm(id: TimerId) {
        if let Some(raw) = timer::cancel_take(id) {
            // SAFETY: the cancelled kernel timer never fired, so the box created in `set` is
            // still ours to release.
            drop(unsafe { Box::from_raw(raw as *mut Token) });
        }
    }

    /// Clears `SIGNALED` and arms for `deadline` (`None`: just disarm).
    pub fn set(self: &Arc<Self>, deadline: Option<Instant>) {
        let mut p = self.pending.lock();
        if let Some(id) = p.id.take() {
            Self::disarm(id);
        }
        p.generation += 1;
        self.signals.update(signals::SIGNALED, 0);
        if let Some(d) = deadline {
            let token: Box<Token> = Box::new((Arc::downgrade(self), p.generation));
            let raw = Box::into_raw(token) as usize;
            p.id = Some(timer::add(d, TimerAction::Call(fire, raw)));
        }
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        if let Some(id) = self.pending.lock().id.take() {
            Self::disarm(id);
        }
    }
}

impl KernelObject for Timer {
    fn obj_type(&self) -> u32 {
        obj::TIMER
    }
    fn koid(&self) -> u64 {
        self.koid
    }
    fn signals(&self) -> Option<&SignalState> {
        Some(&self.signals)
    }
}
