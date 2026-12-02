//! The TCP connection state machine (RFC 9293), one [`Tcb`] per connection.
//!
//! * Handshakes: active (SYN-SENT), passive (SYN-RECEIVED, created by the stack from a
//!   listener) and simultaneous open; MSS and window-scale options.
//! * Reliable delivery: RTO per RFC 6298 (Karn's rule, exponential backoff, a 200 ms floor
//!   like Linux rather than RFC 6298's conservative 1 s), go-back-N on timeout, fast
//!   retransmit on three duplicate ACKs with NewReno recovery (RFC 6582), slow start and
//!   congestion avoidance (RFC 5681, initial window per RFC 6928).
//! * Receiving: out-of-order segments land directly in the receive ring at their offset and
//!   are tracked by a bounded [`Assembler`]; delayed ACKs (every second segment or 40 ms);
//!   window updates when the application frees enough room (receiver SWS avoidance).
//! * Zero windows: persist timer with backoff, probing with an already-acknowledged sequence
//!   number (any receiver answers it with its current window).
//! * Closing: FIN/half-close in every state, simultaneous close, TIME-WAIT (short, see
//!   [`Params::time_wait`]), RST generation and RFC 5961 challenge ACKs.
//!
//! Buffers are fixed-size [`Ring`]s allocated when the connection is set up and freed when it
//! closes or enters TIME-WAIT, so an idle or closing connection costs only the `Tcb` itself.
//!
//! Output is pulled: the stack calls [`Tcb::next_segment`] while the link has room, and the
//! TCB decides what (if anything) to send. Nothing is queued per segment.

use crate::Error;
use crate::addr::SocketAddr;
use crate::ring::{Assembler, Ring};
use crate::wire::tcp::{
    ACK, FIN, MAX_WSCALE, Options, PSH, RST, Repr, SYN, Segment, seq_ge, seq_gt, seq_le, seq_lt,
};

const MS: u64 = 1_000_000;

/// Tunables (times in ns).
#[derive(Clone, Copy, Debug)]
pub struct Params {
    pub rx_buf: usize,
    pub tx_buf: usize,
    pub rto_initial: u64,
    pub rto_min: u64,
    pub rto_max: u64,
    /// SYN / SYN-ACK retransmissions before giving up.
    pub syn_retries: u32,
    /// Data retransmissions (of the same segment) before the connection is reset.
    pub data_retries: u32,
    pub delayed_ack: u64,
    /// TIME-WAIT duration (RFC 9293 says 2 MSL = 4 min; we only need to absorb late
    /// duplicates of a LAN-ish path, so it is short).
    pub time_wait: u64,
    /// An orphaned (closed by the application) connection waiting in FIN-WAIT-2 for the
    /// peer's FIN gives up after this.
    pub fin_wait2: u64,
}

impl Default for Params {
    fn default() -> Self {
        Self {
            rx_buf: 64 * 1024,
            tx_buf: 64 * 1024,
            rto_initial: 1000 * MS,
            rto_min: 200 * MS,
            rto_max: 60_000 * MS,
            syn_retries: 6,
            data_retries: 10,
            delayed_ack: 40 * MS,
            time_wait: 2000 * MS,
            fin_wait2: 30_000 * MS,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Closed,
    Listen,
    SynSent,
    SynReceived,
    Established,
    FinWait1,
    FinWait2,
    CloseWait,
    Closing,
    LastAck,
    TimeWait,
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            State::Closed => "CLOSED",
            State::Listen => "LISTEN",
            State::SynSent => "SYN-SENT",
            State::SynReceived => "SYN-RECEIVED",
            State::Established => "ESTABLISHED",
            State::FinWait1 => "FIN-WAIT-1",
            State::FinWait2 => "FIN-WAIT-2",
            State::CloseWait => "CLOSE-WAIT",
            State::Closing => "CLOSING",
            State::LastAck => "LAST-ACK",
            State::TimeWait => "TIME-WAIT",
        }
    }

    /// The handshake has completed (some time in the past).
    pub fn synchronized(self) -> bool {
        !matches!(
            self,
            State::Closed | State::Listen | State::SynSent | State::SynReceived
        )
    }
}

/// A segment to emit: header fields plus `len` payload bytes starting `data_off` bytes into
/// the send ring.
#[derive(Clone, Copy, Debug)]
pub struct Out {
    pub repr: Repr,
    pub data_off: usize,
    pub len: usize,
}

/// Counters a connection contributes to the stack's statistics.
#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub retransmits: u64,
    pub timeouts: u64,
    pub fast_retransmits: u64,
}

