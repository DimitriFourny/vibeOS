//! Kernel console and logging (`error!`, `warn!`, `info!`, `debug!`).
//!
//! Output goes to the UART named by `/chosen/stdout-path` (PL011). Lines are timestamped with
//! the time since kernel entry and the CPU number.
//!
//! # Transmit path
//! Every UART register access is a VM exit under virtualization, and QEMU's PL011 hands each
//! byte written to its data register to the host synchronously: the write returns once the host
//! took it, so it stalls for as long as the host's end of the serial line is full (its reader
//! descheduled). The transmit FIFO is never seen busy. So no section with interrupts masked
//! writes the data register once the system runs, and none does more than a few register
//! accesses, whatever is queued and however many CPUs log at once:
//! * All output goes through one ring ([`TX_RING`] bytes), in the order it was queued. A kernel
//!   line is formatted first with the lock not held (up to [`LINE_BUF`] bytes; longer ones are
//!   formatted into the ring), then its header and text are copied in whole under the lock
//!   (lines from different CPUs never interleave); userspace bytes are copied into it.
//! * The *transmitter* (the right to write the data register, [`TX_BUSY`]) is claimed under
//!   the lock together with one FIFO burst taken off the ring; the claimant writes the burst with
//!   the lock released and interrupts as it had them. Claimants: the `console-tx` thread
//!   (interrupts enabled), a kernel line in thread context that found the ring full, [`flush`],
//!   early boot.
//! * Userspace output ([`write_bytes`]) blocks while the ring is full (back-pressure); it may
//!   use only [`USER_LIMIT`] bytes of it, the rest is kept for kernel lines.
//! * Kernel lines never block, sleep or wake a thread themselves. When the drain thread sleeps,
//!   a line unmasks the UART's transmit interrupt, whose handler wakes it (interrupt handlers
//!   run with no lock held on their CPU, so that is safe even for a line logged under a
//!   run-queue lock). The interrupt is latched already: QEMU's PL011 latches it on every byte
//!   written, the drain thread clears it only on its way to writing more, and before it sleeps
//!   it checks that it is latched.
//! * A kernel line that does not fit: in thread context with interrupts enabled, its caller
//!   writes bursts itself until it fits (interrupts enabled in between); with interrupts masked
//!   (interrupt handlers, spinlocks held) it is dropped and counted, and the count is reported
//!   in the output, in order, as soon as there is room.
//! * Early boot (no thread nor UART interrupt yet) writes each line out before returning; power
//!   off, reset and panics write out what is queued ([`flush`]).

pub mod pl011;
#[cfg(feature = "selftest")]
mod tests;

use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};

use crate::arch::cpu;
use crate::dtb::Fdt;
use crate::mm::layout::DIRECT_MAP_BASE;
use crate::mm::mmio::MmioRegion;
use crate::sync::{SpinLock, WaitQueue};
use pl011::{FIFO_DEPTH, INT_TX, Pl011};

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
    inflight: [0; FIFO_DEPTH],
    inflight_n: 0,
    drain_awake: true,
    imsc: 0,
    dropped: 0,
    stats: Stats {
        queued: 0,
        sent: 0,
        dropped: 0,
        unreported: 0,
        polls: 0,
    },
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
/// Someone holds the transmitter: it took a burst off the ring and writes it with the lock
/// released. Set only under the lock (by a claimant that saw it clear); cleared without it.
static TX_BUSY: AtomicBool = AtomicBool::new(false);
/// The TX interrupt fired since the drain thread armed it.
static TX_IRQ: AtomicBool = AtomicBool::new(false);
/// The drain thread waits here (for output, or for the TX interrupt).
static DRAIN: WaitQueue = WaitQueue::new();
/// Userspace writers wait here for room in the ring.
static ROOM: WaitQueue = WaitQueue::new();
/// Set by [`flush`]: the drain thread stops claiming the transmitter, for good.
static FLUSHING: AtomicBool = AtomicBool::new(false);
/// A flush could not get the console lock (a CPU died holding it): later ones do not wait again.
static FLUSH_GAVE_UP: AtomicBool = AtomicBool::new(false);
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
    /// The burst last claimed: a stealer sends it again (its holder may have been stopped
    /// before writing it, by a panic on another CPU).
    inflight: [u8; FIFO_DEPTH],
    inflight_n: usize,
    /// The drain thread will look at the ring again before it sleeps; else whoever queues
    /// output wakes it (kernel lines through the transmit interrupt).
    drain_awake: bool,
    /// The UART's interrupt mask, as last written.
    imsc: u32,
    /// Kernel lines dropped (ring full, interrupts masked) and not reported yet.
    dropped: u64,
    stats: Stats,
}

