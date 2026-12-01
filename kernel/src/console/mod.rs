//! Kernel console and logging (`error!`, `warn!`, `info!`, `debug!`).
//!
//! Output goes to the UART named by `/chosen/stdout-path` (PL011). Lines are timestamped with
//! the time since kernel entry and the CPU number, and written under a lock so lines from
//! different CPUs never interleave.
//!
//! # Transmit path
//! Every UART register access is slow (a VM exit under virtualization: a 4 KiB burst costs
//! ~10 ms), so long output must not be written with interrupts masked. Once the UART
//! interrupt is set up ([`start_async`]), output goes through a ring buffer ([`TX_RING`]
//! bytes) drained by the `console-tx` kernel thread one FIFO burst at a time (interrupts
//! masked for ~16 register writes); while the FIFO is busy it sleeps on the TX interrupt.
//! * Userspace output ([`write_bytes`]) is copied into the ring and blocks while the ring is
//!   full (back-pressure); it may use only [`USER_LIMIT`] bytes of it.
//! * Kernel log lines never block and never reorder: if the ring is empty they are written
//!   directly (as before the ring existed: short), else appended after the pending output
//!   (draining a little synchronously if even the kernel reserve is full).
//! * Early boot (no thread yet), panics and power off write synchronously, flushing the ring
//!   first so nothing queued is lost.

pub mod pl011;
#[cfg(feature = "selftest")]
mod tests;

use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};

use crate::dtb::Fdt;
use crate::mm::layout::DIRECT_MAP_BASE;
use crate::mm::mmio::MmioRegion;
use crate::sync::{SpinLock, WaitQueue};
use pl011::Pl011;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
#[repr(u8)]
pub enum Level {
    Error = 1,
    Warn = 2,
    Info = 3,
    Debug = 4,
}

static MAX_LEVEL: AtomicU8 = AtomicU8::new(Level::Info as u8);
static CONSOLE: SpinLock<Console> = SpinLock::new(Console {
    uart: None,
    ring: [0; TX_RING],
    head: 0,
    len: 0,
    pending_lf: false,
});
/// Copy of the UART base for the panic path (which must not wait on the console lock).
static RAW_BASE: AtomicUsize = AtomicUsize::new(0);

/// Transmit ring size.
pub const TX_RING: usize = 16 * 1024;
/// Userspace output may fill the ring up to here; the rest is kept for kernel log lines.
pub const USER_LIMIT: usize = TX_RING - 4096;
/// The drain thread runs (output is asynchronous).
static ASYNC: AtomicBool = AtomicBool::new(false);
/// Mirror of the ring's fill level (lock-free wait conditions).
static QUEUED: AtomicUsize = AtomicUsize::new(0);
/// The TX interrupt fired since the drain thread armed it.
static TX_IRQ: AtomicBool = AtomicBool::new(false);
/// The drain thread waits here (for output, or for the TX interrupt).
static DRAIN: WaitQueue = WaitQueue::new();
/// Userspace writers wait here for room in the ring.
static ROOM: WaitQueue = WaitQueue::new();
/// Set by [`flush`]: the drain thread stops taking the lock (it would otherwise win it
/// again and again, a burst at a time, and starve the flushing CPU's `try_lock`).
static FLUSHING: AtomicBool = AtomicBool::new(false);
/// The drain thread gives up the CPU after draining this long without a break (it is
/// CPU-bound while the ring holds data: every UART register write is a VM exit), so a
/// flood delays other threads on its CPU by about this much, whatever the scheduling policy.
const DRAIN_YIELD_NS: u64 = 1_000_000;
static ROOM_WAITERS: AtomicUsize = AtomicUsize::new(0);

/// The UART and the transmit ring (bytes not yet written to the UART).
struct Console {
    uart: Option<Pl011>,
    ring: [u8; TX_RING],
    head: usize,
    len: usize,
    /// The CR of a CRLF ended the last burst; its LF goes first in the next one.
    pending_lf: bool,
}

impl Console {
    /// Appends as much of `b` as fits below `limit` bytes queued; returns how much.
    fn push(&mut self, b: &[u8], limit: usize) -> usize {
        let n = b.len().min(limit.saturating_sub(self.len));
        let mut tail = (self.head + self.len) % TX_RING;
        let mut done = 0;
        while done < n {
            let k = (n - done).min(TX_RING - tail);
            self.ring[tail..tail + k].copy_from_slice(&b[done..done + k]);
            done += k;
            tail = (tail + k) % TX_RING;
        }
        self.len += n;
        QUEUED.store(self.len, Ordering::Relaxed);
        n
    }

