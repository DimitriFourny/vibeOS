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
//!   measured there and formatted into the ring), then its header and text are copied in whole
//!   under the lock (lines from different CPUs never interleave); userspace bytes are copied in.
//! * The *transmitter* (the right to write the data register, [`TX_BUSY`]) is claimed under
//!   the lock together with one FIFO burst taken off the ring; the claimant writes the burst with
//!   the lock released and interrupts as it had them. Claimants: the `console-tx` thread
//!   (interrupts enabled), a kernel line in thread context that found the ring full, [`flush`],
//!   and before the thread runs, whoever queues output.
//! * **Nothing waits for the transmitter with interrupts masked or in interrupt context**, in
//!   any mode: its holder may be the thread this CPU interrupted, a thread this one preempted,
//!   or this CPU further up the stack. Only thread context with interrupts enabled waits for it,
//!   giving up the CPU; the panic path, where the other CPUs are stopped, takes it.
//! * Userspace output ([`write_bytes`]) blocks while the ring is full (back-pressure); it may
//!   use only [`USER_LIMIT`] bytes of it, the rest is kept for kernel lines. Writers that find
//!   no room are served first come, first served (see *Userspace writers* below).
//! * Kernel lines never block or sleep. A line in thread context with interrupts enabled wakes
//!   the drain thread itself if it sleeps; one logged with interrupts masked (under a run-queue
//!   lock, say) unmasks the UART's transmit interrupt instead, whose handler wakes it (interrupt
//!   handlers run with no lock held on their CPU). See [`tx_irq`] for why that interrupt always
//!   comes.
//! * A kernel line that does not fit: in thread context with interrupts enabled, its caller
//!   writes bursts itself until it fits (interrupts enabled in between); with interrupts masked
//!   (interrupt handlers, spinlocks held) it is dropped and counted, and the count is reported
//!   in the output, in order, as soon as there is room.
//! * Before the drain thread runs (early boot, or for good if it cannot start), output is
//!   *synchronous*: whoever queues output takes the transmitter if it is free and writes out
//!   the ring ([`write_out`]), with interrupts as it has them. A holder with interrupts enabled
//!   writes until it finds the ring empty (it gives the transmitter up under the lock), so
//!   output queued meanwhile is left to it. A holder with interrupts masked writes only what was
//!   queued when it took the transmitter, plus the lines of callers with interrupts masked that
//!   find it writing; a caller with interrupts enabled that finds it writing waits for it, then
//!   writes out the rest. No line is left queued with no one to write it. Once the drain thread
//!   runs, a synchronous holder leaves the rest to it.
//! * **Kernel lines are dropped in the synchronous phase too**: one logged with interrupts
//!   masked that finds the ring full while the transmitter is taken cannot wait for room (its
//!   holder may be a thread its CPU preempted), so it is dropped and counted as above. With
//!   one CPU, a thread logging under a spinlock against a thread holding the transmitter: 147
//!   to 150 of 400 lines dropped in the self-test.
//! * Power off, reset and panics write out what is queued ([`flush`]). Outside a panic a flush
//!   waits up to [`HOLDER_WAIT_NS`] (30 s) for a holder of the transmitter that makes no
//!   progress (a host not reading the serial line), so the output keeps its last lines.
//!
//! # Userspace writers
//! Writers that find no room take a ticket and line up: the first in line (the *head*) waits
//! on [`ROOM`] for the ring to come down to the fill level it needs, the others on [`LINE`] for
//! their turn ([`ROOM_TURN`]). The head *arms* its level in [`ROOM_LEVEL`] and the drain thread,
//! after every burst it writes out and before it sleeps ([`room_made`]), wakes it and clears
//! the word once the ring is down to that level. The invariant:
//!
//! **A head asleep on [`ROOM`] has its level armed (or a wake-up on its way), and an armed
//! level is followed by a wake-up once the ring is down to it.**
//! * The head arms its level inside its wait's condition, which [`WaitQueue::wait_until`]
//!   evaluates after queueing the thread and again after every wake-up: the last thing it does
//!   before sleeping is arm, then look at [`QUEUED`]. The word is cleared only by the head
//!   itself as it leaves the line (it does not sleep any more), or by the drain thread's
//!   compare-and-swap, which is followed by a wake-up of [`ROOM`]: the head was queued before
//!   it armed, so that wake-up reaches it (wake-ups are sticky) and it arms again.
//! * Every arming has a new generation in the word's upper bits, so the drain thread's
//!   compare-and-swap clears only the arming it looked at. Without it, a drain thread preempted
//!   between its look and its compare-and-swap cleared a later arming of the same level (the
//!   head arming again after filling the ring, or the next head after the first left) and
//!   woke no one who needed it: the head slept with nothing armed, the line behind it for good.
//!   Either defence alone suffices (with the generation the late clearing fails; with the
//!   arming in the condition it still wakes the head, which arms again); both are kept.
//! * The arming and the head's look at [`QUEUED`] are sequentially consistent, as is the drain
//!   thread's fence between the room it made and its look at the word: for every burst, either
//!   the drain thread sees the latest arming (it wakes the head if the ring is down to the
//!   level; a compare-and-swap that fails met a newer arming, whose head looked later), or that
//!   head sees the room the burst made (it does not sleep). The drain thread sleeps only with the
//!   ring empty, after a last look.
//! * A woken head that finds too little room (kernel lines took it meanwhile) arms and sleeps
//!   again; a wake-up for an arming the head has since replaced is only spurious.
//!
//! A writer leaves the line when its call returns (done, or killed). Its departure is recorded
//! at once if it is at most 64 places from the front ([`Console::room_gone`]), and the turn
//! skips it; a killed writer further back waits for its turn before [`write_bytes`] returns
//! (it queues nothing; each writer ahead holds the turn for one call).
//!
//! Each turn wakes every writer waiting on [`LINE`] (`N` writers in line: `N²` wake-ups in all).
//! Waking only the next in line would need to know which thread holds which ticket: tickets are
//! taken under the console lock and threads queue on [`LINE`] after it is released, so its order
//! is not the tickets' order and [`WaitQueue::wake_one`] could wake the wrong writer and lose the
//! turn. The writers blocked on the console at once are few, and a woken one only reads
//! [`ROOM_TURN`] before sleeping again, so the line keeps `wake_all`.