/// Totals since boot (ring bytes, before LF -> CRLF).
#[derive(Clone, Copy, Debug, Default)]
#[cfg_attr(not(feature = "selftest"), allow(dead_code))]
pub struct Stats {
    pub queued: u64,
    /// Taken off by a transmitter (or discarded with no UART).
    pub sent: u64,
    /// Kernel lines dropped.
    pub dropped: u64,
    /// Of those, not reported in the output yet.
    pub unreported: u64,
    /// Times the drain thread found the transmit interrupt not latched (see [`Next::Poll`]).
    pub polls: u64,
}

impl Console {
    fn idle(&self) -> bool {
        self.len == 0 && !self.pending_lf
    }

    /// Copies `b` into the free part of the ring, `off` bytes past its tail (not queued yet).
    fn put(&mut self, off: usize, b: &[u8]) {
        let mut at = (self.head + self.len + off) % TX_RING;
        let mut done = 0;
        while done < b.len() {
            let k = (b.len() - done).min(TX_RING - at);
            self.ring[at..at + k].copy_from_slice(&b[done..done + k]);
            done += k;
            at = (at + k) % TX_RING;
        }
    }

    /// Queues the `n` bytes [`put`](Self::put) at the tail.
    fn commit(&mut self, n: usize) {
        self.len += n;
        self.stats.queued += n as u64;
        QUEUED.store(self.len, Ordering::Release);
    }

    /// Appends as much of `b` as fits below `limit` bytes queued, in whole lines if it does not
    /// all fit (so a kernel line queued meanwhile does not land inside a line): nothing if its
    /// first line does not fit yet, a piece of a line only if it is longer than `limit`. Returns
    /// how much.
    fn push(&mut self, b: &[u8], limit: usize) -> usize {
        let mut n = b.len().min(limit.saturating_sub(self.len));
        if n < b.len() {
            n = match b[..n].iter().rposition(|&c| c == b'\n') {
                Some(nl) => nl + 1,
                // Its first line fits once there is room (scan bounded by `limit`).
                None if b[n..b.len().min(limit)].contains(&b'\n') => 0,
                None => n,
            };
        }
        self.put(0, &b[..n]);
        self.commit(n);
        n
    }

    /// Queues a kernel line (`level`'s header, then `body`) if it fits whole. A line longer
    /// than the whole ring is cut to it.
    fn try_line(&mut self, level: Option<Level>, body: Body) -> bool {
        let room = TX_RING - self.len;
        let mut w = RingWriter {
            con: self,
            n: 0,
            room,
            full: false,
        };
        let _ = level
            .map_or(Ok(()), |l| header(&mut w, l))
            .and_then(|_| match body {
                Body::Text(t) => w.write_bytes(t),
                Body::Fmt(args) => w.write_fmt(args).and_then(|_| w.write_str("\n")),
            });
        let (n, full) = (w.n, w.full);
        if full {
            if room < TX_RING {
                return false;
            }
            self.put(n - 1, b"\n");
        }
        self.commit(n);
        true
    }

    /// Queues the report of dropped lines, if any and if it fits (before what comes next).
    #[inline]
    fn report_dropped(&mut self) {
        if self.dropped != 0 {
            self.report_dropped_now();
        }
    }

    #[cold]
    #[inline(never)]
    fn report_dropped_now(&mut self) {
        let dropped = self.dropped;
        if self.try_line(
            Some(Level::Warn),
            Body::Fmt(format_args!(
                "console: {dropped} kernel log lines dropped (output faster than the serial line)"
            )),
        ) {
            self.dropped = 0;
        }
    }