    fn idle(&self) -> bool {
        self.len == 0 && !self.pending_lf
    }

    /// One FIFO burst from the ring. The FIFO must be empty.
    fn burst(&mut self) {
        let Some(uart) = self.uart else { return };
        let (ring, head, len) = (&self.ring, &mut self.head, &mut self.len);
        let mut next = || {
            if *len == 0 {
                return None;
            }
            let b = ring[*head];
            *head = (*head + 1) % TX_RING;
            *len -= 1;
            Some(b)
        };
        uart.write_burst(&mut next, &mut self.pending_lf);
        QUEUED.store(self.len, Ordering::Relaxed);
    }

    /// Writes ring bytes synchronously (polling the FIFO) until at most `keep` remain.
    fn drain_sync(&mut self, keep: usize) {
        let Some(uart) = self.uart else {
            self.len = 0;
            self.pending_lf = false;
            QUEUED.store(0, Ordering::Relaxed);
            return;
        };
        while self.len > keep || (keep == 0 && self.pending_lf) {
            while !uart.tx_empty() {
                core::hint::spin_loop();
            }
            self.burst();
        }
    }
}

/// QEMU `virt` PL011; used only if the device tree does not name a usable console.
const FALLBACK_UART_PA: usize = 0x0900_0000;
/// The boot page tables map the first GiB of physical space as device memory.
const EARLY_DEVICE_LIMIT: usize = 1 << 30;

fn install(regs: MmioRegion) {
    RAW_BASE.store(regs.base().as_usize(), Ordering::Release);
    let uart = Pl011::new(regs);
    uart.init();
    CONSOLE.lock().uart = Some(uart);
}

/// Physical address of the console UART from `/chosen/stdout-path`.
pub fn uart_from_dtb(fdt: &Fdt) -> Option<(usize, usize)> {
    let path = fdt.chosen()?.prop_str("stdout-path")?;
    let path = path.split(':').next()?;
    let node = if path.starts_with('/') {
        fdt.find_path(path)
    } else {
        fdt.alias(path).and_then(|p| fdt.find_path(p))
    }?;
    if !node.is_compatible("arm,pl011") {
        return None;
    }
    let (pa, len) = node.reg().next()?;
    Some((pa as usize, len as usize))
}

/// Earliest console: through the boot device mapping, before the real page tables exist.
pub fn early_init(fdt: Option<&Fdt>) {
    let pa = fdt
        .and_then(uart_from_dtb)
        .map(|(pa, _)| pa)
        .filter(|&pa| pa < EARLY_DEVICE_LIMIT)
        .unwrap_or(FALLBACK_UART_PA);
    // SAFETY: the boot page tables map [0, 1 GiB) of physical space as device memory at
    // DIRECT_MAP_BASE until `swap_uart` installs the final mapping.
    install(unsafe { MmioRegion::from_raw(DIRECT_MAP_BASE + pa, 0x1000) });
}

/// Runs `switch` (the page-table switch) with the console locked and installs the UART mapping
/// it returns, so no output can hit the old mapping after it disappears.
pub fn swap_uart(regs: MmioRegion, switch: impl FnOnce()) {
    let mut c = CONSOLE.lock();
    switch();
    RAW_BASE.store(regs.base().as_usize(), Ordering::Release);
    c.uart = Some(Pl011::new(regs));
}

pub fn set_max_level(level: Level) {
    MAX_LEVEL.store(level as u8, Ordering::Relaxed);
}

#[inline]
pub fn enabled(level: Level) -> bool {
    level as u8 <= MAX_LEVEL.load(Ordering::Relaxed)
}

fn header(w: &mut impl Write, level: Level) -> fmt::Result {
    let ns = crate::time::now_ns();
    let tag = match level {
        Level::Error => "E",
        Level::Warn => "W",
        Level::Info => "I",
        Level::Debug => "D",
    };
    write!(
        w,
        "[{:4}.{:06} {}{}] ",
        ns / 1_000_000_000,
        (ns / 1000) % 1_000_000,
        tag,
        crate::percpu::id()
    )
}

/// Collects formatter output so the UART is written in FIFO-sized bursts rather than one
/// burst per formatting fragment. With output still queued in the ring, appends to it instead
/// (so the line comes out after it), draining synchronously only if the ring is full.
struct Buffered<'a> {
    con: &'a mut Console,
    buf: [u8; 128],
    len: usize,
}