pub mod fbcon;
pub mod pl011;
#[cfg(feature = "selftest")]
mod tests;

use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};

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

// Independent of the UART transmit queue: retained even with no UART and after fbcon handover.
// Formatting and allocation happen outside the lock. Writers never wait for this lock (including
// in IRQ context); contention is counted instead. No user console bytes enter this buffer.
const KLOG_BYTES: usize = 64 * 1024;
static KLOG: SpinLock<LogRing<KLOG_BYTES>> = SpinLock::new(LogRing::new());
static KLOG_CONTENDED: AtomicU64 = AtomicU64::new(0);
static KLOG_SEQ: AtomicU64 = AtomicU64::new(0);

struct LogRing<const N: usize> {
    bytes: [u8; N],
    head: usize,
    len: usize,
    overwritten: u64,
    truncated: u64,
}

impl<const N: usize> LogRing<N> {
    const fn new() -> Self {
        Self {
            bytes: [0; N],
            head: 0,
            len: 0,
            overwritten: 0,
            truncated: 0,
        }
    }

    fn push(&mut self, line: &[u8], truncated: bool) {
        assert!(line.len() <= N);
        // Evict whole physical lines so a snapshot never starts inside a UTF-8 character.
        while N - self.len < line.len() {
            while self.len != 0 {
                let byte = self.bytes[self.head];
                self.head = (self.head + 1) % N;
                self.len -= 1;
                if byte == b'\n' {
                    break;
                }
            }
            self.overwritten = self.overwritten.saturating_add(1);
        }
        let tail = (self.head + self.len) % N;
        let first = line.len().min(N - tail);
        self.bytes[tail..tail + first].copy_from_slice(&line[..first]);
        self.bytes[..line.len() - first].copy_from_slice(&line[first..]);
        self.len += line.len();
        self.truncated = self.truncated.saturating_add(u64::from(truncated));
    }

    fn copy_into(&self, out: &mut [u8]) -> usize {
        let n = self.len.min(out.len());
        let first = n.min(N - self.head);
        out[..first].copy_from_slice(&self.bytes[self.head..self.head + first]);
        out[first..n].copy_from_slice(&self.bytes[..n - first]);
        n
    }
}

fn retain_log(level: Level, text: &LineBuf) {
    let mut prefix = LineBuf {
        b: [0; LINE_BUF],
        n: 0,
        len: 0,
    };
    let _ = header(&mut prefix, level);
    let mut line = [0; LINE_BUF * 2 + 16];
    line[..prefix.n].copy_from_slice(&prefix.b[..prefix.n]);
    line[prefix.n..prefix.n + text.n].copy_from_slice(&text.b[..text.n]);
    let mut n = prefix.n + text.n;
    let truncated = text.len > text.n;
    if truncated {
        let suffix = b" [truncated]\n";
        line[n..n + suffix.len()].copy_from_slice(suffix);
        n += suffix.len();
    }
    if let Some(mut ring) = KLOG.try_lock() {
        ring.push(&line[..n], truncated);
        KLOG_SEQ.fetch_add(1, Ordering::Release);
    } else {
        KLOG_CONTENDED.fetch_add(1, Ordering::Relaxed);
        KLOG_SEQ.fetch_add(1, Ordering::Release);
    }
}

/// Monotonic count of kernel log retention attempts (lock-free, safe anywhere).
pub fn klog_seq() -> u64 {
    KLOG_SEQ.load(Ordering::Acquire)
}

/// Non-destructive snapshot plus its sequence number, oldest retained line first, followed by
/// loss counters. Thread context only. Allocate before locking; release before formatting.
pub fn klog_snapshot_with_seq() -> (alloc::vec::Vec<u8>, u64) {
    let mut bytes = alloc::vec![0; KLOG_BYTES];
    let (n, overwritten, truncated, seq) = {
        let ring = KLOG.lock();
        (
            ring.copy_into(&mut bytes),
            ring.overwritten,
            ring.truncated,
            KLOG_SEQ.load(Ordering::Acquire),
        )
    };
    bytes.truncate(n);
    let counters = alloc::format!(
        "[klog] overwritten_lines={} contended_records={} truncated_records={}\n",
        overwritten,
        KLOG_CONTENDED.load(Ordering::Relaxed),
        truncated
    );
    bytes.extend_from_slice(counters.as_bytes());
    (bytes, seq)
}

