//! Unified input event stream (userspace reads it through `object::input_queue`; the display
//! object's cursor tracking is another subscriber).
//!
//! Drivers (virtio-input) publish batches of [`InputEvent`]s in Linux evdev numbering, exactly
//! as the device reports them, including the `EV_SYN/SYN_REPORT` packet boundaries. Absolute
//! pointer coordinates (`EV_ABS` `ABS_X`/`ABS_Y`) are scaled to primary-display pixels (`value`;
//! the device's raw value is kept in `raw`). Every subscriber gets its own bounded queue:
//!
//! ```ignore
//! let q = input::subscribe();             // Arc<InputQueue>
//! let mut evs = [InputEvent::default(); 32];
//! let n = q.read(&mut evs);               // sleeps until at least one event
//! ```
//!
//! Readiness for a handle-wait mechanism: [`InputQueue::is_readable`] plus
//! [`InputQueue::set_observer`] (called from IRQ context whenever events are queued).
//! If a queue overflows (nobody reading), new events are dropped and a `SYN_DROPPED` event is
//! queued once space frees up, like evdev.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use core::time::Duration;

use super::observer::{Observer, ObserverSlot};
use crate::sync::{SpinLock, WaitQueue};

/// evdev event types and codes used by the kernel (see `linux/input-event-codes.h`).
pub mod ev {
    pub const EV_SYN: u16 = 0x00;
    pub const EV_KEY: u16 = 0x01;
    pub const EV_REL: u16 = 0x02;
    pub const EV_ABS: u16 = 0x03;
    pub const EV_MSC: u16 = 0x04;
    pub const EV_LED: u16 = 0x11;
    pub const EV_REP: u16 = 0x14;
    pub const SYN_REPORT: u16 = 0;
    pub const SYN_DROPPED: u16 = 3;
    pub const REL_X: u16 = 0x00;
    pub const REL_Y: u16 = 0x01;
    pub const REL_WHEEL: u16 = 0x08;
    pub const ABS_X: u16 = 0x00;
    pub const ABS_Y: u16 = 0x01;
    pub const BTN_LEFT: u16 = 0x110;
    pub const BTN_RIGHT: u16 = 0x111;
    pub const BTN_MIDDLE: u16 = 0x112;
    pub const KEY_ESC: u16 = 1;
    pub const KEY_A: u16 = 30;
    pub const KEY_ENTER: u16 = 28;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum DeviceKind {
    #[default]
    Other = 0,
    Keyboard = 1,
    /// Absolute pointer (QEMU `virtio-tablet`): no mouse grab needed.
    Tablet = 2,
    /// Relative pointer.
    Mouse = 3,
}

/// One input event (24 bytes, `repr(C)`: ready to be copied to userspace as is).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct InputEvent {
    /// Kernel monotonic time when the interrupt delivering the event was handled (ns).
    pub time_ns: u64,
    /// Index into [`devices`].
    pub device: u8,
    /// [`DeviceKind`] as `u8`.
    pub kind: u8,
    pub ev_type: u16,
    pub code: u16,
    pub _reserved: u16,
    /// Value; for `EV_ABS` X/Y scaled to display pixels.
    pub value: i32,
    /// Value as delivered by the device.
    pub raw: i32,
}