impl<'a> Buffered<'a> {
    fn new(con: &'a mut Console) -> Self {
        Self {
            con,
            buf: [0; 128],
            len: 0,
        }
    }

    fn flush(&mut self) {
        let mut b = &self.buf[..self.len];
        self.len = 0;
        if self.con.idle() {
            if let Some(uart) = self.con.uart {
                uart.write_bytes(b);
            }
            return;
        }
        while !b.is_empty() {
            let n = self.con.push(b, TX_RING);
            b = &b[n..];
            if !b.is_empty() {
                self.con.drain_sync(TX_RING - b.len().min(TX_RING));
            }
        }
    }
}

impl Write for Buffered<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for &b in s.as_bytes() {
            if self.len == self.buf.len() {
                self.flush();
            }
            self.buf[self.len] = b;
            self.len += 1;
        }
        Ok(())
    }
}

/// Backend of the logging macros.
pub fn log(level: Level, args: fmt::Arguments) {
    if !enabled(level) {
        return;
    }
    let mut c = CONSOLE.lock();
    let mut w = Buffered::new(&mut c);
    let _ = header(&mut w, level);
    let _ = w.write_fmt(args);
    let _ = w.write_str("\n");
    w.flush();
}

/// Writes text without a header (test runner output, markers).
pub fn write_raw(args: fmt::Arguments) {
    let mut c = CONSOLE.lock();
    let mut w = Buffered::new(&mut c);
    let _ = w.write_fmt(args);
    w.flush();
}

/// Writes raw bytes (userspace console output: arbitrary, possibly non-UTF-8 data). Thread
/// context: once output is asynchronous, blocks while the ring is full; gives up early (and
/// returns how much it queued) if the calling process is being killed.
pub fn write_bytes(b: &[u8]) -> usize {
    if !ASYNC.load(Ordering::Acquire) {
        // Early boot: synchronous, a FIFO burst at a time per lock hold.
        for chunk in b.chunks(128) {
            let c = CONSOLE.lock();
            if let Some(uart) = c.uart {
                uart.write_bytes(chunk);
            }
        }
        return b.len();
    }
    let mut done = 0;
    while done < b.len() {
        let (n, was_empty) = {
            let mut c = CONSOLE.lock();
            let was_empty = c.len == 0;
            (c.push(&b[done..], USER_LIMIT), was_empty)
        };
        if n > 0 && was_empty {
            DRAIN.wake_all();
        }
        done += n;
        if n == 0 {
            if crate::proc::current_should_stop() {
                break;
            }
            let want = (b.len() - done).min(USER_LIMIT / 4);
            ROOM_WAITERS.fetch_add(1, Ordering::AcqRel);
            ROOM.wait_until(|| {
                QUEUED.load(Ordering::Acquire) + want <= USER_LIMIT
                    || crate::proc::current_should_stop()
            });
            ROOM_WAITERS.fetch_sub(1, Ordering::AcqRel);
        }
    }
    done
}

/// Body of the `console-tx` thread: writes the ring out a FIFO burst at a time, sleeping while
/// it is empty or while the FIFO is busy (until the TX interrupt).
fn drain_thread() {
    loop {
        DRAIN.wait_until(|| {
            QUEUED.load(Ordering::Acquire) != 0 && !FLUSHING.load(Ordering::Acquire)
        });
        let mut since = crate::time::now_ns();
        loop {
            if FLUSHING.load(Ordering::Acquire) {
                break;
            }
            if crate::time::now_ns().saturating_sub(since) >= DRAIN_YIELD_NS {
                crate::sched::yield_now();
                since = crate::time::now_ns();
            }
            let busy = {
                let mut c = CONSOLE.lock();
                if c.idle() {
                    break;
                }
                let Some(uart) = c.uart else { break };
                // A stale TX interrupt must not count as "FIFO drained".
                uart.take_tx_irq();
                if uart.tx_empty() {
                    c.burst();
                    false
                } else {
                    TX_IRQ.store(false, Ordering::Release);
                    uart.set_tx_irq(true);
                    true
                }
            };
            if busy {
                // The FIFO is still sending: sleep until it signals room (the timeout only
                // guards against a UART that never raises the interrupt).
                DRAIN.wait_timeout(
                    || TX_IRQ.load(Ordering::Acquire),
                    core::time::Duration::from_millis(20),
                );
                since = crate::time::now_ns();
                continue;
            }
            if ROOM_WAITERS.load(Ordering::Acquire) != 0
                && QUEUED.load(Ordering::Acquire) <= USER_LIMIT * 3 / 4
            {
                ROOM.wake_all();
            }
        }
        if ROOM_WAITERS.load(Ordering::Acquire) != 0 {
            ROOM.wake_all();
        }
    }
}