    /// The drain thread is asleep: wake it through the transmit interrupt (latched: unmasking
    /// it interrupts at once; see the module documentation).
    fn kick(&mut self) {
        if self.drain_awake {
            return;
        }
        self.drain_awake = true;
        if let Some(uart) = self.uart {
            self.imsc |= INT_TX;
            uart.set_imsc(self.imsc);
        }
    }

    /// Takes one FIFO burst off the ring into `out` (LF -> CRLF); returns its length.
    fn take_burst(&mut self, out: &mut [u8; FIFO_DEPTH]) -> usize {
        let mut n = 0;
        if self.pending_lf {
            out[0] = b'\n';
            n = 1;
            self.pending_lf = false;
        }
        let start = self.len;
        while n < FIFO_DEPTH && self.len > 0 {
            let b = self.ring[self.head];
            self.head = (self.head + 1) % TX_RING;
            self.len -= 1;
            if b == b'\n' {
                out[n] = b'\r';
                n += 1;
                if n == FIFO_DEPTH {
                    self.pending_lf = true;
                    break;
                }
            }
            out[n] = b;
            n += 1;
        }
        self.stats.sent += (start - self.len) as u64;
        QUEUED.store(self.len, Ordering::Release);
        n
    }

    /// Claims the transmitter with one burst, unless the ring is empty or (`steal` aside) the
    /// transmitter is taken. With no UART, the ring is discarded. Stealing the transmitter
    /// sends its holder's burst again first (bytes it wrote already come out twice: better than
    /// losing those a stopped CPU held).
    fn claim(&mut self, out: &mut [u8; FIFO_DEPTH], steal: bool) -> Claim {
        let busy = TX_BUSY.load(Ordering::Acquire);
        if busy
            && steal
            && self.inflight_n > 0
            && let Some(uart) = self.uart
        {
            *out = self.inflight;
            let n = core::mem::take(&mut self.inflight_n);
            return Claim::Got(uart, n);
        }
        if busy && !steal {
            // Even with the ring empty: whoever waits for the output to be out (a flush) waits
            // for this burst too.
            return Claim::Busy;
        }
        if self.idle() {
            return Claim::Idle;
        }
        let Some(uart) = self.uart else {
            self.stats.sent += self.len as u64;
            self.head = (self.head + self.len) % TX_RING;
            self.len = 0;
            self.pending_lf = false;
            QUEUED.store(0, Ordering::Release);
            return Claim::Idle;
        };
        TX_BUSY.store(true, Ordering::Relaxed);
        let n = self.take_burst(out);
        self.inflight = *out;
        self.inflight_n = n;
        Claim::Got(uart, n)
    }
}

enum Claim {
    /// Nothing to write.
    Idle,
    /// Someone else holds the transmitter.
    Busy,
    /// The transmitter and a burst of this many bytes: write them, then clear [`TX_BUSY`].
    Got(Pl011, usize),
}

/// Writes a claimed burst (polling for FIFO room: early boot, [`flush`], an overflowing line)
/// and releases the transmitter.
fn send_polled(uart: Pl011, b: &[u8]) {
    while !uart.tx_empty() {
        core::hint::spin_loop();
    }
    uart.write_fifo(b);
    TX_BUSY.store(false, Ordering::Release);
}

/// Writes one burst if there is output and the transmitter is free (polling the FIFO);
/// else waits for the transmitter, giving up the CPU if `may_yield`. Returns `false` once the
/// ring is empty.
fn transmit_burst(may_yield: bool) -> bool {
    let mut buf = [0; FIFO_DEPTH];
    let claim = lock().claim(&mut buf, false);
    match claim {
        Claim::Idle => false,
        Claim::Busy => {
            // Its holder may be a thread this one preempted.
            while TX_BUSY.load(Ordering::Acquire) {
                if may_yield {
                    yield_cpu();
                }
                core::hint::spin_loop();
            }
            true
        }
        Claim::Got(uart, n) => {
            send_polled(uart, &buf[..n]);
            true
        }
    }
}

/// Formats into the free part of the ring; stops (`full`) at `room` bytes.
struct RingWriter<'a> {
    con: &'a mut Console,
    n: usize,
    room: usize,
    full: bool,
}