pub struct Tcb {
    pub state: State,
    pub local: SocketAddr,
    pub remote: SocketAddr,
    p: Params,
    // --- send side
    iss: u32,
    snd_una: u32,
    snd_nxt: u32,
    snd_max: u32,
    snd_wnd: u32,
    snd_wl1: u32,
    snd_wl2: u32,
    snd_wscale: u8,
    /// Maximum segment size we send (peer's MSS option, capped by our route).
    mss: u32,
    /// The MSS we announce (our route's MTU minus headers).
    mss_local: u16,
    pub tx: Ring,
    /// The application finished sending: a FIN follows the queued data.
    fin_queued: bool,
    /// Our FIN has been sent (its sequence number is `snd_una + tx.len()` from then on).
    fin_sent: bool,
    /// ... and acknowledged: nothing is left to send.
    fin_acked: bool,
    // --- receive side
    irs: u32,
    rcv_nxt: u32,
    rcv_wscale: u8,
    /// Right edge of the window last advertised.
    rcv_adv: u32,
    pub rx: Ring,
    asm: Assembler,
    fin_received: bool,
    /// The application will not read any more (`shutdown(READ)`).
    rd_shut: bool,
    // --- timers (absolute ns)
    rto_at: Option<u64>,
    persist_at: Option<u64>,
    delack_at: Option<u64>,
    /// TIME-WAIT end, or FIN-WAIT-2 give-up for orphans.
    close_at: Option<u64>,
    rto: u64,
    srtt: u64,
    rttvar: u64,
    /// Retransmissions of the current oldest segment (reset by progress).
    retries: u32,
    persist_backoff: u32,
    /// Segment being timed for an RTT sample: (sequence number it ends past, time sent).
    rtt_seq: Option<(u32, u64)>,
    // --- congestion control
    cwnd: u32,
    ssthresh: u32,
    dupacks: u32,
    /// NewReno: highest sequence sent when fast recovery started.
    recover: Option<u32>,
    // --- pending output
    ack_now: bool,
    /// Extra duplicate ACKs owed for out-of-order segments: several arriving in one batch
    /// must each produce one, or the sender never sees three and fast retransmit stalls.
    dup_acks_owed: u8,
    probe_now: bool,
    rexmit_one: bool,
    segs_unacked: u32,
    pub error: Option<Error>,
    /// The application closed its handle: free the TCB once it reaches CLOSED.
    pub orphan: bool,
    pub stats: Stats,
}

fn wscale_for(buf: usize) -> u8 {
    let mut s = 0;
    while s < MAX_WSCALE && (buf >> s) > 0xffff {
        s += 1;
    }
    s
}

impl Tcb {
    fn blank(local: SocketAddr, remote: SocketAddr, iss: u32, p: Params, mss: u32) -> Tcb {
        Tcb {
            state: State::Closed,
            local,
            remote,
            p,
            iss,
            snd_una: iss,
            snd_nxt: iss,
            snd_max: iss,
            snd_wnd: 0,
            snd_wl1: 0,
            snd_wl2: 0,
            snd_wscale: 0,
            mss: 536.min(mss),
            mss_local: mss.min(0xffff) as u16,
            tx: Ring::new(p.tx_buf),
            fin_queued: false,
            fin_sent: false,
            fin_acked: false,
            irs: 0,
            rcv_nxt: 0,
            rcv_wscale: wscale_for(p.rx_buf),
            rcv_adv: 0,
            rx: Ring::new(p.rx_buf),
            asm: Assembler::new(),
            fin_received: false,
            rd_shut: false,
            rto_at: None,
            persist_at: None,
            delack_at: None,
            close_at: None,
            rto: p.rto_initial,
            srtt: 0,
            rttvar: 0,
            retries: 0,
            persist_backoff: 0,
            rtt_seq: None,
            cwnd: 0,
            ssthresh: u32::MAX,
            dupacks: 0,
            recover: None,
            ack_now: false,
            dup_acks_owed: 0,
            probe_now: false,
            rexmit_one: false,
            segs_unacked: 0,
            error: None,
            orphan: false,
            stats: Stats::default(),
        }
    }

    /// A connection about to send its SYN. Buffers must be allocated by the caller
    /// ([`Tcb::alloc_buffers`]).
    pub fn connect(local: SocketAddr, remote: SocketAddr, iss: u32, p: Params, mss: u32) -> Tcb {
        let mut t = Tcb::blank(local, remote, iss, p, mss);
        t.state = State::SynSent;
        t
    }

    /// A connection created by a listener for `syn` (state SYN-RECEIVED; the SYN-ACK goes
    /// out on the next [`next_segment`](Self::next_segment), which arms the retransmission
    /// timer). No buffers yet: they are allocated when the handshake completes.
    pub fn accept_syn(
        local: SocketAddr,
        remote: SocketAddr,
        iss: u32,
        p: Params,
        mss: u32,
        syn: &Segment,
    ) -> Tcb {
        let mut t = Tcb::blank(local, remote, iss, p, mss);
        t.state = State::SynReceived;
        t.take_syn(syn);
        t.snd_wnd = syn.window as u32;
        t.snd_wl1 = syn.seq;
        t.snd_wl2 = iss;
        t
    }

    /// `seg` would complete this passive handshake (SYN-RECEIVED, an ACK of our SYN-ACK):
    /// what deserves the buffers. Any other segment is handled without them (an
    /// unacceptable ACK is answered with RST).
    pub fn completes_handshake(&self, seg: &Segment) -> bool {
        self.state == State::SynReceived
            && seg.has(ACK)
            && !seg.has(RST)
            && !seg.has(SYN)
            && seq_gt(seg.ack, self.snd_una)
            && seq_le(seg.ack, self.snd_max)
    }

    /// Allocates the send and receive rings. `false` if memory ran out.
    pub fn alloc_buffers(&mut self) -> bool {
        self.rx.alloc() && self.tx.alloc()
    }

    /// Buffer capacity reserved (what budgets count).
    pub fn buffer_bytes(&self) -> usize {
        self.rx.allocated_bytes() + self.tx.allocated_bytes()
    }

    /// Buffer memory held now (pages present).
    pub fn resident_bytes(&self) -> usize {
        self.rx.resident_bytes() + self.tx.resident_bytes()
    }

    /// Tests: both rings may hold at most `pages` pages each (more fails like an allocator
    /// that has none).
    #[doc(hidden)]
    pub fn set_page_limit(&mut self, pages: usize) {
        self.rx.set_page_limit(pages);
        self.tx.set_page_limit(pages);
    }

    fn free_buffers(&mut self) {
        self.rx.free_storage();
        self.tx.free_storage();
        self.asm.clear();
    }