/// UART interrupt, transmit side (IRQ context): the FIFO has room again.
pub fn tx_irq() {
    let c = CONSOLE.lock();
    let Some(uart) = c.uart else { return };
    if uart.take_tx_irq() {
        uart.set_tx_irq(false);
        drop(c);
        TX_IRQ.store(true, Ordering::Release);
        DRAIN.wake_all();
    }
}

/// Switches userspace output to the ring and its drain thread. Called once the UART interrupt
/// is registered (it wakes the thread while the FIFO is busy).
pub fn start_async() {
    match crate::sched::spawn("console-tx", drain_thread) {
        Ok(_) => ASYNC.store(true, Ordering::Release),
        Err(_) => crate::warn!("console: no drain thread, output stays synchronous"),
    }
}

/// Writes everything queued, synchronously (power off, reset, panic); the drain thread stops
/// for good. Gives up after 500 ms if the console lock cannot be had (a CPU died holding it).
pub fn flush() {
    FLUSHING.store(true, Ordering::Release);
    // A holder releases within a burst or a log line; one that never does (a CPU stopped
    // holding it, or this CPU panicking inside a console call) must not hang the power off:
    // give up after 500 ms (or many attempts, before the clock is set up).
    let start = crate::time::now_ns();
    for _ in 0..100_000_000u32 {
        if crate::time::now_ns().saturating_sub(start) >= 500_000_000 {
            return;
        }
        if let Some(mut c) = CONSOLE.try_lock() {
            c.drain_sync(0);
            return;
        }
        core::hint::spin_loop();
    }
}

/// Enables UART receive interrupts.
pub fn rx_enable() {
    if let Some(u) = CONSOLE.lock().uart.as_ref() {
        u.enable_rx();
    }
}

/// Drains received bytes into `f` and acknowledges the RX interrupt (IRQ context).
pub fn rx_drain(mut f: impl FnMut(u8)) {
    if let Some(u) = CONSOLE.lock().uart.as_ref() {
        // Acknowledge first: a byte arriving after the last FIFO-empty check re-raises the
        // interrupt. Acknowledging after draining would clear its interrupt and leave it in
        // the FIFO until the next byte arrives (a lost Enter at the shell prompt).
        u.ack_rx();
        while let Some(b) = u.read_byte() {
            f(b);
        }
    }
}

/// Panic-path output: never blocks on the console lock (another CPU may hold it forever).
/// The first call writes out what is still queued in the ring, if the lock can be had.
pub fn panic_write(args: fmt::Arguments) {
    static FLUSHED: AtomicBool = AtomicBool::new(false);
    if !FLUSHED.swap(true, Ordering::AcqRel) {
        flush();
    }
    let base = RAW_BASE.load(Ordering::Acquire);
    if base == 0 {
        return;
    }
    // SAFETY: RAW_BASE always holds the currently installed (mapped) UART window.
    let mut uart = Pl011::new(unsafe { MmioRegion::from_raw(base, 0x1000) });
    let _ = uart.write_fmt(args);
}

#[macro_export]
macro_rules! log {
    ($lvl:expr, $($arg:tt)*) => {
        $crate::console::log($lvl, format_args!($($arg)*))
    };
}

#[macro_export]
macro_rules! error {
    ($($arg:tt)*) => { $crate::console::log($crate::console::Level::Error, format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! warn {
    ($($arg:tt)*) => { $crate::console::log($crate::console::Level::Warn, format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! info {
    ($($arg:tt)*) => { $crate::console::log($crate::console::Level::Info, format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! debug {
    ($($arg:tt)*) => {
        if $crate::console::enabled($crate::console::Level::Debug) {
            $crate::console::log($crate::console::Level::Debug, format_args!($($arg)*))
        }
    };
}

/// Unprefixed console output (used by the test runner for its machine-parsable lines).
#[macro_export]
macro_rules! kprint {
    ($($arg:tt)*) => { $crate::console::write_raw(format_args!($($arg)*)) };
}