/// Non-destructive snapshot, oldest retained line first, followed by loss counters.
/// Thread context only. Allocate before locking; release before formatting or usercopy.
pub fn klog_snapshot() -> alloc::vec::Vec<u8> {
    klog_snapshot_with_seq().0
}

crate::ktest!(
    fn klog_wrap_preserves_lines_and_reads_do_not_consume() {
        let mut ring = LogRing::<12>::new();
        ring.push(b"one\n", false);
        ring.push(b"two\n", false);
        ring.push(b"three\n", true);
        let mut first = [0; 12];
        let n = ring.copy_into(&mut first);
        assert_eq!(&first[..n], b"two\nthree\n");
        assert_eq!(ring.overwritten, 1);
        assert_eq!(ring.truncated, 1);
        let mut second = [0; 12];
        assert_eq!(ring.copy_into(&mut second), n);
        assert_eq!(first, second);
        let mut short = [0; 3];
        assert_eq!(ring.copy_into(&mut short), 3);
        assert_eq!(&short, b"two");
    }
);

crate::ktest!(
    fn klog_retains_without_uart_and_counts_contention() {
        // Exercise the independent backend without changing the running console's UART or fbcon.
        let mut text = LineBuf {
            b: [0; LINE_BUF],
            n: 0,
            len: 0,
        };
        let _ = text.write_str("klog-retention-marker\n");
        let seq_before = klog_seq();
        retain_log(Level::Info, &text);
        let (bytes, seq_after) = klog_snapshot_with_seq();
        assert!(seq_after > seq_before);
        assert!(bytes.windows(22).any(|w| w == b"klog-retention-marker\n"));
        let held = KLOG.lock();
        let before = KLOG_CONTENDED.load(Ordering::Relaxed);
        retain_log(Level::Warn, &text);
        let after = KLOG_CONTENDED.load(Ordering::Relaxed);
        drop(held);
        assert!(after > before);
        assert!(klog_seq() > seq_after);
    }
);