    /// Records the peer's SYN: sequence numbers and options.
    fn take_syn(&mut self, syn: &Segment) {
        self.irs = syn.seq;
        self.rcv_nxt = syn.seq.wrapping_add(1);
        self.mss = match syn.opts.mss {
            Some(m) if m >= 64 => (m as u32).min(self.mss_local as u32),
            _ => 536.min(self.mss_local as u32),
        };
        // Window scaling only if both sides offer it (RFC 7323 2.2).
        match syn.opts.wscale {
            Some(s) => self.snd_wscale = s,
            None => {
                self.snd_wscale = 0;
                self.rcv_wscale = 0;
            }
        }
        self.cwnd = self.initial_window();
    }

    fn initial_window(&self) -> u32 {
        // RFC 6928: min(10 * MSS, max(2 * MSS, 14600)).
        (10 * self.mss).min((2 * self.mss).max(14600))
    }

    pub fn mss(&self) -> u32 {
        self.mss
    }

    pub fn cwnd(&self) -> u32 {
        self.cwnd
    }

    pub fn srtt_ns(&self) -> u64 {
        self.srtt
    }

    pub fn rto_ns(&self) -> u64 {
        self.rto
    }

    pub fn send_window(&self) -> u32 {
        self.snd_wnd
    }

    /// Bytes sent but not acknowledged.
    pub fn in_flight(&self) -> u32 {
        self.snd_nxt.wrapping_sub(self.snd_una)
    }

    // ---------------------------------------------------------------------------------------
    // Application side
    // ---------------------------------------------------------------------------------------

    /// Queues bytes for sending; returns how many fit.
    pub fn send(&mut self, data: &[u8]) -> Result<usize, Error> {
        if let Some(e) = self.error {
            return Err(e);
        }
        if self.fin_queued {
            return Err(Error::Closed);
        }
        match self.state {
            State::Established | State::CloseWait => {}
            State::SynSent | State::SynReceived => return Err(Error::WouldBlock),
            State::Listen => return Err(Error::NotConnected),
            _ => return Err(Error::Closed),
        }
        if data.is_empty() {
            return Ok(0);
        }
        match self.tx.push(data) {
            0 if self.tx.free() == 0 => Err(Error::WouldBlock),
            // Room, but no page for it: an error, not "wait for room" (nothing signals when
            // memory comes back, and the socket stays writable).
            0 => Err(Error::NoMemory),
            n => Ok(n),
        }
    }

    /// Dequeues received bytes; `Ok(0)` is end of stream.
    pub fn recv(&mut self, out: &mut [u8]) -> Result<usize, Error> {
        if !self.rx.is_empty() && !out.is_empty() {
            let n = self.rx.pop(out);
            // Receiver SWS avoidance (RFC 9293 3.8.6.2.2): announce the reopened window only
            // once it grew by a full segment (or half a small buffer).
            let adv = self.rcv_adv.wrapping_sub(self.rcv_nxt) as usize;
            let step = (self.mss as usize).min(self.rx.capacity() / 2).max(1);
            if self.state.synchronized() && self.window_avail() >= adv + step {
                self.ack_now = true;
            }
            if self.rx.is_empty() && matches!(self.state, State::TimeWait | State::Closed) {
                self.rx.free_storage();
                self.ack_now = false;
            }
            return Ok(n);
        }
        if out.is_empty() && !self.rx.is_empty() {
            return Ok(0);
        }
        if self.fin_received || self.rd_shut {
            return Ok(0);
        }
        if let Some(e) = self.error {
            return Err(e);
        }
        match self.state {
            State::Closed | State::TimeWait | State::Closing | State::LastAck => Ok(0),
            State::Listen => Err(Error::NotConnected),
            _ => Err(Error::WouldBlock),
        }
    }

    /// Bytes waiting to be read.
    pub fn recv_queued(&self) -> usize {
        self.rx.len()
    }

    /// Bytes queued for sending, unacknowledged ones included.
    pub fn send_queued(&self) -> usize {
        self.tx.len()
    }

    /// No more data will be sent: FIN after the queued bytes.
    pub fn shutdown_write(&mut self) {
        match self.state {
            State::SynSent | State::Listen | State::Closed => {
                self.state = State::Closed;
                self.cancel_timers();
                self.free_buffers();
            }
            State::SynReceived | State::Established => {
                self.fin_queued = true;
                self.state = State::FinWait1;
            }
            State::CloseWait => {
                self.fin_queued = true;
                self.state = State::LastAck;
            }
            _ => {}
        }
    }

    pub fn shutdown_read(&mut self) {
        self.rd_shut = true;
        self.rx.consume(self.rx.len());
    }

    /// The application closed its handle. Returns an RST to send if the close aborts the
    /// connection (unread data, RFC 2525 2.17), else the connection finishes gracefully.
    pub fn close(&mut self) -> Option<Repr> {
        self.orphan = true;
        if !self.rx.is_empty() && self.state.synchronized() && self.state != State::TimeWait {
            return self.abort();
        }
        self.shutdown_write();
        if self.state == State::FinWait2 {
            self.close_at = None; // armed when FIN-WAIT-2 is reached
        }
        // Nobody will read any more: the receive buffer goes now (it is empty, or we would
        // have reset), and data that still arrives resets the connection (see `input_sync`).
        // An orphan only keeps its send buffer, until the FIN is acknowledged.
        self.rd_shut = true;
        self.rx.free_storage();
        self.asm.clear();
        None
    }

    /// Resets the connection: returns the RST to send (if the peer knows about us).
    pub fn abort(&mut self) -> Option<Repr> {
        let rst = match self.state {
            State::SynReceived
            | State::Established
            | State::FinWait1
            | State::FinWait2
            | State::CloseWait
            | State::Closing
            | State::LastAck => Some(self.repr(self.snd_nxt, RST | ACK)),
            _ => None,
        };
        self.enter_closed();
        rst
    }

    fn enter_closed(&mut self) {
        self.state = State::Closed;
        self.cancel_timers();
        self.free_buffers();
        self.close_common();
    }