impl RingWriter<'_> {
    fn write_bytes(&mut self, b: &[u8]) -> fmt::Result {
        let k = b.len().min(self.room - self.n);
        self.con.put(self.n, &b[..k]);
        self.n += k;
        if k < b.len() {
            self.full = true;
            return Err(fmt::Error);
        }
        Ok(())
    }
}

impl Write for RingWriter<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.write_bytes(s.as_bytes())
    }
}

/// Length of `b`'s first line, its newline included (all of `b` if it has none).
fn first_line(b: &[u8]) -> usize {
    b.iter()
        .position(|&c| c == b'\n')
        .map_or(b.len(), |i| i + 1)
}

/// What follows a kernel line's header.
#[derive(Clone, Copy)]
enum Body<'a> {
    /// Formatted already, newline included.
    Text(&'a [u8]),
    /// To be formatted under the lock (too long for a [`LineBuf`]); a newline follows.
    Fmt(fmt::Arguments<'a>),
}

/// Kernel lines up to this long (after the header) are formatted before taking the lock.
const LINE_BUF: usize = 256;
/// Longest header (`[ssss.uuuuuu Lc] `, wider past 9999 s or with three-digit CPU numbers).
const HEADER_MAX: usize = 32;

/// A kernel line's body, formatted with the lock not held (the lock is held only to copy it).
struct LineBuf {
    b: [u8; LINE_BUF],
    n: usize,
}

impl Write for LineBuf {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let s = s.as_bytes();
        let end = self.n + s.len();
        if end > LINE_BUF {
            return Err(fmt::Error);
        }
        self.b[self.n..end].copy_from_slice(s);
        self.n = end;
        Ok(())
    }
}

/// The console lock. Taking and releasing it are not inlined: a dozen call sites, none hot
/// enough to pay for copies of the lock's code (a release may reschedule). Self-test builds
/// also measure how long each section keeps it, waiting for it included
/// ([`take_longest_section`]): the console's own share of the time IRQs are masked, which the
/// tests bound.
#[inline(never)]
#[cfg_attr(feature = "selftest", track_caller)]
fn lock() -> Held {
    let pre = section::Start::now();
    Held::new(CONSOLE.lock(), pre)
}

#[inline(never)]
#[cfg_attr(feature = "selftest", track_caller)]
fn try_lock() -> Option<Held> {
    let pre = section::Start::now();
    CONSOLE.try_lock().map(|g| Held::new(g, pre))
}

/// A console lock section.
struct Held {
    guard: core::mem::ManuallyDrop<crate::sync::SpinLockGuard<'static, Console>>,
    /// Dropped after the guard.
    #[cfg_attr(not(feature = "selftest"), allow(dead_code))]
    start: section::Start,
    #[cfg(feature = "selftest")]
    t1: u64,
}

impl Held {
    fn new(guard: crate::sync::SpinLockGuard<'static, Console>, start: section::Start) -> Self {
        Held {
            guard: core::mem::ManuallyDrop::new(guard),
            start,
            #[cfg(feature = "selftest")]
            t1: crate::time::ticks(),
        }
    }
}

impl core::ops::Deref for Held {
    type Target = Console;
    fn deref(&self) -> &Console {
        &self.guard
    }
}

impl core::ops::DerefMut for Held {
    fn deref_mut(&mut self) -> &mut Console {
        &mut self.guard
    }
}

impl Drop for Held {
    #[inline(never)]
    fn drop(&mut self) {
        #[cfg(feature = "selftest")]
        {
            let t = crate::time::ticks();
            section::LONGEST.fetch_max(t.wrapping_sub(self.start.t0), Ordering::Relaxed);
            section::LONGEST_HOLD.fetch_max(t.wrapping_sub(self.t1), Ordering::Relaxed);
        }
        // SAFETY: dropped once, here; the field is not used again.
        unsafe { core::mem::ManuallyDrop::drop(&mut self.guard) };
    }
}

