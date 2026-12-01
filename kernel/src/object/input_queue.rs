//! The `InputQueue` kernel object: a subscription to the unified input stream
//! (`drivers::input`) that userspace reads with `INPUT_READ` and waits on (`READABLE`).
//!
//! `READABLE` is asserted by the queue's observer, which the input driver calls from the
//! interrupt handler after queueing events. Reading clears it when the queue is empty and then
//! re-checks, so an event racing with the read is never left unsignalled.

use alloc::sync::Arc;
use alloc::vec::Vec;

use vibe_abi::{AbsAxis, InputDeviceInfo, InputQueueInfo, input as iabi, obj, rights, signals};

use super::{Error, KResult, KernelObject, SignalState, new_koid};
use crate::drivers::input::{self, AbsInfo, InputEvent, InputQueue};
use crate::drivers::observer::Observer;

/// Rights of the handle init receives.
pub const RIGHTS: u32 = rights::BASIC | rights::READ;

pub struct InputQueueObj {
    koid: u64,
    signals: SignalState,
    q: Arc<InputQueue>,
}

fn notify(ctx: usize) {
    // SAFETY: `ctx` is the address of the `InputQueueObj` owning the subscription; `Drop`
    // unsubscribes it first, which waits for any notification in progress (the registry lock
    // is held across every notification) and prevents new ones.
    let o = unsafe { &*(ctx as *const InputQueueObj) };
    o.signals.update(0, signals::READABLE);
}

impl InputQueueObj {
    /// A new queue receiving every input event published from now on.
    pub fn new() -> Arc<Self> {
        let o = Arc::new(Self {
            koid: new_koid(),
            signals: SignalState::new(0),
            q: input::subscribe(),
        });
        o.q.set_observer(Some(Observer {
            func: notify,
            ctx: Arc::as_ptr(&o) as usize,
        }));
        if o.q.is_readable() {
            o.signals.update(0, signals::READABLE);
        }
        o
    }

    /// Non-blocking read; `SHOULD_WAIT` when empty.
    pub fn read(&self, out: &mut [InputEvent]) -> KResult<usize> {
        let n = self.q.try_read(out);
        if !self.q.is_readable() {
            self.signals.update(signals::READABLE, 0);
            // An event queued between the check and the clear has already run its
            // notification: assert again.
            if self.q.is_readable() {
                self.signals.update(0, signals::READABLE);
            }
        }
        if n == 0 {
            Err(Error::SHOULD_WAIT)
        } else {
            Ok(n)
        }
    }

    pub fn info(&self) -> InputQueueInfo {
        InputQueueInfo {
            queued: self.q.len() as u32,
            capacity: iabi::QUEUE_CAPACITY as u32,
            dropped: self.q.dropped(),
            devices: input::devices().len() as u32,
            _reserved: 0,
        }
    }
}

impl Drop for InputQueueObj {
    fn drop(&mut self) {
        input::unsubscribe(&self.q);
        self.q.set_observer(None);
    }
}

impl KernelObject for InputQueueObj {
    fn obj_type(&self) -> u32 {
        obj::INPUT_QUEUE
    }
    fn koid(&self) -> u64 {
        self.koid
    }
    fn signals(&self) -> Option<&SignalState> {
        Some(&self.signals)
    }
}

fn axis(a: Option<AbsInfo>) -> AbsAxis {
    match a {
        Some(a) => AbsAxis {
            min: a.min,
            max: a.max,
            res: a.res,
            valid: 1,
        },
        None => AbsAxis::default(),
    }
}

/// Every input device, as ABI records.
pub fn device_infos() -> Vec<InputDeviceInfo> {
    input::devices()
        .iter()
        .map(|d| {
            let mut r = InputDeviceInfo::empty();
            r.id = d.id as u32;
            r.kind = d.kind as u32;
            r.keys = d.keys;
            let n = d.name.len().min(r.name.len());
            r.name[..n].copy_from_slice(&d.name.as_bytes()[..n]);
            r.name_len = n as u32;
            r.abs_x = axis(d.abs[0]);
            r.abs_y = axis(d.abs[1]);
            (r.bustype, r.vendor, r.product, r.version) = d.ids;
            r
        })
        .collect()
}

/// Kernel event -> ABI event (same layout, spelled out so neither side can drift silently).
pub fn to_abi(e: &InputEvent) -> vibe_abi::InputEvent {
    vibe_abi::InputEvent {
        time_ns: e.time_ns,
        device: e.device,
        kind: e.kind,
        ev_type: e.ev_type,
        code: e.code,
        _reserved: 0,
        value: e.value,
        raw: e.raw,
    }
}

const _: () = assert!(core::mem::size_of::<InputEvent>() == 24);