    /// Graceful end (TIME-WAIT over, LAST-ACK acknowledged): data received but not yet
    /// read stays readable.
    fn enter_closed_keep_rx(&mut self) {
        self.state = State::Closed;
        self.cancel_timers();
        self.tx.free_storage();
        self.asm.clear();
        self.rx.discard_ahead();
        if self.rx.is_empty() {
            self.rx.free_storage();
        }
        self.close_common();
    }

    fn close_common(&mut self) {
        self.ack_now = false;
        self.dup_acks_owed = 0;
        self.probe_now = false;
        self.rexmit_one = false;
    }

    fn cancel_timers(&mut self) {
        self.rto_at = None;
        self.persist_at = None;
        self.delack_at = None;
        self.close_at = None;
    }

    // ---------------------------------------------------------------------------------------
    // Readiness
    // ---------------------------------------------------------------------------------------

    pub fn readable(&self) -> bool {
        !self.rx.is_empty()
            || self.fin_received
            || self.error.is_some()
            || (self.state == State::Closed && !self.orphan)
    }

    pub fn writable(&self) -> bool {
        self.error.is_some()
            || (matches!(self.state, State::Established | State::CloseWait)
                && !self.fin_queued
                && self.tx.free() > 0)
            || (self.state == State::Closed)
    }

    /// The peer will send nothing more (FIN, reset, or the connection is gone).
    pub fn peer_closed(&self) -> bool {
        self.fin_received || self.error.is_some() || self.state == State::Closed
    }

    // ---------------------------------------------------------------------------------------
    // Timers
    // ---------------------------------------------------------------------------------------

    pub fn next_deadline(&self) -> Option<u64> {
        [self.rto_at, self.persist_at, self.delack_at, self.close_at]
            .into_iter()
            .flatten()
            .min()
    }

    /// Runs expired timers.
    pub fn on_timer(&mut self, now: u64) {
        if self.close_at.is_some_and(|d| now >= d) {
            self.close_at = None;
            if matches!(self.state, State::TimeWait | State::FinWait2) {
                self.enter_closed_keep_rx();
                return;
            }
        }
        if self.delack_at.is_some_and(|d| now >= d) {
            self.delack_at = None;
            self.ack_now = true;
        }
        if self.persist_at.is_some_and(|d| now >= d) {
            if self.orphan && self.persist_backoff >= self.p.data_retries {
                // A peer that keeps its window shut must not pin an orphan's send buffer
                // for ever (an application could otherwise leak buffers by closing such
                // connections; Linux bounds orphans the same way).
                self.error = Some(Error::TimedOut);
                self.enter_closed();
                return;
            }
            self.persist_backoff = (self.persist_backoff + 1).min(16);
            self.probe_now = true;
            self.persist_at = Some(now + self.backed_off(self.rto, self.persist_backoff));
        }
        if self.rto_at.is_some_and(|d| now >= d) {
            self.rto_at = None;
            self.retransmit_timeout(now);
        }
    }

    fn backed_off(&self, base: u64, n: u32) -> u64 {
        base.saturating_mul(1u64 << n.min(16)).min(self.p.rto_max)
    }

    fn retransmit_timeout(&mut self, now: u64) {
        let _ = now;
        match self.state {
            State::SynSent | State::SynReceived => {
                self.retries += 1;
                if self.retries > self.p.syn_retries {
                    self.error = Some(Error::TimedOut);
                    self.enter_closed();
                    return;
                }
                self.snd_nxt = self.iss;
            }
            State::Closed | State::Listen | State::TimeWait => return,
            _ => {
                if self.snd_una == self.snd_max {
                    // Nothing in flight; data that could not be sent (no route to the
                    // neighbour) still counts attempts so the connection gives up.
                    if self.unsent() > 0 || (self.fin_queued && !self.fin_sent) {
                        self.retries += 1;
                        if self.retries > self.p.data_retries {
                            self.error = Some(Error::TimedOut);
                            self.enter_closed();
                            return;
                        }
                        self.rto = (self.rto * 2).min(self.p.rto_max);
                    }
                    return;
                }
                self.retries += 1;
                if self.retries > self.p.data_retries {
                    self.error = Some(Error::TimedOut);
                    self.enter_closed();
                    return;
                }
                let flight = self.snd_max.wrapping_sub(self.snd_una);
                self.ssthresh = (flight / 2).max(2 * self.mss);
                self.cwnd = self.mss;
                self.snd_nxt = self.snd_una;
                // The FIN is resent along with the data.
                self.recover = None;
                self.dupacks = 0;
                self.rexmit_one = false;
            }
        }
        self.stats.timeouts += 1;
        self.rtt_seq = None; // Karn: never time a retransmitted segment
        self.rto = (self.rto * 2).min(self.p.rto_max);
    }

    /// Makes sure a retransmission timer runs while something waits to be sent (the
    /// stack could not send it: neighbour unresolved), so the attempt is repeated and
    /// eventually given up.
    pub fn ensure_timer(&mut self, now: u64) {
        if self.rto_at.is_none() && self.persist_at.is_none() && self.wants_output() {
            self.rto_at = Some(now + self.rto);
        }
    }

    fn rtt_sample(&mut self, r: u64) {
        // RFC 6298 2.2/2.3 with integer arithmetic.
        if self.srtt == 0 {
            self.srtt = r.max(1);
            self.rttvar = r / 2;
        } else {
            let d = self.srtt.abs_diff(r);
            self.rttvar = (3 * self.rttvar + d) / 4;
            self.srtt = (7 * self.srtt + r) / 8;
        }
        self.rto = (self.srtt + (4 * self.rttvar).max(MS)).clamp(self.p.rto_min, self.p.rto_max);
    }