impl InputEvent {
    pub fn kind(&self) -> DeviceKind {
        match self.kind {
            1 => DeviceKind::Keyboard,
            2 => DeviceKind::Tablet,
            3 => DeviceKind::Mouse,
            _ => DeviceKind::Other,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AbsInfo {
    pub min: i32,
    pub max: i32,
    pub fuzz: i32,
    pub flat: i32,
    pub res: i32,
}

#[derive(Clone, Debug)]
pub struct InputDeviceInfo {
    pub id: u8,
    pub kind: DeviceKind,
    pub name: String,
    /// `ABS_X`, `ABS_Y` ranges for absolute pointers.
    pub abs: [Option<AbsInfo>; 2],
    /// Number of `EV_KEY` codes the device can send.
    pub keys: u32,
    /// `(bustype, vendor, product, version)`.
    pub ids: (u16, u16, u16, u16),
}

/// Scales a raw absolute value in `[min, max]` to `[0, size)` with rounding, so that QEMU's
/// `pixel * 0x7fff / size` encoding round-trips exactly.
pub fn scale_abs(v: i32, info: &AbsInfo, size: u32) -> i32 {
    let range = info.max as i64 - info.min as i64;
    if range <= 0 || size == 0 {
        return v;
    }
    let off = (v as i64 - info.min as i64).clamp(0, range);
    ((off * size as i64 + range / 2) / range).min(size as i64 - 1) as i32
}

const QUEUE_CAP: usize = 1024;

struct Ring {
    buf: Vec<InputEvent>,
    head: usize,
    len: usize,
    overflowed: bool,
}

impl Ring {
    fn push(&mut self, e: InputEvent) -> bool {
        if self.len == self.buf.len() {
            return false;
        }
        let i = (self.head + self.len) % self.buf.len();
        self.buf[i] = e;
        self.len += 1;
        true
    }
}

/// A subscriber's bounded event queue.
pub struct InputQueue {
    ring: SpinLock<Ring>,
    wq: WaitQueue,
    observer: ObserverSlot,
    dropped: AtomicU64,
}

impl InputQueue {
    fn new() -> Self {
        Self {
            ring: SpinLock::new(Ring {
                buf: alloc::vec![InputEvent::default(); QUEUE_CAP],
                head: 0,
                len: 0,
                overflowed: false,
            }),
            wq: WaitQueue::new(),
            observer: ObserverSlot::new(),
            dropped: AtomicU64::new(0),
        }
    }

    fn push_batch(&self, evs: &[InputEvent]) {
        {
            let mut r = self.ring.lock();
            if r.overflowed && r.len + 1 < r.buf.len() {
                let mut d = evs[0];
                d.ev_type = ev::EV_SYN;
                d.code = ev::SYN_DROPPED;
                d.value = 0;
                d.raw = 0;
                r.push(d);
                r.overflowed = false;
            }
            for e in evs {
                if !r.push(*e) {
                    r.overflowed = true;
                    self.dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        self.wq.wake_all();
        self.observer.notify();
    }

    /// Copies up to `out.len()` queued events, oldest first, without blocking.
    pub fn try_read(&self, out: &mut [InputEvent]) -> usize {
        let mut r = self.ring.lock();
        let n = r.len.min(out.len());
        for o in out.iter_mut().take(n) {
            *o = r.buf[r.head];
            r.head = (r.head + 1) % r.buf.len();
        }
        r.len -= n;
        n
    }

    /// Sleeps until at least one event is queued, then reads like [`try_read`](Self::try_read).
    pub fn read(&self, out: &mut [InputEvent]) -> usize {
        if out.is_empty() {
            return 0;
        }
        loop {
            let n = self.try_read(out);
            if n > 0 {
                return n;
            }
            self.wq.wait_until(|| self.is_readable());
        }
    }

    /// Like [`read`](Self::read) but gives up after `timeout` (returns 0).
    pub fn read_timeout(&self, out: &mut [InputEvent], timeout: Duration) -> usize {
        let n = self.try_read(out);
        if n > 0 || out.is_empty() {
            return n;
        }
        self.wq.wait_timeout(|| self.is_readable(), timeout);
        self.try_read(out)
    }

    pub fn is_readable(&self) -> bool {
        self.ring.lock().len > 0
    }

    pub fn len(&self) -> usize {
        self.ring.lock().len
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Events lost to overflow so far.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Readiness callback, see the module docs.
    pub fn set_observer(&self, obs: Option<Observer>) {
        self.observer.set(obs);
    }
}

static SUBSCRIBERS: SpinLock<Vec<Arc<InputQueue>>> = SpinLock::new(Vec::new());
static DEVICES: SpinLock<Vec<InputDeviceInfo>> = SpinLock::new(Vec::new());
static EVENTS: AtomicU64 = AtomicU64::new(0);

/// Creates a new queue that receives every event published from now on.
pub fn subscribe() -> Arc<InputQueue> {
    let q = Arc::new(InputQueue::new());
    SUBSCRIBERS.lock().push(q.clone());
    q
}

pub fn unsubscribe(q: &Arc<InputQueue>) {
    SUBSCRIBERS.lock().retain(|s| !Arc::ptr_eq(s, q));
}

/// Input devices found so far.
pub fn devices() -> Vec<InputDeviceInfo> {
    DEVICES.lock().clone()
}

/// Events published since boot (all devices).
pub fn event_count() -> u64 {
    EVENTS.load(Ordering::Relaxed)
}

/// Driver side: registers a device and returns its id (`info.id` is overwritten).
pub fn register_device(mut info: InputDeviceInfo) -> u8 {
    let mut d = DEVICES.lock();
    info.id = d.len() as u8;
    let id = info.id;
    d.push(info);
    id
}

/// Driver side: delivers a batch to every subscriber. IRQ-safe.
pub fn publish(evs: &[InputEvent]) {
    if evs.is_empty() {
        return;
    }
    EVENTS.fetch_add(evs.len() as u64, Ordering::Relaxed);
    // Filter before all subscribers, including the display cursor observer.
    // Forward contiguous runs so the normal (awake) path retains batch notification.
    let mut start = 0;
    for (i, e) in evs.iter().enumerate() {
        if !super::apple::backlight::filter_input(e) {
            deliver(&evs[start..i]);
            start = i + 1;
        }
    }
    deliver(&evs[start..]);
}

/// For GPIO keys that passed the wake filter before applying their local power action.
pub(super) fn publish_unfiltered(evs: &[InputEvent]) {
    EVENTS.fetch_add(evs.len() as u64, Ordering::Relaxed);
    deliver(evs);
}

fn deliver(evs: &[InputEvent]) {
    if evs.is_empty() {
        return;
    }
    let subs = SUBSCRIBERS.lock();
    for q in subs.iter() {
        q.push_batch(evs);
    }
}
