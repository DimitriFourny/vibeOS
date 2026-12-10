//! The serial console as a kernel object: a byte stream userspace reads with `FILE_READ`
//! (non-blocking; wait for `READABLE`) and writes with `FILE_WRITE`.
//!
//! Input is interrupt driven: UART and USB ACM receive into the same bounded ring buffer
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
    fn new() -> Self {
        let mut ring = VecDeque::new();
        // RX runs in interrupt context and must never grow the allocation.
        ring.reserve(RING);
        Self {
            koid: new_koid(),
            signals: SignalState::new(0),
            ring: SpinLock::new(ring),
        }
    }

    fn receive(&self, bytes: &[u8]) -> usize {
        let mut ring = self.ring.lock();
        let n = bytes.len().min(RING - ring.len());
        ring.extend(&bytes[..n]);
        if n > 0 {
            self.signals.update(0, signals::READABLE);
        }
        n
    }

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
        let n = crate::console::write_bytes(buf);
        crate::drivers::apple::dwc2::console_write(&buf[..n]);
        Ok(n)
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

/// Registers the shared console stream for a non-UART input transport, too.
pub fn register_input() {
    CONSOLE.call_once(|| Arc::new(Console::new()));
}

/// USB and UART input use the same bounded queue and READABLE signal.
pub fn receive_input(bytes: &[u8]) -> usize {
    let Some(c) = CONSOLE.get() else { return 0 };
    c.receive(bytes)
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
    register_input();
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

crate::ktest!(
    fn usb_acm_console_input_bounds_and_signals() {
        // A private console leaves QEMU's live UART input untouched.
        let console = Console::new();
        let capacity = console.ring.lock().capacity();
        let mut small = [0; 2];
        assert_eq!(console.read(&mut small), Err(Error::SHOULD_WAIT));
        assert_eq!(console.receive(b"a\0\x03\n"), 4);
        assert_eq!(console.signals.get(), signals::READABLE);
        assert_eq!(console.read(&mut small), Ok(2));
        assert_eq!(&small, b"a\0");
        assert_eq!(console.signals.get(), signals::READABLE);
        assert_eq!(console.read(&mut small), Ok(2));
        assert_eq!(&small, b"\x03\n");
        assert_eq!(console.signals.get(), 0);

        let mut bytes = alloc::vec![0xa5; RING + 1];
        assert_eq!(console.receive(&bytes), RING);
        assert_eq!(console.receive(b"lost"), 0);
        assert_eq!(console.read(&mut bytes[..3]), Ok(3));
        assert_eq!(&bytes[..3], &[0xa5; 3]);
        assert_eq!(console.receive(b"xyz!"), 3);
        assert_eq!(console.read(&mut bytes), Ok(RING));
        assert!(bytes[..RING - 3].iter().all(|b| *b == 0xa5));
        assert_eq!(&bytes[RING - 3..RING], b"xyz");
        assert_eq!(console.signals.get(), 0);
        assert_eq!(console.ring.lock().capacity(), capacity);
        assert_eq!(console.receive(&[]), 0);
        assert_eq!(console.read(&mut small), Err(Error::SHOULD_WAIT));
    }
);