    // ---------------------------------------------------------------------------------------
    // Input
    // ---------------------------------------------------------------------------------------

    fn window_avail(&self) -> usize {
        self.rx.free()
    }

    /// Processes a segment addressed to this connection. Returns an RST to send in reply
    /// (for segments that do not belong to it).
    pub fn input(&mut self, seg: &Segment, now: u64) -> Option<Repr> {
        match self.state {
            State::Closed | State::Listen => None,
            State::SynSent => self.input_syn_sent(seg, now),
            _ => self.input_sync(seg, now),
        }
    }

    fn input_syn_sent(&mut self, seg: &Segment, now: u64) -> Option<Repr> {
        if seg.has(ACK) && (seq_le(seg.ack, self.iss) || seq_gt(seg.ack, self.snd_max)) {
            return (!seg.has(RST)).then(|| rst_for(seg, self.local, self.remote));
        }
        if seg.has(RST) {
            if seg.has(ACK) {
                self.error = Some(Error::Refused);
                self.enter_closed();
            }
            return None;
        }
        if !seg.has(SYN) {
            return None;
        }
        self.take_syn(seg);
        if seg.has(ACK) {
            self.snd_una = seg.ack;
            self.snd_wnd = (seg.window as u32) << self.snd_wscale;
            self.snd_wl1 = seg.seq;
            self.snd_wl2 = seg.ack;
            if let Some((s, t)) = self.rtt_seq
                && seq_ge(seg.ack, s)
            {
                self.rtt_sample(now.saturating_sub(t));
            }
            self.rtt_seq = None;
            self.retries = 0;
            self.rto_at = None;
            self.state = State::Established;
            self.ack_now = true;
            self.advance_rcv_adv();
        } else {
            // Simultaneous open: answer with SYN-ACK (same ISS); sending it re-arms the
            // retransmission timer (a timer due now would count a timeout and back off).
            self.state = State::SynReceived;
            self.snd_wnd = seg.window as u32;
            self.snd_nxt = self.iss;
        }
        None
    }

    /// The receive window we offer. An orphan freed its buffer but keeps offering the
    /// whole of it: data that arrives is answered with RST at once (a zero window would
    /// instead have the peer probe it until the orphan times out).
    fn rcv_window(&self) -> usize {
        if self.orphan && !self.rx.is_allocated() {
            self.rx.capacity()
        } else {
            self.window_avail()
        }
    }

    fn acceptable(&self, seg: &Segment) -> bool {
        let wnd = self.rcv_window() as u32;
        let len = seg.seq_len();
        let in_wnd = |s: u32| seq_le(self.rcv_nxt, s) && seq_lt(s, self.rcv_nxt.wrapping_add(wnd));
        match (len, wnd) {
            (0, 0) => seg.seq == self.rcv_nxt,
            (0, _) => in_wnd(seg.seq),
            (_, 0) => seg.seq == self.rcv_nxt, // only its ACK/RST is used, see `input_data`
            _ => in_wnd(seg.seq) || in_wnd(seg.seq.wrapping_add(len - 1)),
        }
    }

    fn input_sync(&mut self, seg: &Segment, now: u64) -> Option<Repr> {
        if self.state == State::SynReceived
            && seg.has(SYN)
            && !seg.has(ACK)
            && !seg.has(RST)
            && seg.seq == self.irs
        {
            // The peer did not get our SYN-ACK: send it again.
            self.snd_nxt = self.iss;
            return None;
        }
        if self.state == State::TimeWait {
            if seg.has(RST) {
                return None; // RFC 1337: ignore RSTs in TIME-WAIT
            }
            if seg.has(FIN) || seg.seq_len() > 0 {
                // A retransmitted FIN: re-ACK it and restart the wait.
                self.ack_now = true;
                self.close_at = Some(now + self.p.time_wait);
            }
            return None;
        }
        if !self.acceptable(seg) {
            if !seg.has(RST) {
                self.ack_now = true;
            }
            return None;
        }
        if seg.has(RST) {
            // RFC 5961 3.2: only an exact match resets; others get a challenge ACK.
            if seg.seq == self.rcv_nxt {
                self.error = Some(if self.state == State::SynReceived {
                    Error::Refused
                } else {
                    Error::Reset
                });
                self.enter_closed();
            } else {
                self.ack_now = true;
            }
            return None;
        }
        if seg.has(SYN) {
            // RFC 5961 4.2: challenge ACK, whatever the sequence number.
            self.ack_now = true;
            return None;
        }
        if !seg.has(ACK) {
            return None;
        }
        if self.state == State::SynReceived {
            if !self.completes_handshake(seg) {
                return Some(rst_for(seg, self.local, self.remote));
            }
            if !self.rx.is_allocated() {
                // The stack allocates before handing us the completing ACK; without buffers
                // we cannot accept the connection.
                return None;
            }
            self.state = State::Established;
            self.snd_una = seg.ack;
            self.snd_wnd = (seg.window as u32) << self.snd_wscale;
            self.snd_wl1 = seg.seq;
            self.snd_wl2 = seg.ack;
            self.retries = 0;
            self.rto_at = None;
            if let Some((s, t)) = self.rtt_seq.take()
                && seq_ge(seg.ack, s)
            {
                self.rtt_sample(now.saturating_sub(t));
            }
            self.advance_rcv_adv();
            if self.fin_queued {
                self.state = State::FinWait1;
            }
        } else if !self.input_ack(seg, now) {
            return None;
        }
        // Our FIN acknowledged?
        let fin_acked = self.fin_acked;
        match self.state {
            State::FinWait1 if fin_acked => {
                self.state = State::FinWait2;
                if self.orphan {
                    self.close_at = Some(now + self.p.fin_wait2);
                }
            }
            State::Closing if fin_acked => {
                self.enter_time_wait(now);
                return None;
            }
            State::LastAck if fin_acked => {
                self.enter_closed_keep_rx();
                return None;
            }
            _ => {}
        }
        if self.orphan
            && matches!(self.state, State::FinWait1 | State::FinWait2)
            && !seg.payload.is_empty()
            && seq_gt(seg.seq.wrapping_add(seg.payload.len() as u32), self.rcv_nxt)
        {
            // New data for a connection nobody will read (RFC 9293 3.10.7.4 leaves this
            // open; like Linux we reset): keeping it would mean holding buffers, or a
            // zero window the peer would probe for ever.
            return self.abort();
        }
        if matches!(
            self.state,
            State::Established | State::FinWait1 | State::FinWait2
        ) {
            self.input_data(seg, now);
        }
        None
    }

