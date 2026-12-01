//! The net watch kernel object (`obj::NET_WATCH`): one per watcher, so each has its own
//! level-triggered `SIGNALED` that its owner clears by reading `NET_INFO` through it.

use alloc::sync::Arc;

use vibe_abi::{obj, signals};

use crate::object::{KernelObject, SignalState, new_koid};

pub struct NetWatch {
    koid: u64,
    signals: SignalState,
}

impl NetWatch {
    /// A new watch, registered with the subsystem (if it exists: without one nothing ever
    /// changes, and the watch simply never fires).
    pub fn new() -> Arc<NetWatch> {
        let w = Arc::new(NetWatch {
            koid: new_koid(),
            signals: SignalState::new(0),
        });
        if let Some(n) = super::get() {
            n.add_watch(&w);
        }
        w
    }

    pub(super) fn fire(&self) {
        self.signals.update(0, signals::SIGNALED);
    }

    /// Clears the signal (before the caller reads the state).
    pub fn clear(&self) {
        self.signals.update(signals::SIGNALED, 0);
    }
}

impl KernelObject for NetWatch {
    fn obj_type(&self) -> u32 {
        obj::NET_WATCH
    }
    fn koid(&self) -> u64 {
        self.koid
    }
    fn signals(&self) -> Option<&SignalState> {
        Some(&self.signals)
    }
}
