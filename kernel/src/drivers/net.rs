//! Network interface devices: the [`NetDevice`] trait and a registry the network subsystem
//! (`crate::net`) takes its interface from. Backed by virtio-net.
//!
//! Both directions are interrupt driven: a device calls [`wake`] (from its IRQ handler) when frames arrived, transmit room came back after
//! the queue was full, or the link changed. All frame handling happens in the network
//! thread, never in IRQ context. Received frames that find no buffer are dropped by the
//! device (QEMU counts them); transmits that find the ring full are refused (`tx_slot`
//! returns `None`) and the stack retries once room comes back.

use crate::sync::SpinLock;
use alloc::vec::Vec;

pub trait NetDevice: Send + Sync {
    fn name(&self) -> &str;
    fn mac(&self) -> [u8; 6];
    /// Carrier (link status); always true for devices that cannot tell.
    fn link_up(&self) -> bool;
    /// Largest frame payload (IP packet) the device carries.
    fn mtu(&self) -> usize;
    /// Hands every received frame (Ethernet header first) to `f`, at most `budget` of
    /// them, and returns how many. Called by one thread at a time.
    fn receive(&self, budget: usize, f: &mut dyn FnMut(&[u8])) -> usize;
    /// Reserves a buffer for one outgoing frame: `(pointer, capacity >= 1514)`, or `None`
    /// while the transmit ring is full ([`wake`] runs once room is back). Calling it again
    /// without [`tx_commit`](Self::tx_commit) returns the same buffer. The buffer belongs
    /// to the caller until `tx_commit`; callers serialise (the network stack lock), and
    /// whoever turns the pointer into a slice must not keep it past `tx_commit`.
    fn tx_slot(&self) -> Option<(*mut u8, usize)>;
    /// Queues the first `len` bytes of the buffer from `tx_slot`; sent at the next
    /// [`tx_flush`](Self::tx_flush).
    fn tx_commit(&self, len: usize);
    /// Notifies the device of committed frames (one doorbell for a batch).
    fn tx_flush(&self);
    /// Frames dropped by the driver itself (ring overflow, oversized).
    fn rx_dropped(&self) -> u64;
}

static DEVICES: SpinLock<Vec<&'static dyn NetDevice>> = SpinLock::new(Vec::new());

fn same_device(a: &'static dyn NetDevice, b: &'static dyn NetDevice) -> bool {
    core::ptr::eq(
        a as *const dyn NetDevice as *const (),
        b as *const dyn NetDevice as *const (),
    )
}

/// Registers a network device and notifies the network subsystem (supports hot-plug after boot).
pub fn register(dev: &'static dyn NetDevice) {
    let added = {
        let mut list = DEVICES.lock();
        if list.iter().any(|&d| same_device(d, dev)) {
            false
        } else {
            list.push(dev);
            true
        }
    };
    if added {
        crate::net::devices_changed();
    }
}

/// Unregisters a previously registered network device and notifies the network subsystem.
pub fn unregister(dev: &'static dyn NetDevice) {
    let removed = {
        let mut list = DEVICES.lock();
        let before = list.len();
        list.retain(|&d| !same_device(d, dev));
        list.len() != before
    };
    if removed {
        crate::net::devices_changed();
    }
}

/// Snapshot of all currently registered network devices in registration order.
pub fn all() -> Vec<&'static dyn NetDevice> {
    DEVICES.lock().clone()
}

/// The first network device, if any.
pub fn first() -> Option<&'static dyn NetDevice> {
    DEVICES.lock().first().copied()
}

/// Called by drivers (IRQ context) when there is work for the network thread.
pub fn wake() {
    crate::net::kick();
}