    /// ACK field processing (synchronized states). `false`: drop the rest of the segment.
    fn input_ack(&mut self, seg: &Segment, now: u64) -> bool {
        let ack = seg.ack;
        if seq_gt(ack, self.snd_max) {
            self.ack_now = true;
            return false;
        }
        let mut window_changed = false;
        if seq_lt(self.snd_wl1, seg.seq) || (self.snd_wl1 == seg.seq && seq_le(self.snd_wl2, ack)) {
            let w = (seg.window as u32) << self.snd_wscale;
            window_changed = w != self.snd_wnd;
            self.snd_wnd = w;
            self.snd_wl1 = seg.seq;
            self.snd_wl2 = ack;
            if w > 0 {
                self.persist_at = None;
                self.persist_backoff = 0;
            }
        }
        if seq_lt(ack, self.snd_una) {
            return true; // old duplicate
        }
        let acked = ack.wrapping_sub(self.snd_una);
        if acked == 0 {
            let outstanding = self.snd_max != self.snd_una;
            if seg.payload.is_empty() && !window_changed && outstanding && !seg.has(FIN) {
                self.dupacks += 1;
                if self.dupacks == 3 && self.recover.is_none() {
                    // Fast retransmit + NewReno fast recovery.
                    let flight = self.snd_max.wrapping_sub(self.snd_una);
                    self.ssthresh = (flight / 2).max(2 * self.mss);
                    self.cwnd = self.ssthresh + 3 * self.mss;
                    self.recover = Some(self.snd_max);
                    self.rexmit_one = true;
                    self.rtt_seq = None;
                    self.stats.fast_retransmits += 1;
                } else if self.recover.is_some() {
                    self.cwnd = self.cwnd.saturating_add(self.mss);
                }
            }
            return true;
        }
        self.dupacks = 0;
        let mut bytes = acked as usize;
        if self.fin_sent && ack == self.snd_max && bytes > self.tx.len() {
            bytes -= 1; // the FIN's sequence number
            self.fin_acked = true;
        }
        self.tx.consume(bytes);
        self.snd_una = ack;
        if seq_lt(self.snd_nxt, self.snd_una) {
            self.snd_nxt = self.snd_una;
        }
        if self.fin_acked {
            // Everything we will ever send was acknowledged: the send buffer is done.
            self.tx.free_storage();
        }
        if let Some((s, t)) = self.rtt_seq
            && seq_ge(ack, s)
        {
            self.rtt_sample(now.saturating_sub(t));
            self.rtt_seq = None;
        }
        self.retries = 0;
        match self.recover {
            Some(r) if seq_lt(ack, r) => {
                // Partial ACK: the next hole is lost too.
                self.rexmit_one = true;
                self.cwnd = self.cwnd.saturating_sub(acked).saturating_add(self.mss);
            }
            Some(_) => {
                let flight = self.snd_max.wrapping_sub(self.snd_una);
                self.cwnd = self.ssthresh.min(flight + self.mss).max(self.mss);
                self.recover = None;
            }
            None => {
                // Byte counting (RFC 3465): growth follows the bytes acknowledged, not the
                // number of ACKs, so delayed and stretch ACKs (a batch of segments received
                // in one go is acknowledged once) do not slow it down. Like Linux, slow
                // start counts every acknowledged byte.
                if self.cwnd < self.ssthresh {
                    self.cwnd = self
                        .cwnd
                        .saturating_add(acked)
                        .min(self.ssthresh.max(self.cwnd));
                } else {
                    let inc = (self.mss as u64 * acked as u64 / self.cwnd.max(1) as u64).max(1);
                    self.cwnd = self.cwnd.saturating_add(inc as u32);
                }
                // No point growing far past what the peer lets us send.
                self.cwnd = self
                    .cwnd
                    .min(self.snd_wnd.max(self.p.tx_buf as u32).saturating_mul(2));
            }
        }
        self.rto_at = (self.snd_una != self.snd_max).then_some(now + self.rto);
        true
    }

