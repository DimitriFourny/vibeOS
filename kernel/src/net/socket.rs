//! The socket kernel object (`obj::SOCKET`).

use alloc::sync::Arc;

use vibe_abi::{obj, signals};
use vibe_net::{Kind, Readiness, SocketId};

use crate::object::{KernelObject, SignalState, new_koid};

pub struct Socket {
    koid: u64,
    id: SocketId,
    kind: Kind,
    signals: SignalState,
    /// Creating process (0 for kernel threads).
    pid: u64,
}

pub fn signal_bits(r: Readiness) -> u32 {
    let mut s = 0;
    if r.readable {
        s |= signals::READABLE;
    }
    if r.writable {
        s |= signals::WRITABLE;
    }
    if r.hangup {
        s |= signals::PEER_CLOSED;
    }
    s
}

const ALL: u32 = signals::READABLE | signals::WRITABLE | signals::PEER_CLOSED;

impl Socket {
    /// Wraps stack socket `id` (call with the stack lock held, passing its readiness, so no
    /// readiness change can slip between creation and registration).
    pub fn new(id: SocketId, kind: Kind, ready: Readiness) -> Arc<Socket> {
        let s = Arc::new(Socket {
            koid: new_koid(),
            id,
            kind,
            signals: SignalState::new(signal_bits(ready)),
            pid: crate::proc::current_thread().map_or(0, |t| t.process.pid()),
        });
        if let Some(n) = super::get() {
            n.register(&s);
        }
        s
    }

    pub fn id(&self) -> SocketId {
        self.id
    }

    pub fn pid(&self) -> u64 {
        self.pid
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    pub fn signal_state(&self) -> &SignalState {
        &self.signals
    }

    pub fn set_readiness(&self, r: Readiness) {
        self.signals.update(ALL, signal_bits(r));
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        if let Some(n) = super::get() {
            n.dropped(self.id);
        }
    }
}

impl KernelObject for Socket {
    fn obj_type(&self) -> u32 {
        obj::SOCKET
    }
    fn koid(&self) -> u64 {
        self.koid
    }
    fn signals(&self) -> Option<&SignalState> {
        Some(&self.signals)
    }
}