/// Longest console lock section since the previous call, in ns: from the call that takes the
/// lock (interrupts are masked while it waits) to the release, and the longest hold alone.
#[cfg(feature = "selftest")]
pub fn take_longest_section() -> (u64, u64) {
    let ns =
        |t: &core::sync::atomic::AtomicU64| crate::time::ticks_to_ns(t.swap(0, Ordering::Relaxed));
    (ns(&section::LONGEST), ns(&section::LONGEST_HOLD))
}

mod section {
    #[cfg(feature = "selftest")]
    use core::sync::atomic::AtomicU64;

    /// In counter ticks.
    #[cfg(feature = "selftest")]
    pub(super) static LONGEST: AtomicU64 = AtomicU64::new(0);
    #[cfg(feature = "selftest")]
    pub(super) static LONGEST_HOLD: AtomicU64 = AtomicU64::new(0);

    /// Where a section starts: interrupts masked first, so the time measured is the time they
    /// stay masked (the wait for the lock included), never a preemption before it.
    #[cfg(feature = "selftest")]
    pub(super) struct Start {
        _irq: crate::sync::IrqGuard,
        pub(super) t0: u64,
    }

    #[cfg(not(feature = "selftest"))]
    pub(super) struct Start;

    impl Start {
        #[cfg(feature = "selftest")]
        #[inline]
        #[track_caller]
        pub(super) fn now() -> Self {
            let irq = crate::sync::IrqGuard::new();
            Start {
                _irq: irq,
                t0: crate::time::ticks(),
            }
        }