    fn input_data(&mut self, seg: &Segment, now: u64) {
        let mut seq = seg.seq;
        let mut data = seg.payload;
        let mut fin = seg.has(FIN);
        if self.window_avail() == 0 && !data.is_empty() {
            // Zero window: the ACK was used, the data is dropped (and its arrival
            // acknowledged so the sender learns the window).
            self.ack_now = true;
            return;
        }
        // Trim what we already have.
        if seq_lt(seq, self.rcv_nxt) {
            let skip = self.rcv_nxt.wrapping_sub(seq) as usize;
            if skip >= data.len() {
                // At most the FIN is new (if it sits exactly at `rcv_nxt`).
                fin &= skip == data.len();
                data = &[];
            } else {
                data = &data[skip..];
            }
            seq = self.rcv_nxt;
        }
        // Trim to the window. A FIN alone at `rcv_nxt` needs no room (a full or freed
        // receive buffer must not keep the peer from closing).
        let room = self.window_avail();
        let off = seq.wrapping_sub(self.rcv_nxt) as usize;
        if off >= room && !(off == 0 && data.is_empty() && fin) {
            if !data.is_empty() || fin {
                self.ack_now = true;
            }
            return;
        }
        if data.len() > room.saturating_sub(off) {
            data = &data[..room.saturating_sub(off)];
            fin = false;
        }
        if self.fin_received || self.rd_shut {
            // After our reader is gone, data is accepted and discarded.
            if !data.is_empty() && self.rd_shut && off == 0 {
                self.rcv_nxt = self.rcv_nxt.wrapping_add(data.len() as u32);
                self.ack_now = true;
            }
            data = &[];
        }
        if !data.is_empty() {
            if off == 0 {
                if !self.rx.write_at(0, data) {
                    // No page for it: as if lost (the peer resends it); the ACK tells it
                    // where we are.
                    self.ack_now = true;
                    return;
                }
                let _ = self.asm.add(0, data.len() as u32);
                let n = self.asm.take_front();
                self.rx.commit(n as usize);
                self.rcv_nxt = self.rcv_nxt.wrapping_add(n);
                if !self.asm.is_empty() || n as usize > data.len() {
                    // Filled a hole (or still holes left): ACK at once (RFC 5681 4.2).
                    self.ack_now = true;
                }
                self.segs_unacked += 1;
                if self.segs_unacked >= 2 {
                    self.ack_now = true;
                } else if self.delack_at.is_none() {
                    self.delack_at = Some(now + self.p.delayed_ack);
                }
            } else {
                // Out of order: stash at its offset (if the assembler can track it and a page
                // can be had), duplicate ACK at once.
                let mut asm = self.asm.clone();
                if asm.add(off as u32, (off + data.len()) as u32) && self.rx.write_at(off, data) {
                    self.asm = asm;
                }
                if self.ack_now {
                    self.dup_acks_owed = (self.dup_acks_owed + 1).min(3);
                }
                self.ack_now = true;
                fin = false;
            }
        }
        if fin && seq.wrapping_add(data.len() as u32) == self.rcv_nxt && self.asm.is_empty() {
            self.rcv_nxt = self.rcv_nxt.wrapping_add(1);
            self.fin_received = true;
            self.ack_now = true;
            match self.state {
                State::Established => self.state = State::CloseWait,
                State::FinWait1 => {
                    // Our FIN not acknowledged yet (else we would be in FIN-WAIT-2).
                    self.state = State::Closing;
                }
                State::FinWait2 => self.enter_time_wait(now),
                _ => {}
            }
        }
    }

    fn enter_time_wait(&mut self, now: u64) {
        self.state = State::TimeWait;
        self.rto_at = None;
        self.persist_at = None;
        self.delack_at = None;
        self.close_at = Some(now + self.p.time_wait);
        self.ack_now = true;
        // Nothing can be sent any more: drop the send buffer now, and the receive buffer
        // as soon as the application has read what is left (see `recv`).
        self.tx.free_storage();
        self.asm.clear();
        self.rx.discard_ahead();
        if self.rx.is_empty() {
            self.rx.free_storage();
        }
    }

    fn advance_rcv_adv(&mut self) {
        let w = self.advertised_window() as u32;
        self.rcv_adv = self.rcv_nxt.wrapping_add(w << self.rcv_wscale);
    }

    fn advertised_window(&self) -> u16 {
        (self.rcv_window() >> self.rcv_wscale).min(0xffff) as u16
    }

    // ---------------------------------------------------------------------------------------
    // Output
    // ---------------------------------------------------------------------------------------

    fn repr(&self, seq: u32, flags: u8) -> Repr {
        Repr {
            src_port: self.local.port,
            dst_port: self.remote.port,
            seq,
            ack: if flags & ACK != 0 { self.rcv_nxt } else { 0 },
            flags,
            window: if flags & SYN != 0 {
                // Unscaled in SYNs; buffers may not be allocated yet (listener children).
                self.rx.capacity().min(0xffff) as u16
            } else {
                self.advertised_window()
            },
            opts: Options::default(),
        }
    }

    /// Whether [`next_segment`](Self::next_segment) may have something to send.
    pub fn wants_output(&self) -> bool {
        match self.state {
            State::Closed | State::Listen => false,
            State::SynSent | State::SynReceived => self.snd_nxt == self.iss || self.ack_now,
            State::TimeWait => self.ack_now,
            _ => {
                self.ack_now
                    || self.dup_acks_owed > 0
                    || self.probe_now
                    || self.rexmit_one
                    || self.unsent() > 0
                    || (self.fin_queued && !self.fin_pending_sent())
            }
        }
    }

    /// Data bytes queued but not yet sent.
    fn unsent(&self) -> usize {
        let off = self.snd_nxt.wrapping_sub(self.snd_una) as usize;
        self.tx.len().saturating_sub(off)
    }

    /// The FIN is at or before `snd_nxt` (sent and not rolled back), or acknowledged.
    fn fin_pending_sent(&self) -> bool {
        self.fin_acked
            || (self.fin_sent && self.snd_nxt.wrapping_sub(self.snd_una) as usize > self.tx.len())
    }

    /// Largest payload the next [`next_segment`](Self::next_segment) can carry (a bound
    /// for sizing its buffer).
    pub fn max_payload(&self) -> usize {
        self.tx.len().min(self.mss as usize)
    }