static CONSOLE: SpinLock<Console> = SpinLock::new(Console {
    uart: None,
    ring: [0; TX_RING],
    head: 0,
    len: 0,
    pending_lf: false,
    inflight: [0; FIFO_DEPTH],
    inflight_n: 0,
    drain_asleep: false,
    imsc: 0,
    dropped: 0,
    holder_end: None,
    room_next: 0,
    room_serving: 0,
    room_gone: 0,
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
/// The first userspace writer in line waits here for room in the ring ([`ROOM_LEVEL`]).
static ROOM: WaitQueue = WaitQueue::new();
/// The other writers in line wait here for their turn ([`ROOM_TURN`]).
static LINE: WaitQueue = WaitQueue::new();
/// Set by [`flush`]: the drain thread stops claiming the transmitter, for good.
static FLUSHING: AtomicBool = AtomicBool::new(false);
/// A flush could not get the console lock (a CPU died holding it): later ones do not wait again.
static FLUSH_GAVE_UP: AtomicBool = AtomicBool::new(false);
/// The panic path ran: the other CPUs are stopped, a later flush may take the transmitter.
static PANICKING: AtomicBool = AtomicBool::new(false);
/// How long a flush outside a panic waits for the transmitter's holder while it makes no
/// progress (no burst taken off the ring): then it gives up the rest of the output rather than
/// hang the power off on a holder that does not come back. A live holder is stuck that long
/// only in a data register write the host holds up (its end of the serial line full: a
/// terminal paused, a reader descheduled or stopped for seconds), so the bound is far above
/// that: the output then still ends with the last lines (a test runner's verdict).
const HOLDER_WAIT_NS: u64 = 30_000_000_000;
/// Self-tests: replaces [`HOLDER_WAIT_NS`] when not 0.
#[cfg(feature = "selftest")]
static HOLDER_WAIT_TEST: AtomicU64 = AtomicU64::new(0);
/// In a panic, how long before the transmitter is taken from its holder (stopped with its CPU).
const PANIC_STEAL_NS: u64 = 2_000_000;
/// The drain thread gives up the CPU after draining this long without a break (it is
/// CPU-bound while the ring holds data: every UART register write is a VM exit), so a
/// flood delays other threads on its CPU by about this much, whatever the scheduling policy.
const DRAIN_YIELD_NS: u64 = 1_000_000;
/// What the first writer in line waits for (0: nothing armed): the fill level plus one in the
/// low [`LEVEL_BITS`], above them the arming's generation ([`ROOM_ARMS`]). The drain thread
/// wakes the writer once the ring is down to the level, and clears the word; the generation
/// makes a clearing that comes late (the drain thread preempted between its look and its
/// compare-and-swap) fail on a level armed again since, even at the same fill level.
static ROOM_LEVEL: AtomicU64 = AtomicU64::new(0);
const LEVEL_BITS: u32 = 16;
const LEVEL_MASK: u64 = (1 << LEVEL_BITS) - 1;
const _: () = assert!(USER_LIMIT < LEVEL_MASK as usize);
/// Armings so far: each one's generation.
static ROOM_ARMS: AtomicU64 = AtomicU64::new(0);
/// Mirror of [`Console::room_serving`]: whose turn it is.
static ROOM_TURN: AtomicU64 = AtomicU64::new(0);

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
    /// The drain thread will not look at the ring again by itself: whoever queues output wakes
    /// it ([`Console::kick`], [`Console::wake_drain`]). Set only by the drain thread, under the
    /// lock, having seen the transmit interrupt latched. (False at boot, like every other field:
    /// one non-zero initial value would put the whole ring in the kernel image instead of .bss.)
    drain_asleep: bool,
    /// The UART's interrupt mask, as last written.
    imsc: u32,
    /// Kernel lines dropped (ring full, interrupts masked) and not reported yet.
    dropped: u64,
    /// A synchronous holder with interrupts masked stops once [`Stats::sent`] gets here
    /// ([`write_out`]); `None`: its holder writes until the ring is empty.
    holder_end: Option<u64>,
    /// Userspace writers that found no room line up, first come first served: the next
    /// ticket, the ticket whose turn it is, and tickets after it whose writers left the line
    /// (bit `i`: ticket `room_serving + i`).
    room_next: u64,
    room_serving: u64,
    room_gone: u64,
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
    /// it interrupts at once; see [`tx_irq`]). For callers that cannot wake a thread.
    fn kick(&mut self) {
        if !self.drain_asleep {
            return;
        }
        self.drain_asleep = false;
        if let Some(uart) = self.uart {
            self.imsc |= INT_TX;
            uart.set_imsc(self.imsc);
        }
    }

    /// Whether the drain thread is asleep and the caller must wake it (`DRAIN`, once the lock is
    /// released): it is counted awake from now on.
    fn wake_drain(&mut self) -> bool {
        core::mem::replace(&mut self.drain_asleep, false)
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
    /// (the panic path only) sends its holder's burst again first (bytes it wrote already come
    /// out twice: better than losing those a stopped CPU held).
    fn claim(&mut self, out: &mut [u8; FIFO_DEPTH], steal: bool) -> Claim {
        let busy = TX_BUSY.load(Ordering::Acquire);
        if busy
            && steal
            && self.inflight_n > 0
            && let Some(uart) = self.uart
        {
            *out = self.inflight;
            let n = core::mem::take(&mut self.inflight_n);
            self.holder_end = None;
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
        TX_BUSY.store(true, Ordering::Relaxed);
        self.holder_end = None;
        match self.next_burst(out) {
            Some((uart, n)) => Claim::Got(uart, n),
            None => Claim::Idle,
        }
    }

    /// The transmitter's holder takes its next burst. On finding the ring empty it gives the
    /// transmitter up, here under the lock, so output queued while it held it was left to it
    /// ([`write_out`]) and is in this ring. With no UART, the ring is discarded.
    fn next_burst(&mut self, out: &mut [u8; FIFO_DEPTH]) -> Option<(Pl011, usize)> {
        let uart = match self.uart {
            Some(u) if !self.idle() => u,
            _ => {
                self.stats.sent += self.len as u64;
                self.head = (self.head + self.len) % TX_RING;
                self.len = 0;
                self.pending_lf = false;
                QUEUED.store(0, Ordering::Release);
                TX_BUSY.store(false, Ordering::Release);
                return None;
            }
        };
        let n = self.take_burst(out);
        self.inflight = *out;
        self.inflight_n = n;
        Some((uart, n))
    }

    /// A synchronous holder ([`write_held`]) stops here, with output still queued, once its
    /// bound is written or the drain thread runs: it gives the transmitter up and, in the
    /// second case, wakes the thread (through the transmit interrupt: this works whatever the
    /// caller's interrupts).
    fn held_done(&mut self) -> bool {
        let drain = ASYNC.load(Ordering::Acquire);
        let bound = self
            .holder_end
            .is_some_and(|end| self.stats.sent >= end && !self.pending_lf);
        if !(drain || bound) || self.idle() || self.uart.is_none() {
            return false;
        }
        TX_BUSY.store(false, Ordering::Release);
        if drain {
            self.kick();
        }
        true
    }

    /// Whether a userspace writer holding `ticket` (or none) may queue output now: nobody is in
    /// line, or it is its turn.
    fn my_turn(&self, ticket: Option<u64>) -> bool {
        self.room_serving == ticket.unwrap_or(self.room_next)
    }

    fn line_up(&mut self) -> u64 {
        self.room_next += 1;
        self.room_next - 1
    }

    /// Passes the turn on, over writers that left the line; whether someone waits for it.
    fn next_turn(&mut self) -> bool {
        loop {
            self.room_serving += 1;
            self.room_gone >>= 1;
            if self.room_serving == self.room_next || self.room_gone & 1 == 0 {
                break;
            }
        }
        ROOM_TURN.store(self.room_serving, Ordering::SeqCst);
        self.room_serving != self.room_next
    }

    /// The writer holding ticket `t` leaves the line (done, or killed): `Some(wake)` if it
    /// left (`wake`: writers in line wait for the turn it passed on), `None` if its departure
    /// cannot be recorded yet (more than 64 places from the front: it must wait for its turn).
    fn leave_line(&mut self, t: u64) -> Option<bool> {
        if t == self.room_serving {
            // The level it may have left armed (woken by a kill) is no one else's.
            ROOM_LEVEL.store(0, Ordering::SeqCst);
            return Some(self.next_turn());
        }
        let place = t - self.room_serving;
        if place >= 64 {
            return None;
        }
        self.room_gone |= 1 << place;
        Some(false)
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

/// Writes a claimed burst, polling for FIFO room (early boot, [`flush`], an overflowing line;
/// QEMU's FIFO is never busy). The caller then releases the transmitter or goes on with it.
fn send_polled(uart: Pl011, b: &[u8]) {
    while !uart.tx_empty() {
        core::hint::spin_loop();
    }
    uart.write_fifo(b);
}

/// Gives up the CPU if there is a scheduler to give it to (a holder of the transmitter may be a
/// thread this one preempted).
fn pause() {
    if crate::sched::is_started() {
        yield_cpu();
    }
    core::hint::spin_loop();
}

/// Asynchronous output, thread context with interrupts enabled (only): writes one burst if
/// there is output and the transmitter is free; else waits for the transmitter, giving up the
/// CPU. Returns `false` once the ring is empty.
fn transmit_burst() -> bool {
    let mut buf = [0; FIFO_DEPTH];
    let claim = lock().claim(&mut buf, false);
    match claim {
        Claim::Idle => false,
        Claim::Busy => {
            while TX_BUSY.load(Ordering::Acquire) {
                pause();
            }
            true
        }
        Claim::Got(uart, n) => {
            send_polled(uart, &buf[..n]);
            TX_BUSY.store(false, Ordering::Release);
            true
        }
    }
}

/// Synchronous output (no drain thread): unless the transmitter is taken, takes it and writes
/// out what is queued, the line just queued included ([`write_held`]), with interrupts as the
/// caller has them (early boot: masked or not, as before the drain thread). A caller with
/// interrupts masked writes only what is queued now (its *bound*), plus what other callers
/// with interrupts masked leave to it meanwhile, so how long its interrupts stay masked does
/// not depend on how much other CPUs log with theirs enabled.
///
/// If the transmitter is taken, by a holder with no bound (it writes until it finds the ring
/// empty), the output is left to it: this never waits. If its holder has a bound, a caller with
/// interrupts masked extends that bound to its own output (never waiting either); a caller with
/// interrupts enabled waits for the holder to finish, giving up the CPU, then writes out the
/// rest itself. That holder has its interrupts masked, so it runs on another CPU: it is not a
/// thread this caller preempted, nor one its CPU interrupted, and it finishes its bound.
/// Every line queued is thus written by its own caller or by a holder that will write it.
///
/// `masked`: the caller's interrupts are masked (known before taking the lock, which masks
/// them).
fn write_out(mut c: Held, masked: bool) {
    let mut buf = [0; FIFO_DEPTH];
    loop {
        match c.claim(&mut buf, false) {
            Claim::Got(uart, n) => {
                c.holder_end = masked.then_some(c.stats.queued);
                drop(c);
                write_held(uart, &mut buf, n);
                return;
            }
            Claim::Busy if c.holder_end.is_some() => {
                if masked {
                    c.holder_end = Some(c.stats.queued);
                    return;
                }
                drop(c);
                while TX_BUSY.load(Ordering::Acquire) {
                    pause();
                }
                c = lock();
            }
            Claim::Busy | Claim::Idle => return,
        }
    }
}

/// Self-tests: a synchronous holder is writing (its writes with interrupts masked are allowed,
/// also once the drain thread has started: see [`Console::held_done`]).
#[cfg(feature = "selftest")]
static SYNC_HOLDER: AtomicBool = AtomicBool::new(false);

/// Writes the claimed burst in `buf`, then the rest of the ring a burst at a time, the lock
/// taken only to take each, until [`Console::next_burst`] finds it empty and releases the
/// transmitter, or until [`Console::held_done`] stops it.
#[inline(never)]
fn write_held(uart: Pl011, buf: &mut [u8; FIFO_DEPTH], n: usize) {
    let mut next = Some((uart, n));
    while let Some((uart, n)) = next {
        #[cfg(feature = "selftest")]
        SYNC_HOLDER.store(true, Ordering::Relaxed);
        send_polled(uart, &buf[..n]);
        #[cfg(feature = "selftest")]
        SYNC_HOLDER.store(false, Ordering::Relaxed);
        let mut c = lock();
        next = if c.held_done() {
            None
        } else {
            c.next_burst(buf)
        };
    }
}

/// Thread context, interrupts enabled (no spinlock held): makes room for `need` bytes.
/// Asynchronous output: writes bursts itself (with the drain thread: whoever has the
/// transmitter), interrupts enabled in between. Synchronous: returns once the transmitter is
/// free (the caller then writes the ring out), waiting for its holder meanwhile.
#[cold]
#[inline(never)]
fn make_room(need: usize, sync: bool) {
    while QUEUED.load(Ordering::Acquire) + need > TX_RING {
        if sync {
            if !TX_BUSY.load(Ordering::Acquire) {
                return;
            }
            pause();
        } else if !transmit_burst() {
            return;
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
    /// To be formatted under the lock (too long for a [`LineBuf`]); a newline follows. Its
    /// length was measured: the caller made room for it first.
    Fmt(fmt::Arguments<'a>),
}

/// Kernel lines up to this long (after the header) are formatted before taking the lock.
const LINE_BUF: usize = 256;
/// Longest header (`[ssss.uuuuuu Lc] `, wider past 9999 s or with three-digit CPU numbers).
const HEADER_MAX: usize = 32;

/// A kernel line's body, formatted with the lock not held (the lock is held only to copy it).
/// A longer one is measured: `len` counts on past the buffer, `n` stops at what it holds.
struct LineBuf {
    b: [u8; LINE_BUF],
    n: usize,
    len: usize,
}

impl Write for LineBuf {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let s = s.as_bytes();
        self.len += s.len();
        if self.len <= LINE_BUF {
            self.b[self.n..self.len].copy_from_slice(s);
            self.n = self.len;
        }
        Ok(())
    }
}

/// The console lock. Taking and releasing it are not inlined: a dozen call sites, none hot
/// enough to pay for copies of the lock's code (a release may reschedule). Self-test builds
/// also measure how long each section keeps it, waiting for it included
/// (`take_longest_section`, self-tests): the console's own share of the time IRQs are
/// masked, which the tests bound.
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

/// Apple SoCs have no PL011, and QEMU's fallback address is unrelated MMIO there.
fn is_apple(fdt: &Fdt) -> bool {
    fdt.find_compatible("apple,arm-platform").next().is_some()
        || fdt.find_compatible("apple,aic").next().is_some()
}

/// The console UART: the device tree's, else QEMU virt's PL011 (a device tree that lost its
/// `stdout-path`), except on Apple hardware, where no UART means no serial console.
pub fn console_uart(fdt: &Fdt) -> Option<(usize, usize)> {
    match uart_from_dtb(fdt) {
        Some(u) => Some(u),
        None if is_apple(fdt) => None,
        None => Some((FALLBACK_UART_PA, 0x1000)),
    }
}

/// Earliest console: through the boot device mapping, before the real page tables exist.
pub fn early_init(fdt: Option<&Fdt>) {
    let pa = match fdt {
        Some(fdt) => match uart_from_dtb(fdt).map(|(pa, _)| pa) {
            Some(pa) if pa < EARLY_DEVICE_LIMIT => Some(pa),
            _ if is_apple(fdt) => None,
            _ => Some(FALLBACK_UART_PA),
        },
        None => Some(FALLBACK_UART_PA),
    };
    let Some(pa) = pa else {
        return;
    };
    // SAFETY: the boot page tables map [0, 1 GiB) of physical space as device memory at
    // DIRECT_MAP_BASE until `swap_uart` installs the final mapping.
    install(unsafe { MmioRegion::from_raw(DIRECT_MAP_BASE + pa, 0x1000) });
}

/// Runs `switch` (the page-table switch) with the console locked and installs the UART mapping
/// it returns, so no output can hit the old mapping after it disappears.
pub fn swap_uart(regs: Option<MmioRegion>, switch: impl FnOnce()) {
    let mut c = lock();
    // A holder of the transmitter writes through the old mapping with the lock released. There
    // is none: this runs once, on the boot CPU before any other CPU, interrupt or thread, and a
    // synchronous holder finishes before it returns.
    assert!(
        !TX_BUSY.load(Ordering::Acquire),
        "console: the transmitter is held across the page-table switch"
    );
    switch();
    match regs {
        Some(regs) => {
            RAW_BASE.store(regs.base().as_usize(), Ordering::Release);
            c.uart = Some(Pl011::new(regs));
        }
        None => {
            RAW_BASE.store(0, Ordering::Release);
            c.uart = None;
        }
    }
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
    // Interrupts enabled: thread context with no spinlock held, so this caller may wake the
    // drain thread, and write bursts itself while the ring is full (with interrupts enabled in
    // between).
    let may_wait = cpu::irqs_enabled();
    // The body is formatted first, with the lock not held; the header under it, so timestamps
    // follow the order of the lines.
    let mut text = LineBuf {
        b: [0; LINE_BUF],
        n: 0,
        len: 0,
    };
    let _ = text.write_fmt(args);
    if level.is_some() {
        let _ = text.write_str("\n");
    }
    if let Some(level) = level {
        retain_log(level, &text);
    }
    fbcon::write_bytes(&text.b[..text.n]);
    let (body, need) = if text.len <= LINE_BUF {
        (Body::Text(&text.b[..text.n]), HEADER_MAX + text.n)
    } else {
        (Body::Fmt(args), (HEADER_MAX + text.len).min(TX_RING))
    };
    loop {
        let mut c = lock();
        c.report_dropped();
        let sync = !ASYNC.load(Ordering::Acquire);
        if c.try_line(level, body) {
            if sync {
                write_out(c, !may_wait);
            } else if !may_wait {
                c.kick();
            } else if c.wake_drain() {
                drop(c);
                DRAIN.wake_all();
            }
            return;
        }
        if sync && !TX_BUSY.load(Ordering::Acquire) {
            // Writes the whole ring out: the line fits next time round.
            write_out(c, !may_wait);
            continue;
        }
        if !may_wait {
            c.dropped += 1;
            c.stats.dropped += 1;
            return;
        }
        drop(c);
        make_room(need, sync);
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
/// context: blocks while the ring is full; gives up early (and returns how much it queued) if
/// the calling process is being killed.
///
/// Writers that find no room line up, first come first served: while one waits, a writer that
/// comes later queues nothing before it, whatever room appears (else a writer of short lines
/// could take every bit of room made for a long one, for as long as it writes). The first in
/// line waits for the room it needs (see [`room_wanted`]), the drain thread wakes it once
/// there; the others wait for their turn, woken once each time the turn passes. A writer keeps
/// its turn until its call returns.
pub fn write_bytes(b: &[u8]) -> usize {
    let mut done = 0;
    let mut ticket = None;
    while done < b.len() {
        let mut c = lock();
        if !ASYNC.load(Ordering::Acquire) {
            let n = c.push(&b[done..], TX_RING);
            write_out(c, false);
            done += n;
            if n == 0 {
                if crate::proc::current_should_stop() {
                    break;
                }
                make_room(first_line(&b[done..]).min(TX_RING), true);
            }
            continue;
        }
        let n = if c.my_turn(ticket) {
            c.push(&b[done..], USER_LIMIT)
        } else {
            0
        };
        let wake = n > 0 && c.wake_drain();
        let stop = n == 0 && crate::proc::current_should_stop();
        if n == 0 && !stop && ticket.is_none() {
            ticket = Some(c.line_up());
        }
        drop(c);
        if wake {
            DRAIN.wake_all();
        }
        done += n;
        if stop {
            break;
        }
        let Some(t) = ticket.filter(|_| n == 0) else {
            continue;
        };
        if ROOM_TURN.load(Ordering::Acquire) != t {
            LINE.wait_until(|| {
                ROOM_TURN.load(Ordering::Acquire) == t || crate::proc::current_should_stop()
            });
            continue;
        }
        let level = USER_LIMIT - room_wanted(&b[done..]);
        // The level is armed (afresh) every time the condition is evaluated, which `wait_until`
        // does after queueing this thread on `ROOM` and after every wake-up: whatever cleared
        // it last, this writer never sleeps with it unarmed.
        ROOM.wait_until(|| {
            arm_level(level);
            QUEUED.load(Ordering::SeqCst) <= level || crate::proc::current_should_stop()
        });
    }
    if let Some(t) = ticket {
        leave_line(t);
    }
    done
}

/// Arms `level` for the drain thread, with a new generation. Sequentially consistent with the
/// drain thread's fence ([`room_made`]): it sees this arming, or the writer's next look at
/// [`QUEUED`] sees the room it made.
fn arm_level(level: usize) {
    let generation = ROOM_ARMS.fetch_add(1, Ordering::Relaxed) + 1;
    let armed = (generation << LEVEL_BITS) | (level as u64 + 1);
    ROOM_LEVEL.store(armed, Ordering::SeqCst);
}

/// How much room the first writer in line waits for, `rest` being what it has left to write:
/// room for its first line if that is not longer than the user part of the ring ([`push`]
/// queues whole lines; a longer one, or text with no newline, goes in pieces, as much as there
/// is room for), and at least a quarter of that part when it has that much, so it is not woken
/// for every line.
///
/// [`push`]: Console::push
fn room_wanted(rest: &[u8]) -> usize {
    let batch = rest.len().min(USER_LIMIT / 4);
    match rest[..rest.len().min(USER_LIMIT)]
        .iter()
        .position(|&c| c == b'\n')
    {
        Some(i) => (i + 1).max(batch),
        None => batch,
    }
}

/// The writer holding ticket `t` is done with the line ([`write_bytes`]).
fn leave_line(t: u64) {
    loop {
        let left = lock().leave_line(t);
        match left {
            Some(wake) => {
                if wake {
                    wake_writers(&LINE);
                }
                return;
            }
            None => LINE.wait_until(|| ROOM_TURN.load(Ordering::Acquire) == t),
        }
    }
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
    // Awake (`drain_asleep` false) until the ring is found empty: only then may it sleep.
    loop {
        let mut since = crate::time::now_ns();
        loop {
            if FLUSHING.load(Ordering::Acquire) {
                // A flush writes the output now: for good (power off), or until a test ends it.
                DRAIN.wait_until(|| !FLUSHING.load(Ordering::Acquire));
                continue;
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
                            c.drain_asleep = true;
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
            room_made();
        }
        room_made();
        DRAIN.wait_until(|| QUEUED.load(Ordering::Acquire) != 0);
    }
}

/// The drain thread made room: wakes the first writer in line once the ring is down to the
/// level it waits for (once: the level is cleared).
fn room_made() {
    // Pairs with the writer's sequentially consistent store of its level.
    core::sync::atomic::fence(Ordering::SeqCst);
    let armed = ROOM_LEVEL.load(Ordering::Relaxed);
    let wanted = (armed & LEVEL_MASK) as usize;
    if wanted != 0
        && QUEUED.load(Ordering::Relaxed) < wanted
        && {
            #[cfg(feature = "selftest")]
            park_before_clearing();
            true
        }
        && ROOM_LEVEL
            .compare_exchange(armed, 0, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        wake_writers(&ROOM);
    }
}

/// Self-tests: holds the drain thread in [`room_made`] between its look at the level and its
/// clearing of it, as a preemption there would: 1 = park at the next clearing, 2 = parked,
/// anything else = go on.
#[cfg(feature = "selftest")]
static ROOM_PARK: AtomicU8 = AtomicU8::new(0);

#[cfg(feature = "selftest")]
fn park_before_clearing() {
    if ROOM_PARK
        .compare_exchange(1, 2, Ordering::AcqRel, Ordering::Relaxed)
        .is_ok()
    {
        while ROOM_PARK.load(Ordering::Acquire) == 2 {
            yield_cpu();
        }
    }
}

/// Writer threads woken so far, for room or for their turn (self-tests).
#[cfg(feature = "selftest")]
static ROOM_WAKES: AtomicU64 = AtomicU64::new(0);

fn wake_writers(q: &WaitQueue) {
    let _n = q.wake_all();
    #[cfg(feature = "selftest")]
    ROOM_WAKES.fetch_add(_n as u64, Ordering::Relaxed);
}

/// UART interrupt, transmit side (IRQ context): the FIFO has room again, or a kernel line
/// kicked the drain thread. Masks the interrupt and wakes the thread; it does not clear it.
///
/// Invariant: while `drain_asleep` is set (the thread asleep, or past its last look at the
/// ring), the transmit interrupt is latched (RIS.TX), so a kick, which unmasks it, interrupts
/// at once. The thread sets `drain_asleep` only under the lock, having read RIS.TX set;
/// the only code that clears RIS.TX is [`wait_for_room`], which the thread runs while awake
/// (and which leaves it to look at the ring again before it sleeps). Clearing it here broke
/// that: a kick's interrupt delivered late, after the thread had written the line, slept again
/// and been counted asleep, cleared the latch, so the next kick raised nothing and the thread
/// was counted awake while asleep: output stopped for good. A late interrupt is now harmless:
/// it wakes the thread, which finds nothing to do (wake-ups are sticky, conditions re-checked).
pub fn tx_irq() {
    let mut c = lock();
    let Some(uart) = c.uart else { return };
    if c.imsc & INT_TX == 0 || !uart.tx_irq_pending() {
        return;
    }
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
    flush_inner(PANICKING.load(Ordering::Acquire));
}

/// [`flush`]. Gives up if the console lock cannot be had for 500 ms (a CPU died holding it, or
/// this CPU panicked inside a console call). Writes at most what was queued plus a ring's worth
/// (counting what any transmitter takes off the ring meanwhile), so output that keeps coming
/// cannot hold up the power off.
///
/// The transmitter's holder: in a panic the other CPUs are stopped and a holder among them is
/// not coming back, so after [`PANIC_STEAL_NS`] its burst is taken and sent again. Otherwise the
/// holder is alive, only slow (a data register write the host holds up): taking its burst would
/// put those bytes out twice, in the middle of later output. A flush waits for it, giving up the
/// CPU, for up to [`HOLDER_WAIT_NS`] without progress, then gives up the rest of the output. So
/// the power off cannot hang on the console: a holder that never comes back costs that wait
/// once, one that makes progress writes at most the budget above; only a data register write of
/// the flush's own that the host never completes blocks it, and that vCPU is then the host's.
/// Outside a panic, a flush runs in thread context with interrupts enabled (power off, reset,
/// the self-test runner): with interrupts masked it could not wait for a holder this CPU
/// interrupted.
fn flush_inner(panicking: bool) {
    if FLUSH_GAVE_UP.load(Ordering::Acquire) {
        return;
    }
    assert!(
        panicking || cpu::irqs_enabled(),
        "console: flush with interrupts masked outside a panic"
    );
    FLUSHING.store(true, Ordering::Release);
    let holder_wait = if panicking {
        u64::MAX
    } else {
        holder_wait_ns()
    };
    // Before the clock is set up, time does not move: attempts bound the waits instead.
    let clockless = crate::time::frequency() == 0;
    let mut buf = [0; FIFO_DEPTH];
    let mut end = None;
    let mut seen = u64::MAX;
    let mut since = crate::time::now_ns();
    let mut attempts = 0u32;
    loop {
        let waited = crate::time::now_ns().saturating_sub(since);
        let Some(mut c) = try_lock() else {
            if waited >= 500_000_000 || (clockless && attempts >= 100_000_000) {
                FLUSH_GAVE_UP.store(true, Ordering::Release);
                return;
            }
            attempts += 1;
            core::hint::spin_loop();
            continue;
        };
        let end = *end.get_or_insert(c.stats.sent + (c.len + TX_RING) as u64);
        if c.stats.sent >= end {
            return;
        }
        if c.stats.sent != seen {
            // The holder (or this flush) took a burst off the ring: it is making progress.
            since = crate::time::now_ns();
            attempts = 0;
        }
        let steal =
            panicking && (waited >= PANIC_STEAL_NS || (clockless && attempts >= 10_000_000));
        let claim = c.claim(&mut buf, steal);
        seen = c.stats.sent;
        drop(c);
        match claim {
            Claim::Idle => return,
            Claim::Busy => {
                if waited >= holder_wait || (clockless && attempts >= 10_000_000) {
                    return;
                }
                attempts += 1;
                if panicking {
                    core::hint::spin_loop();
                } else {
                    pause();
                }
            }
            Claim::Got(uart, n) => {
                send_polled(uart, &buf[..n]);
                TX_BUSY.store(false, Ordering::Release);
                since = crate::time::now_ns();
                attempts = 0;
            }
        }
    }
}

fn holder_wait_ns() -> u64 {
    #[cfg(feature = "selftest")]
    if let ns @ 1.. = HOLDER_WAIT_TEST.load(Ordering::Relaxed) {
        return ns;
    }
    HOLDER_WAIT_NS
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
        PANICKING.store(true, Ordering::Release);
        flush_inner(true);
    }
    fbcon::panic_write(args);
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
