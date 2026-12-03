//! The serial console as a kernel object: a byte stream userspace reads with `FILE_READ`
//! (non-blocking; wait for `READABLE`) and writes with `FILE_WRITE`.
//!
//! Input is interrupt driven: the PL011 RX interrupt drains the UART FIFO into a ring buffer
//! and asserts `READABLE`. Output goes through the console's transmit ring (`console`),
//! blocking while it is full. Nothing polls.

use alloc::collections::VecDeque;
use alloc::sync::Arc;

use vibe_abi::{obj, rights, signals};

use crate::object::{Error, KResult, KernelObject, ObjRef, SignalState, new_koid};
use crate::sync::{Once, SpinLock};
use crate::{dtb, irq};

pub const RIGHTS: u32 = rights::BASIC | rights::READ | rights::WRITE;
/// Bytes buffered before input is dropped (nobody reading).
const RING: usize = 4096;

pub struct Console {
    koid: u64,
    signals: SignalState,
    ring: SpinLock<VecDeque<u8>>,
}

static CONSOLE: Once<Arc<Console>> = Once::new();
/// The UART's interrupt, once registered (self-tests hold it back at the interrupt controller).
#[cfg(feature = "selftest")]
static INTID: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(u32::MAX);

impl Console {
    /// Non-blocking read: `SHOULD_WAIT` if no input is buffered.
    pub fn read(&self, buf: &mut [u8]) -> KResult<usize> {
        let mut r = self.ring.lock();
        if r.is_empty() {
            return Err(Error::SHOULD_WAIT);
        }
        let n = buf.len().min(r.len());
        for (d, s) in buf.iter_mut().zip(r.drain(..n)) {
            *d = s;
        }
        if r.is_empty() {
            self.signals.update(signals::READABLE, 0);
        }
        Ok(n)
    }

    /// Queues `buf` for output, blocking while the console's transmit ring is full; fewer
    /// bytes only if the caller is being killed.
    pub fn write(&self, buf: &[u8]) -> KResult<usize> {
        Ok(crate::console::write_bytes(buf))
    }

    fn rx(&self) {
        let mut r = self.ring.lock();
        let mut got = false;
        crate::console::rx_drain(|b| {
            if r.len() < RING {
                r.push_back(b);
                got = true;
            }
        });
        if got {
            self.signals.update(0, signals::READABLE);
        }
    }
}

impl KernelObject for Console {
    fn obj_type(&self) -> u32 {
        obj::CONSOLE
    }
    fn koid(&self) -> u64 {
        self.koid
    }
    fn signals(&self) -> Option<&SignalState> {
        Some(&self.signals)
    }
}

fn uart_irq(_intid: u32, _ctx: usize) {
    if let Some(c) = CONSOLE.get() {
        c.rx();
    }
    crate::console::tx_irq();
}

/// Finds the console UART's interrupt, creates the console object and enables input.
pub fn init() {
    let fdt = dtb::get();
    let Some(node) = fdt
        .chosen()
        .and_then(|c| c.prop_str("stdout-path"))
        .and_then(|p| p.split(':').next())
        .and_then(|p| {
            if p.starts_with('/') {
                fdt.find_path(p)
            } else {
                fdt.alias(p).and_then(|a| fdt.find_path(a))
            }
        })
        .filter(|n| n.is_compatible("arm,pl011"))
    else {
        return;
    };
    let Some(spec) = node.interrupts().next() else {
        return;
    };
    let mut ring = VecDeque::new();
    ring.reserve(RING);
    let _ = CONSOLE.set(Arc::new(Console {
        koid: new_koid(),
        signals: SignalState::new(0),
        ring: SpinLock::new(ring),
    }));
    if irq::register_spec(spec, uart_irq, 0).is_err() {
        crate::warn!(
            "console: UART interrupt {} unavailable, no input",
            spec.intid
        );
        return;
    }
    #[cfg(feature = "selftest")]
    INTID.store(spec.intid, core::sync::atomic::Ordering::Relaxed);
    crate::console::rx_enable();
    // With the interrupt available, output can be drained by a thread that sleeps on it.
    crate::console::start_async();
}

/// Self-tests: the UART's interrupt, if registered.
#[cfg(feature = "selftest")]
pub fn uart_intid() -> Option<u32> {
    let i = INTID.load(core::sync::atomic::Ordering::Relaxed);
    (i != u32::MAX).then_some(i)
}

/// The console object, if console input is available.
pub fn get() -> Option<ObjRef> {
    CONSOLE.get().map(|c| c.clone() as ObjRef)
}