    /// Next segment to send now, if any, with at most `max_len` bytes of payload (the caller
    /// could only get a smaller buffer; the peer takes any size up to its MSS). Updates send
    /// state as if it was sent.
    pub fn next_segment(&mut self, now: u64, max_len: usize) -> Option<Out> {
        let mss = (self.mss as usize).min(max_len).max(1);
        match self.state {
            State::Closed | State::Listen => return None,
            State::SynSent | State::SynReceived => {
                if self.snd_nxt == self.iss {
                    let flags = if self.state == State::SynSent {
                        SYN
                    } else {
                        SYN | ACK
                    };
                    let mut r = self.repr(self.iss, flags);
                    r.opts.mss = Some(self.mss_local);
                    // In a SYN-ACK only if the peer offered it (`take_syn` zeroed ours if not).
                    if self.state == State::SynSent || self.rcv_wscale > 0 || self.snd_wscale > 0 {
                        r.opts.wscale = Some(self.rcv_wscale);
                    }
                    if self.state == State::SynSent && self.cwnd == 0 {
                        self.cwnd = self.mss;
                    }
                    self.snd_nxt = self.iss.wrapping_add(1);
                    self.snd_max = self.snd_nxt;
                    if self.retries == 0 {
                        self.rtt_seq = Some((self.snd_nxt, now));
                    } else {
                        self.stats.retransmits += 1;
                    }
                    self.rto_at = Some(now + self.rto);
                    self.ack_now = false;
                    return Some(Out {
                        repr: r,
                        data_off: 0,
                        len: 0,
                    });
                }
                if self.state == State::SynReceived && self.ack_now {
                    self.ack_now = false;
                    return Some(self.ack_only());
                }
                return None;
            }
            State::TimeWait => {
                if self.ack_now {
                    self.ack_now = false;
                    return Some(self.ack_only());
                }
                return None;
            }
            _ => {}
        }
        if self.rexmit_one {
            self.rexmit_one = false;
            let len = self.tx.len().min(mss);
            let fin = self.fin_sent && !self.fin_acked && len == self.tx.len();
            if len > 0 || fin {
                let mut flags = ACK;
                if fin {
                    flags |= FIN;
                }
                if len > 0 && len == self.tx.len() {
                    flags |= PSH;
                }
                let r = self.repr(self.snd_una, flags);
                self.after_send(now);
                self.stats.retransmits += 1;
                if self.rto_at.is_none() {
                    self.rto_at = Some(now + self.rto);
                }
                return Some(Out {
                    repr: r,
                    data_off: 0,
                    len,
                });
            }
        }
        let off = self.snd_nxt.wrapping_sub(self.snd_una) as usize;
        let avail = self.tx.len().saturating_sub(off);
        let in_flight = self.snd_nxt.wrapping_sub(self.snd_una);
        let wnd = self.snd_wnd.min(self.cwnd.max(self.mss));
        let usable = wnd.saturating_sub(in_flight) as usize;
        let mut len = avail.min(usable).min(mss);
        // Sender SWS avoidance: no runt segments while others are in flight.
        if len < mss && len < avail && in_flight > 0 {
            len = 0;
        }
        let fin = self.fin_queued && !self.fin_pending_sent() && off + len == self.tx.len();
        if len > 0 || fin {
            let mut flags = ACK;
            if fin {
                flags |= FIN;
            }
            if len > 0 && off + len == self.tx.len() {
                flags |= PSH;
            }
            let seq = self.snd_nxt;
            let r = self.repr(seq, flags);
            let end = seq.wrapping_add(len as u32 + fin as u32);
            if seq_lt(seq, self.snd_max) {
                self.stats.retransmits += 1;
            } else if self.rtt_seq.is_none() && self.retries == 0 {
                self.rtt_seq = Some((end, now));
            }
            self.snd_nxt = end;
            if seq_gt(end, self.snd_max) {
                self.snd_max = end;
            }
            if fin {
                self.fin_sent = true;
            }
            if self.rto_at.is_none() {
                self.rto_at = Some(now + self.rto);
            }
            self.after_send(now);
            return Some(Out {
                repr: r,
                data_off: off,
                len,
            });
        }
        // Zero window with data waiting and nothing in flight: persist.
        if avail > 0 && self.snd_wnd == 0 && in_flight == 0 && self.persist_at.is_none() {
            self.persist_at = Some(now + self.backed_off(self.rto, self.persist_backoff));
            self.rto_at = None;
        }
        if self.probe_now {
            self.probe_now = false;
            let r = self.repr(self.snd_una.wrapping_sub(1), ACK);
            self.after_send(now);
            return Some(Out {
                repr: r,
                data_off: 0,
                len: 0,
            });
        }
        if self.ack_now {
            return Some(self.ack_only());
        }
        if self.dup_acks_owed > 0 {
            self.dup_acks_owed -= 1;
            return Some(self.ack_only());
        }
        None
    }

    fn ack_only(&mut self) -> Out {
        let r = self.repr(self.snd_nxt, ACK);
        self.ack_now = false;
        self.delack_at = None;
        self.segs_unacked = 0;
        self.advance_rcv_adv();
        Out {
            repr: r,
            data_off: 0,
            len: 0,
        }
    }

    /// Every segment carries an up-to-date ACK and window.
    fn after_send(&mut self, _now: u64) {
        self.ack_now = false;
        self.delack_at = None;
        self.segs_unacked = 0;
        self.advance_rcv_adv();
    }
}

/// The RST answering `seg` (RFC 9293 3.10.7.1), for a segment that matches no connection.
pub fn rst_for(seg: &Segment, local: SocketAddr, remote: SocketAddr) -> Repr {
    if seg.has(ACK) {
        Repr {
            src_port: local.port,
            dst_port: remote.port,
            seq: seg.ack,
            ack: 0,
            flags: RST,
            window: 0,
            opts: Options::default(),
        }
    } else {
        Repr {
            src_port: local.port,
            dst_port: remote.port,
            seq: 0,
            ack: seg.seq.wrapping_add(seg.seq_len()),
            flags: RST | ACK,
            window: 0,
            opts: Options::default(),
        }
    }
}