        #[cfg(not(feature = "selftest"))]
        #[inline]
        pub(super) fn now() -> Self {
            Start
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
    let mut c = lock();
    c.imsc = uart.imsc();
    c.uart = Some(uart);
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
    let mut c = lock();
    // A transmitter writes through the old mapping with the lock released.
    while TX_BUSY.load(Ordering::Acquire) {
        core::hint::spin_loop();
    }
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

/// Queues a kernel line (see the module documentation for what happens when it does not fit).
fn emit(level: Option<Level>, args: fmt::Arguments) {
    // Interrupts enabled: thread context with no spinlock held, so this caller may write bursts
    // itself while the ring is full (with interrupts enabled in between).
    let may_wait = cpu::irqs_enabled();
    // The body is formatted first, with the lock not held; the header under it, so timestamps
    // follow the order of the lines.
    let mut text = LineBuf {
        b: [0; LINE_BUF],
        n: 0,
    };
    let short = text.write_fmt(args).is_ok() && (level.is_none() || text.write_str("\n").is_ok());
    let (body, need) = if short {
        (Body::Text(&text.b[..text.n]), HEADER_MAX + text.n)
    } else {
        (Body::Fmt(args), TX_RING)
    };
    loop {
        let mut c = lock();
        c.report_dropped();
        let sync = !ASYNC.load(Ordering::Acquire);
        if c.try_line(level, body) {
            if !sync {
                c.kick();
            }
            drop(c);
            if sync {
                while transmit_burst(false) {}
            }
            return;
        }
        if !sync && !may_wait {
            c.dropped += 1;
            c.stats.dropped += 1;
            return;
        }
        drop(c);
        // Write bursts until there is room (a long line: until the ring is empty); the lock is
        // taken again only then.
        loop {
            let sent = transmit_burst(!sync);
            if !sent || QUEUED.load(Ordering::Acquire) + need <= TX_RING {
                break;
            }
        }
    }
}

/// Backend of the logging macros.
pub fn log(level: Level, args: fmt::Arguments) {
    if !enabled(level) {
        return;
    }
    emit(Some(level), args);
}

/// Writes text without a header (test runner output, markers).
pub fn write_raw(args: fmt::Arguments) {
    emit(None, args);
}

/// Writes raw bytes (userspace console output: arbitrary, possibly non-UTF-8 data). Thread
/// context: once output is asynchronous, blocks while the ring is full; gives up early (and
/// returns how much it queued) if the calling process is being killed.
pub fn write_bytes(b: &[u8]) -> usize {
    if !ASYNC.load(Ordering::Acquire) {
        // Early boot: written out before returning.
        let mut done = 0;
        while done < b.len() {
            done += lock().push(&b[done..], TX_RING);
            while transmit_burst(false) {}
        }
        return b.len();
    }
    let mut done = 0;
    while done < b.len() {
        let (n, wake) = {
            let mut c = lock();
            let n = c.push(&b[done..], USER_LIMIT);
            let wake = n > 0 && !c.drain_awake;
            c.drain_awake |= wake;
            (n, wake)
        };
        if wake {
            DRAIN.wake_all();
        }
        done += n;
        if n == 0 {
            if crate::proc::current_should_stop() {
                break;
            }
            // Room for its first line at least (`push` takes whole lines), a quarter of the
            // ring when there is that much, so a writer is not woken for every line.
            let rest = &b[done..];
            let want = first_line(rest)
                .max(rest.len().min(USER_LIMIT / 4))
                .min(USER_LIMIT);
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

/// Waits (with the transmitter held) until the FIFO has room: sleeps on the TX interrupt (the
/// timeout only guards against a UART that never raises it). QEMU's FIFO is never busy.
#[cold]
#[inline(never)]
fn wait_for_room(uart: Pl011) {
    while !uart.tx_empty() {
        {
            let mut c = lock();
            // A stale interrupt must not count as "FIFO drained"; one that latches after this
            // clear is not missed (the FIFO is checked again before sleeping).
            uart.clear_tx_irq();
            if uart.tx_empty() {
                return;
            }
            TX_IRQ.store(false, Ordering::Release);
            c.imsc |= INT_TX;
            uart.set_imsc(c.imsc);
        }
        DRAIN.wait_timeout(
            || TX_IRQ.load(Ordering::Acquire),
            core::time::Duration::from_millis(20),
        );
    }
}

// Out of line: the scheduler code they inline is large, and none of their callers is hot.
#[inline(never)]
fn yield_cpu() {
    crate::sched::yield_now();
}

#[cold]
#[inline(never)]
fn poll_pause() {
    crate::sched::sleep(core::time::Duration::from_millis(20));
}

/// What the drain thread does next.
enum Next {
    Write(Pl011, usize),
    /// Someone else holds the transmitter.
    Yield,
    /// The ring is empty and a new line can wake the thread.
    Sleep,
    /// The ring is empty but the transmit interrupt is not latched (not QEMU's PL011): a new
    /// line could not wake the thread, so it looks again a little later.
    Poll,
}

/// Body of the `console-tx` thread: writes the ring out a FIFO burst at a time, with interrupts
/// enabled, sleeping while it is empty or while the FIFO is busy (until the TX interrupt).
fn drain_thread() {
    let mut buf = [0; FIFO_DEPTH];
    // Awake (`drain_awake`) until the ring is found empty: only then may it sleep.
    loop {
        let mut since = crate::time::now_ns();
        loop {
            if FLUSHING.load(Ordering::Acquire) {
                break;
            }
            if crate::time::now_ns().saturating_sub(since) >= DRAIN_YIELD_NS {
                yield_cpu();
                since = crate::time::now_ns();
            }
            let next = {
                let mut c = lock();
                c.report_dropped();
                match c.claim(&mut buf, false) {
                    Claim::Got(uart, n) => Next::Write(uart, n),
                    Claim::Busy => Next::Yield,
                    Claim::Idle => match c.uart {
                        Some(u) if !u.tx_irq_latched() => {
                            c.stats.polls += 1;
                            Next::Poll
                        }
                        _ => {
                            c.drain_awake = false;
                            Next::Sleep
                        }
                    },
                }
            };
            match next {
                Next::Write(uart, n) => {
                    if !uart.tx_empty() {
                        wait_for_room(uart);
                    }
                    uart.write_fifo(&buf[..n]);
                    TX_BUSY.store(false, Ordering::Release);
                }
                Next::Yield => yield_cpu(),
                Next::Sleep => break,
                Next::Poll => {
                    poll_pause();
                    continue;
                }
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
        DRAIN.wait_until(|| {
            QUEUED.load(Ordering::Acquire) != 0 && !FLUSHING.load(Ordering::Acquire)
        });
    }
}

/// UART interrupt, transmit side (IRQ context): the FIFO has room again, or a kernel line
/// kicked the drain thread.
pub fn tx_irq() {
    let mut c = lock();
    let Some(uart) = c.uart else { return };
    if c.imsc & INT_TX == 0 || !uart.tx_irq_pending() {
        return;
    }
    uart.clear_tx_irq();
    c.imsc &= !INT_TX;
    uart.set_imsc(c.imsc);
    drop(c);
    TX_IRQ.store(true, Ordering::Release);
    DRAIN.wake_all();
}

/// Switches output to the ring and its drain thread. Called once the UART interrupt is
/// registered (it wakes the thread).
pub fn start_async() {
    match crate::sched::spawn("console-tx", drain_thread) {
        Ok(_) => ASYNC.store(true, Ordering::Release),
        Err(_) => crate::warn!("console: no drain thread, output stays synchronous"),
    }
}

/// Writes everything queued (power off, reset): the drain thread stops for good. A burst at a
/// time, the lock held only to take it, interrupts as the caller had them.
pub fn flush() {
    flush_inner(false);
}

/// [`flush`]. Gives up if the console lock cannot be had for 500 ms (a CPU died holding it, or
/// this CPU panicked inside a console call). Takes the transmitter from a holder that does not
/// release it in time (in a panic, the other CPUs are stopped: 2 ms). Writes at most what was
/// queued plus a ring's worth, so output that keeps coming cannot hold up the power off.
fn flush_inner(panicking: bool) {
    if FLUSH_GAVE_UP.load(Ordering::Acquire) {
        return;
    }
    FLUSHING.store(true, Ordering::Release);
    let steal_after = if panicking { 2_000_000 } else { 100_000_000 };
    let mut buf = [0; FIFO_DEPTH];
    let mut budget = None;
    let mut since = crate::time::now_ns();
    // Attempts bound the waits before the clock is set up.
    let mut attempts = 0u32;
    loop {
        let waited = crate::time::now_ns().saturating_sub(since);
        let claim = match try_lock() {
            Some(mut c) => {
                let left = *budget.get_or_insert(c.len + TX_RING);
                if left == 0 {
                    return;
                }
                let before = c.len;
                let claim = c.claim(&mut buf, waited >= steal_after || attempts >= 10_000_000);
                budget = Some(left.saturating_sub(before - c.len));
                claim
            }
            None if waited >= 500_000_000 || attempts >= 100_000_000 => {
                FLUSH_GAVE_UP.store(true, Ordering::Release);
                return;
            }
            None => Claim::Busy,
        };
        match claim {
            Claim::Idle => return,
            Claim::Busy => {
                attempts += 1;
                core::hint::spin_loop();
            }
            Claim::Got(uart, n) => {
                send_polled(uart, &buf[..n]);
                since = crate::time::now_ns();
                attempts = 0;
            }
        }
    }
}

/// Enables UART receive interrupts.
pub fn rx_enable() {
    let mut c = lock();
    if let Some(u) = c.uart {
        c.imsc = u.enable_rx(c.imsc);
    }
}

/// Drains received bytes into `f` and acknowledges the RX interrupt (IRQ context). Reading
/// needs no lock (the receive registers are this handler's alone).
pub fn rx_drain(mut f: impl FnMut(u8)) {
    let uart = lock().uart;
    if let Some(u) = uart {
        // Acknowledge first: a byte arriving after the last FIFO-empty check re-raises the
        // interrupt. Acknowledging after draining would clear its interrupt and leave it in
        // the FIFO until the next byte arrives (a lost Enter at the shell prompt).
        u.ack_rx();
        while let Some(b) = u.read_byte() {
            f(b);
        }
    }
}

/// Totals since boot (tests).
#[cfg(feature = "selftest")]
pub fn stats() -> Stats {
    let c = lock();
    Stats {
        unreported: c.dropped,
        ..c.stats
    }
}

/// Panic-path output: never blocks on the console lock (another CPU may hold it forever).
/// The first call writes out what is still queued in the ring, if the lock can be had.
pub fn panic_write(args: fmt::Arguments) {
    static FLUSHED: AtomicBool = AtomicBool::new(false);
    if !FLUSHED.swap(true, Ordering::AcqRel) {
        flush_inner(true);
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
