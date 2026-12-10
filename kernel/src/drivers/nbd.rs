//! Network block device: a [`BlockDevice`] whose storage is an NBD export at the far end of a
//! TCP connection — the client side of the NBD protocol (newstyle negotiation with the fixed
//! handshake, `NBD_OPT_GO`, simple replies; no TLS, no structured replies). Protocol:
//! https://github.com/NetworkBlockDevice/nbd/blob/master/doc/proto.md
//!
//! Created by the boot argument `nbd=<ip>:<port>[/<export>]`, which makes that export the data
//! disk (`crate::fs::disk::mount_data`).
//!
//! # Requests
//! A connection carries one request at a time, and a semaphore lets one thread at a time use
//! it: callers queue, nothing is pipelined. Every request has a cookie of its own ("handle"),
//! and a reply that does not carry it is a protocol error. Large transfers are split into
//! requests of at most [`Tuning::chunk`] bytes, never more than the server's maximum payload,
//! and always whole blocks.
//!
//! # Block size
//! The device's block size is the export's minimum block size (`NBD_INFO_BLOCK_SIZE` is asked
//! for; a server that says nothing gets 512 bytes), at least 512 and at most 4 KiB: one above
//! 4 KiB, the filesystem's own block, is refused.
//!
//! # Timeouts
//! Every wait is bounded. A connection attempt (TCP handshake and NBD negotiation) gets
//! [`Tuning::connect_timeout`]; a request gets [`Tuning::request_timeout`] for its reply,
//! counted from its last byte sent; and an I/O call as a whole never takes more than
//! [`Tuning::recover_timeout`], the wait for the device while another thread has it included:
//! what is left of that is all any wait in it may use.
//!
//! # Recovery
//! When a request fails because the connection did (end of stream, reset, no reply in time, a
//! protocol error) or the server announced its shutdown, the connection is given up
//! (`NBD_CMD_DISC`, then closed: a reply still on its way can then never be taken for another
//! request's) and the request is repeated on a new one. Reads, writes and flushes are
//! idempotent, so that is safe for the data on the server. New connections are attempted with
//! a backoff that doubles up to [`Tuning::backoff_max`]; an I/O call that finds no working
//! connection within [`Tuning::recover_timeout`] fails with [`BlockError::Io`] instead of
//! hanging its caller. A request the server *answered* with an error is not repeated: it fails
//! at once and the connection stays in use.
//!
//! # Flush
//! * The export advertises `NBD_FLAG_SEND_FLUSH`: `flush()` sends `NBD_CMD_FLUSH` and returns
//!   once the server replied, which the protocol defines as "every write it had replied to
//!   before has reached permanent storage".
//! * It advertises only `NBD_FLAG_SEND_FUA`: every write carries `NBD_CMD_FLAG_FUA`, so each
//!   acknowledged write is durable by itself and `flush()` sends nothing.
//! * Neither: the export is write-through, and `flush()` sends nothing.
//!
//! A flush covers the writes the server acknowledged on the *current* connection. After a
//! reconnection those of the connection that was lost are covered too only if the server set
//! `NBD_FLAG_CAN_MULTI_CONN` — or, as with the usual servers, if all its connections share
//! one backend and one cache.
//!
//! # Disconnect
//! `NBD_CMD_DISC` (it has no reply) ends the session whenever the device itself gives a
//! connection up, and when the device is dropped. At power off there is no hook for block
//! devices: that session ends with the TCP connection.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;

use vibe_abi::signals;
use vibe_net::{Error as NErr, Ipv4Addr, Kind, SocketAddr, Stack};

use super::block::{self, BlockDevice, BlockError};
use crate::net::{self, Socket};
use crate::object::signal::{self, WaitOutcome};
use crate::sync::{Mutex, Semaphore};
use crate::time::Instant;
use crate::{debug, info, sched, warn};

#[cfg(feature = "selftest")]
mod tests;

// ------------------------------------------------------------------------------------------
// Wire format
// ------------------------------------------------------------------------------------------

/// `"NBDMAGIC"`: the first word of every greeting.
const INIT_MAGIC: u64 = 0x4e42_444d_4147_4943;
/// `"IHAVEOPT"`: the second word of a newstyle greeting, and the magic of every option.
const OPTION_MAGIC: u64 = 0x4948_4156_454f_5054;
const OPTION_REPLY_MAGIC: u64 = 0x0003_e889_0455_65a9;
const REQUEST_MAGIC: u32 = 0x2560_9513;
const SIMPLE_REPLY_MAGIC: u32 = 0x6744_6698;

/// Handshake flag: the server takes its options one at a time and answers each.
const FIXED_NEWSTYLE: u16 = 1 << 0;
/// Client flags: we speak fixed newstyle, and take the reserved zero bytes (no `NO_ZEROES`).
const C_FIXED_NEWSTYLE: u32 = 1;

const OPT_GO: u32 = 7;
const REP_ACK: u32 = 1;
const REP_INFO: u32 = 3;
/// Bit 31 of an option reply type: the server said no, the data is a message for humans.
const REP_ERR_BIT: u32 = 1 << 31;
const INFO_EXPORT: u16 = 0;
const INFO_BLOCK_SIZE: u16 = 3;

const CMD_READ: u16 = 0;
const CMD_WRITE: u16 = 1;
const CMD_DISC: u16 = 2;
const CMD_FLUSH: u16 = 3;
const CMD_FLAG_FUA: u16 = 1 << 0;

/// Transmission flags.
const FLAG_HAS_FLAGS: u16 = 1 << 0;
const FLAG_READ_ONLY: u16 = 1 << 1;
const FLAG_SEND_FLUSH: u16 = 1 << 2;
const FLAG_SEND_FUA: u16 = 1 << 3;
const FLAG_CAN_MULTI_CONN: u16 = 1 << 8;

/// `NBD_ESHUTDOWN`: the server is going away and the client must disconnect.
const ESHUTDOWN: u32 = 108;

const REQUEST_LEN: usize = 28;
const REPLY_LEN: usize = 16;
/// Magic, option, reply type, length.
const OPTION_REPLY_LEN: usize = 20;
/// Strings are at most this long in the protocol.
const MAX_NAME: usize = 4096;
/// Of an error reply's message, what is kept for the log.
const MAX_MESSAGE: usize = 96;
/// The protocol's default: a server that says nothing takes this much in one request.
const DEFAULT_MAX_PAYLOAD: u32 = 1 << 25;
/// Largest minimum block size the filesystem layer works with (its own block).
const MAX_BLOCK_SIZE: usize = 4096;

// ------------------------------------------------------------------------------------------
// Sockets
// ------------------------------------------------------------------------------------------

/// Socket signals waited for: the side in question, or the peer's end (an error is pending
/// counts as that too).
const READABLE: u32 = signals::READABLE | signals::PEER_CLOSED;
const WRITABLE: u32 = signals::WRITABLE | signals::PEER_CLOSED;

/// Why a connection attempt, or a request on it, failed.
#[derive(Clone, Debug)]
pub enum Fail {
    /// A deadline passed.
    Timeout,
    /// The network could not carry it: refused, unreachable, reset, end of stream, the
    /// stack's own error.
    Net(NErr),
    /// The server said no: an option reply type during the negotiation, an error code in the
    /// transmission phase. `message` is the start of what it sent along, `len` its length.
    Server {
        code: u32,
        message: [u8; MAX_MESSAGE],
        len: usize,
    },
    /// What came back is not the protocol that was negotiated.
    Protocol(&'static str),
    NoMemory,
}

impl Fail {
    fn code(code: u32) -> Fail {
        Fail::Server {
            code,
            message: [0; MAX_MESSAGE],
            len: 0,
        }
    }
}

impl fmt::Display for Fail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Fail::Timeout => f.write_str("timed out"),
            Fail::Net(e) => write!(f, "network: {e:?}"),
            Fail::Server { code, message, len } => {
                write!(f, "the server answered {code:#x}")?;
                if *len != 0 {
                    // Printable ASCII only: the text comes from the far end.
                    f.write_str(" (")?;
                    for &b in &message[..*len] {
                        write!(
                            f,
                            "{}",
                            if (0x20..0x7f).contains(&b) {
                                b as char
                            } else {
                                '?'
                            }
                        )?;
                    }
                    f.write_str(")")?;
                }
                Ok(())
            }
            Fail::Protocol(s) => write!(f, "protocol error: {s}"),
            Fail::NoMemory => f.write_str("out of memory"),
        }
    }
}

/// What one call on the stack for a socket came to.
enum Step<T> {
    Done(T),
    /// `WouldBlock`: the socket's signals say when there is something to do.
    Later,
    Failed(Fail),
}

/// One call on the stack for `sock`. On `WouldBlock` the socket's published readiness is
/// brought up to date in the same step that found nothing to do, so the wait that follows
/// cannot sleep on a stale signal.
fn try_step<T>(sock: &Socket, op: impl FnOnce(&mut Stack, u64) -> Result<T, NErr>) -> Step<T> {
    let r = net::with(|st, now| match op(st, now) {
        Err(NErr::WouldBlock) => {
            sock.set_readiness(st.readiness(sock.id()));
            Err(NErr::WouldBlock)
        }
        r => r,
    });
    match r {
        Some(Ok(v)) => Step::Done(v),
        Some(Err(NErr::WouldBlock)) => Step::Later,
        Some(Err(e)) => Step::Failed(Fail::Net(e)),
        None => Step::Failed(Fail::Net(NErr::NetDown)),
    }
}

/// Waits for one of `mask`'s signals on `sock`, no longer than `deadline`.
fn wait(sock: &Socket, mask: u32, deadline: Instant) -> Result<(), Fail> {
    match signal::wait(&[(sock.signal_state(), mask)], Some(deadline), || false) {
        WaitOutcome::Satisfied => Ok(()),
        // The cancel test never says so: only the deadline ends a wait without a signal.
        WaitOutcome::TimedOut | WaitOutcome::Canceled => Err(Fail::Timeout),
    }
}

/// Sends all of `data`.
fn send_all(sock: &Socket, mut data: &[u8], deadline: Instant) -> Result<(), Fail> {
    while !data.is_empty() {
        match try_step(sock, |st, now| st.send(sock.id(), data, now)) {
            // Not what the stack does with a non-empty buffer; never a spin on it, though.
            Step::Done(0) => wait(sock, WRITABLE, deadline)?,
            Step::Done(n) => data = &data[n..],
            Step::Later => wait(sock, WRITABLE, deadline)?,
            Step::Failed(e) => return Err(e),
        }
    }
    Ok(())
}

/// Receives exactly enough to fill `out`. End of stream before that is a lost connection.
fn recv_exact(sock: &Socket, mut out: &mut [u8], deadline: Instant) -> Result<(), Fail> {
    while !out.is_empty() {
        match try_step(sock, |st, _| st.recv(sock.id(), out)) {
            Step::Done(0) => return Err(Fail::Net(NErr::Closed)),
            Step::Done(n) => out = &mut out[n..],
            Step::Later => wait(sock, READABLE, deadline)?,
            Step::Failed(e) => return Err(e),
        }
    }
    Ok(())
}

/// Receives and discards `n` bytes.
fn skip(sock: &Socket, mut n: usize, deadline: Instant) -> Result<(), Fail> {
    let mut sink = [0u8; 128];
    while n > 0 {
        let k = n.min(sink.len());
        recv_exact(sock, &mut sink[..k], deadline)?;
        n -= k;
    }
    Ok(())
}

fn be16(b: &[u8]) -> u16 {
    u16::from_be_bytes([b[0], b[1]])
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

fn be64(b: &[u8]) -> u64 {
    b.iter().fold(0, |v, &x| (v << 8) | x as u64)
}

// ------------------------------------------------------------------------------------------
// Negotiation
// ------------------------------------------------------------------------------------------

/// What one negotiation said about the export.
#[derive(Clone, Copy)]
struct Export {
    size: u64,
    /// Transmission flags (`NBD_FLAG_*`).
    flags: u16,
    /// Smallest addressable unit; 1 unless the server said otherwise.
    min_block: u32,
    /// Largest payload of one request; 0 as "no limit".
    max_payload: u32,
    /// `NBD_INFO_EXPORT` arrived.
    seen: bool,
}

impl Default for Export {
    fn default() -> Self {
        Export {
            size: 0,
            flags: 0,
            min_block: 1,
            max_payload: DEFAULT_MAX_PAYLOAD,
            seen: false,
        }
    }
}

/// The fixed-newstyle negotiation up to `NBD_OPT_GO`: nothing waits past `deadline`.
fn negotiate(sock: &Socket, export: &str, deadline: Instant) -> Result<Export, Fail> {
    let mut hello = [0u8; 18];
    recv_exact(sock, &mut hello, deadline)?;
    if be64(&hello[..8]) != INIT_MAGIC || be64(&hello[8..16]) != OPTION_MAGIC {
        return Err(Fail::Protocol(
            "not an NBD server with newstyle negotiation",
        ));
    }
    if be16(&hello[16..18]) & FIXED_NEWSTYLE == 0 {
        // Such a server takes a single option and closes on any other: no `NBD_OPT_GO`.
        return Err(Fail::Protocol("the server has no fixed newstyle handshake"));
    }
    send_all(sock, &C_FIXED_NEWSTYLE.to_be_bytes(), deadline)?;

    // `NBD_OPT_GO`: the name, then the information wanted. The size constraints are asked
    // for (a server with other than the default ones refuses clients that do not).
    let name = export.as_bytes();
    if name.len() > MAX_NAME {
        return Err(Fail::Protocol("export name longer than 4096 bytes"));
    }
    let data = 4 + name.len() + 2 + 4;
    let mut opt = Vec::new();
    opt.try_reserve_exact(16 + data)
        .map_err(|_| Fail::NoMemory)?;
    opt.extend_from_slice(&OPTION_MAGIC.to_be_bytes());
    opt.extend_from_slice(&OPT_GO.to_be_bytes());
    opt.extend_from_slice(&(data as u32).to_be_bytes());
    opt.extend_from_slice(&(name.len() as u32).to_be_bytes());
    opt.extend_from_slice(name);
    opt.extend_from_slice(&2u16.to_be_bytes());
    opt.extend_from_slice(&INFO_EXPORT.to_be_bytes());
    opt.extend_from_slice(&INFO_BLOCK_SIZE.to_be_bytes());
    send_all(sock, &opt, deadline)?;

    let mut e = Export::default();
    let mut head = [0u8; OPTION_REPLY_LEN];
    loop {
        recv_exact(sock, &mut head, deadline)?;
        if be64(&head[..8]) != OPTION_REPLY_MAGIC {
            return Err(Fail::Protocol("bad magic in an option reply"));
        }
        if be32(&head[8..12]) != OPT_GO {
            return Err(Fail::Protocol(
                "an option reply to something we did not ask for",
            ));
        }
        let (kind, len) = (be32(&head[12..16]), be32(&head[16..20]) as usize);
        // Strings are at most 4096 bytes in the protocol: nothing legit is longer, and a
        // longer one would only be work.
        if len > MAX_NAME + 2 {
            return Err(Fail::Protocol(
                "an option reply longer than the protocol allows",
            ));
        }
        if kind & REP_ERR_BIT != 0 {
            return Err(server_said_no(sock, kind, len, deadline));
        }
        match kind {
            REP_INFO => read_info(sock, len, &mut e, deadline)?,
            REP_ACK => {
                skip(sock, len, deadline)?;
                if !e.seen {
                    return Err(Fail::Protocol(
                        "no export information before the acknowledgement",
                    ));
                }
                return Ok(e);
            }
            _ => return Err(Fail::Protocol("unknown option reply")),
        }
    }
}

/// The failure for an error reply: its code, and the start of the message it carried.
fn server_said_no(sock: &Socket, code: u32, len: usize, deadline: Instant) -> Fail {
    let mut message = [0u8; MAX_MESSAGE];
    let keep = len.min(message.len());
    let whole = recv_exact(sock, &mut message[..keep], deadline).is_ok()
        && skip(sock, len - keep, deadline).is_ok();
    Fail::Server {
        code,
        message,
        len: if whole { keep } else { 0 },
    }
}

/// One `NBD_REP_INFO`: `len` bytes, the 16-bit information type first.
fn read_info(sock: &Socket, len: usize, e: &mut Export, deadline: Instant) -> Result<(), Fail> {
    if len < 2 {
        return Err(Fail::Protocol("short information reply"));
    }
    let mut t = [0u8; 2];
    recv_exact(sock, &mut t, deadline)?;
    let rest = len - 2;
    match (be16(&t), rest) {
        // 12 bytes by the protocol; anything a later one adds is skipped.
        (INFO_EXPORT, n) if n >= 10 => {
            let mut b = [0u8; 10];
            recv_exact(sock, &mut b, deadline)?;
            e.size = be64(&b[..8]);
            e.flags = be16(&b[8..]);
            e.seen = true;
            skip(sock, n - 10, deadline)?;
        }
        // Minimum block size, preferred block size, maximum payload size.
        (INFO_BLOCK_SIZE, 12) => {
            let mut b = [0u8; 12];
            recv_exact(sock, &mut b, deadline)?;
            (e.min_block, e.max_payload) = (be32(&b), be32(&b[8..]));
        }
        // An earlier draft of the protocol sent them 64 bits wide.
        (INFO_BLOCK_SIZE, 24) => {
            let mut b = [0u8; 24];
            recv_exact(sock, &mut b, deadline)?;
            let word = |i: usize| u32::try_from(be64(&b[i..i + 8])).unwrap_or(u32::MAX);
            (e.min_block, e.max_payload) = (word(0), word(16));
        }
        // The name, a description, something newer: not needed.
        _ => skip(sock, rest, deadline)?,
    }
    Ok(())
}

/// A request's data while it is retried: a write's bytes, or the room for a read's (the
/// other one is empty).
struct Data<'a> {
    write: &'a [u8],
    read: &'a mut [u8],
}

impl<'a> Data<'a> {
    /// Neither: a flush, a disconnect.
    fn none() -> Data<'static> {
        Data {
            write: &[],
            read: &mut [],
        }
    }

    fn len(&self) -> usize {
        self.write.len() + self.read.len()
    }

    /// The part in `range`, borrowing this one (the empty half stays empty).
    fn part(&mut self, range: core::ops::Range<usize>) -> Data<'_> {
        Data {
            write: self.write.get(range.clone()).unwrap_or(&[]),
            read: self.read.get_mut(range).unwrap_or(&mut []),
        }
    }
}

// ------------------------------------------------------------------------------------------
// Connection
// ------------------------------------------------------------------------------------------

/// One TCP connection that finished its negotiation.
struct Link {
    sock: Arc<Socket>,
    /// The export takes `NBD_CMD_FLUSH`.
    flush: bool,
    /// No `NBD_CMD_FLUSH` here, but `NBD_CMD_FLAG_FUA`: every write is durable by itself.
    fua_writes: bool,
}

/// How long `NBD_CMD_DISC` may take to leave (it gets no reply).
const DISC_TIMEOUT: Duration = Duration::from_millis(500);

impl Link {
    /// Opens a connection and negotiates; nothing waits past `deadline`.
    fn connect(target: Target, deadline: Instant) -> Result<(Link, Export), Fail> {
        let sock = socket()?;
        // On failure `sock` is dropped here, and the stack closes it on its next step.
        let export = start(&sock, target, deadline)?;
        Ok((
            Link {
                flush: export.flags & FLAG_SEND_FLUSH != 0,
                fua_writes: export.flags & FLAG_SEND_FLUSH == 0
                    && export.flags & FLAG_SEND_FUA != 0,
                sock,
            },
            export,
        ))
    }

    /// One request and its reply. A write's data is sent, a read's is where the reply lands.
    /// Sending waits no longer than `by`; the reply gets `timeout`, counted from the
    /// request's last byte sent, and never past `by`.
    fn request(
        &self,
        cmd: u16,
        handle: u64,
        offset: u64,
        data: &mut Data,
        by: Instant,
        timeout: Duration,
    ) -> Result<(), Fail> {
        let len = data.len() as u32;
        let mut h = [0u8; REQUEST_LEN];
        h[..4].copy_from_slice(&REQUEST_MAGIC.to_be_bytes());
        let fua = self.fua_writes && cmd == CMD_WRITE;
        h[4..6].copy_from_slice(&(if fua { CMD_FLAG_FUA } else { 0 }).to_be_bytes());
        h[6..8].copy_from_slice(&cmd.to_be_bytes());
        h[8..16].copy_from_slice(&handle.to_be_bytes());
        h[16..24].copy_from_slice(&offset.to_be_bytes());
        h[24..].copy_from_slice(&len.to_be_bytes());
        let sock: &Socket = &self.sock;
        send_all(sock, &h, by)?;
        send_all(sock, data.write, by)?;
        if cmd == CMD_DISC {
            return Ok(()); // there is no reply, and nothing may follow it
        }
        let until = by.min(Instant::now() + timeout);
        let mut r = [0u8; REPLY_LEN];
        recv_exact(sock, &mut r, until)?;
        if r[..4] != SIMPLE_REPLY_MAGIC.to_be_bytes() {
            return Err(Fail::Protocol("bad magic in a reply"));
        }
        if r[8..] != handle.to_be_bytes() {
            return Err(Fail::Protocol("a reply to another request"));
        }
        let error = be32(&r[4..8]);
        if error != 0 {
            return Err(Fail::code(error));
        }
        if cmd == CMD_READ {
            recv_exact(sock, data.read, until)?;
        }
        Ok(())
    }

    /// Ends the session as the protocol wants it ended. Best effort: a connection that is
    /// being given up may no longer carry it, and nothing waits past `by`.
    fn disc(&self, by: Instant) {
        let _ = self.request(CMD_DISC, 0, 0, &mut Data::none(), by, Duration::ZERO);
    }
}

/// A fresh TCP socket object.
fn socket() -> Result<Arc<Socket>, Fail> {
    net::with(|st, _| {
        let id = st.socket(Kind::Tcp)?;
        Ok::<_, NErr>(Socket::new(id, Kind::Tcp, st.readiness(id)))
    })
    .ok_or(Fail::Net(NErr::NetDown))?
    .map_err(Fail::Net)
}

/// Starts the TCP handshake and waits for it; then the negotiation.
fn start(sock: &Socket, target: Target, deadline: Instant) -> Result<Export, Fail> {
    match try_step(sock, |st, now| st.connect(sock.id(), target.addr, now)) {
        Step::Done(()) => {}
        // Not what the stack does with a fresh socket.
        Step::Later => return Err(Fail::Protocol("a fresh socket was already connecting")),
        Step::Failed(e) => return Err(e),
    }
    wait(sock, WRITABLE, deadline)?;
    match try_step(sock, |st, _| st.connect_status(sock.id())) {
        Step::Done(()) => {}
        // Still handshaking: the deadline passed above.
        Step::Later => return Err(Fail::Timeout),
        Step::Failed(e) => return Err(e),
    }
    negotiate(sock, target.export, deadline)
}

// ------------------------------------------------------------------------------------------
// Device
// ------------------------------------------------------------------------------------------

/// Where the export lives.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Target {
    pub addr: SocketAddr,
    /// Export name as the server knows it (`""`: its default export).
    pub export: &'static str,
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.addr)?;
        if !self.export.is_empty() {
            write!(f, "/{}", self.export)?;
        }
        Ok(())
    }
}

/// Parses `nbd=<ip>:<port>[/<export>]`.
pub fn parse_target(spec: &'static str) -> Option<Target> {
    let (ip, rest) = spec.split_once(':')?;
    let (port, export) = match rest.split_once('/') {
        Some((p, e)) => (p, e),
        None => (rest, ""),
    };
    let ip = Ipv4Addr::parse(ip)?;
    // Digits only, as for the address: no `+`, no spaces.
    if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port = u16::try_from(port.parse::<u32>().ok()?).ok()?;
    (port != 0).then_some(Target {
        addr: SocketAddr::v4(ip, port),
        export,
    })
}

/// Time limits and request size of an [`NbdBlock`]. The defaults are for a real disk on a
/// real link; tests use shorter ones.
#[derive(Clone, Copy, Debug)]
pub struct Tuning {
    /// One connection attempt: the TCP handshake and the NBD negotiation.
    pub connect_timeout: Duration,
    /// One request: from its last byte sent to its whole reply received.
    pub request_timeout: Duration,
    /// How long one I/O call keeps trying to get its request through before it fails.
    pub recover_timeout: Duration,
    /// Wait before the second connection attempt; it doubles with each further one.
    pub backoff_first: Duration,
    /// The most that wait grows to.
    pub backoff_max: Duration,
    /// The most data in one request, before the server's maximum and whole blocks narrow it.
    pub chunk: usize,
}

impl Default for Tuning {
    fn default() -> Self {
        Tuning {
            connect_timeout: Duration::from_secs(10),
            request_timeout: Duration::from_secs(10),
            recover_timeout: Duration::from_secs(30),
            backoff_first: Duration::from_millis(250),
            backoff_max: Duration::from_secs(5),
            chunk: 64 * 1024,
        }
    }
}

/// How long boot waits for the server (`nbd=` on the command line): the network must be
/// configured and the server must answer within this time, or there is no `/data` at all.
pub const BOOT_TIMEOUT: Duration = Duration::from_secs(15);

/// The longest `nbdwait=SECS` may extend that wait.
const BOOT_TIMEOUT_MAX: Duration = Duration::from_secs(600);

/// [`BOOT_TIMEOUT`], or `nbdwait=SECS` (1..=600) when the link to the server comes up late:
/// a USB gadget only gets its host-side address after the host has enumerated it.
fn boot_timeout() -> Duration {
    match crate::bootargs::value("nbdwait").map(str::parse::<u64>) {
        None => BOOT_TIMEOUT,
        Some(Ok(s)) if s > 0 => Duration::from_secs(s).min(BOOT_TIMEOUT_MAX),
        Some(_) => {
            warn!(
                "nbd: nbdwait= expects seconds, using {} s",
                BOOT_TIMEOUT.as_secs()
            );
            BOOT_TIMEOUT
        }
    }
}

/// Counters (diagnostics and self-tests).
#[derive(Default)]
pub struct Stats {
    /// Negotiations that succeeded.
    pub connects: AtomicU64,
    /// Connection attempts that failed.
    pub failures: AtomicU64,
    /// Connections given up because a request failed on them.
    pub lost: AtomicU64,
    /// Requests that got their reply.
    pub requests: AtomicU64,
    /// Requests with no reply in time.
    pub timeouts: AtomicU64,
    /// Requests the server answered with an error.
    pub server_errors: AtomicU64,
}

/// [`Stats`] at one moment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatValues {
    pub connects: u64,
    pub failures: u64,
    pub lost: u64,
    pub requests: u64,
    pub timeouts: u64,
    pub server_errors: u64,
}

impl Stats {
    pub fn read(&self) -> StatValues {
        StatValues {
            connects: self.connects.load(Ordering::Relaxed),
            failures: self.failures.load(Ordering::Relaxed),
            lost: self.lost.load(Ordering::Relaxed),
            requests: self.requests.load(Ordering::Relaxed),
            timeouts: self.timeouts.load(Ordering::Relaxed),
            server_errors: self.server_errors.load(Ordering::Relaxed),
        }
    }
}

/// What only the thread that holds the gate touches.
struct State {
    link: Option<Link>,
    /// Cookie of the next request. Moved on at every send, so the reply to a request given
    /// up on can never pass for the answer to a later one.
    handle: u64,
    /// Wait before the next connection attempt, and when it is due (`None`: now).
    backoff: Duration,
    retry_at: Option<Instant>,
    /// What the last connection attempt failed with.
    last: Option<Fail>,
}

/// The right to use the connection: the gate's one unit, given back on drop.
struct Owner<'a>(&'a Semaphore);

impl Drop for Owner<'_> {
    fn drop(&mut self) {
        self.0.release();
    }
}

/// An NBD export as a block device. See the module docs.
pub struct NbdBlock {
    name: String,
    target: Target,
    tuning: Tuning,
    /// One thread at a time owns the connection (for a whole I/O call).
    gate: Semaphore,
    state: Mutex<State>,
    /// The export's, from its first negotiation; a connection that answers with another
    /// export is refused. `block_size` 0: nothing negotiated yet.
    blocks: AtomicU64,
    block_size: AtomicUsize,
    /// The largest payload of one request (whole blocks).
    request_len: AtomicUsize,
    read_only: AtomicBool,
    connected: AtomicBool,
    stats: Stats,
}

impl NbdBlock {
    fn new(name: &str, target: Target, tuning: Tuning) -> NbdBlock {
        NbdBlock {
            name: String::from(name),
            target,
            tuning,
            gate: Semaphore::new(1),
            state: Mutex::new(State {
                link: None,
                handle: 0,
                backoff: tuning.backoff_first,
                retry_at: None,
                last: None,
            }),
            blocks: AtomicU64::new(0),
            block_size: AtomicUsize::new(0),
            request_len: AtomicUsize::new(0),
            read_only: AtomicBool::new(false),
            connected: AtomicBool::new(false),
            stats: Stats::default(),
        }
    }

    /// Opens the export at `target`: connected before `deadline` passes, with attempts
    /// waiting for their turn (see [`Tuning`]). Its size, block size and read-only flag are
    /// the device's from then on.
    pub fn open(
        name: &str,
        target: Target,
        tuning: Tuning,
        deadline: Instant,
    ) -> Result<Arc<NbdBlock>, Fail> {
        let dev = Arc::new(NbdBlock::new(name, target, tuning));
        dev.gate.acquire();
        {
            let _owner = Owner(&dev.gate);
            let mut st = dev.state.lock();
            dev.link_until(&mut st, deadline).map(|_| ())?;
        }
        Ok(dev)
    }

    /// Whether a connection is up (one that failed is given up before the next request).
    pub fn connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    pub fn stats(&self) -> StatValues {
        self.stats.read()
    }

    /// Ends the session now (`NBD_CMD_DISC`); the next I/O opens a new one.
    pub fn disconnect(&self) {
        self.gate.acquire();
        let _owner = Owner(&self.gate);
        let mut st = self.state.lock();
        self.release(&mut st, Instant::now() + DISC_TIMEOUT);
    }

    /// The block size and request length this export gives the device, and whether it is the
    /// export the device was opened for.
    fn fit(&self, e: &Export) -> Result<(usize, usize), Fail> {
        if e.flags & FLAG_HAS_FLAGS == 0 {
            return Err(Fail::Protocol("the server did not set NBD_FLAG_HAS_FLAGS"));
        }
        let min = e.min_block as usize;
        if !min.is_power_of_two() || min > MAX_BLOCK_SIZE {
            return Err(Fail::Protocol(
                "the minimum block size is not a power of two up to 4 KiB",
            ));
        }
        // Smaller than a sector is addressable, but nothing above the filesystem needs it.
        let bs = min.max(512);
        let cap = match e.max_payload {
            0 => self.tuning.chunk,
            m => self.tuning.chunk.min(m as usize),
        };
        let len = cap / bs * bs;
        if len == 0 {
            return Err(Fail::Protocol(
                "the maximum payload is below the minimum block size",
            ));
        }
        let was = self.block_size.load(Ordering::Relaxed);
        if was != 0 && (was != bs || self.blocks.load(Ordering::Relaxed) != e.size / bs as u64) {
            return Err(Fail::Protocol(
                "the export is not the one this device was opened for",
            ));
        }
        Ok((bs, len))
    }

    /// The connected link, making one if there is none. A failed attempt waits for its turn
    /// (the backoff) and every attempt is bounded by the time left; `Err` is what the last
    /// one failed with, once `deadline` has passed.
    fn link_until<'a>(&self, st: &'a mut State, deadline: Instant) -> Result<&'a Link, Fail> {
        while st.link.is_none() {
            if Instant::now() >= deadline {
                return Err(st.last.take().unwrap_or(Fail::Timeout));
            }
            if let Some(at) = st.retry_at.take() {
                // The backoff: one attempt when it is over (never past the deadline).
                sched::sleep_until(at.min(deadline));
                continue;
            }
            let until = deadline.min(Instant::now() + self.tuning.connect_timeout);
            let tried = Link::connect(self.target, until)
                .and_then(|(link, e)| self.fit(&e).map(|(bs, len)| (link, e, bs, len)));
            match tried {
                Ok((link, e, bs, len)) => {
                    let first = self.block_size.load(Ordering::Relaxed) == 0;
                    let how = if link.flush {
                        "NBD_CMD_FLUSH"
                    } else if link.fua_writes {
                        "FUA on every write"
                    } else {
                        "write-through"
                    };
                    self.block_size.store(bs, Ordering::Relaxed);
                    self.request_len.store(len, Ordering::Relaxed);
                    self.blocks.store(e.size / bs as u64, Ordering::Relaxed);
                    self.read_only
                        .store(e.flags & FLAG_READ_ONLY != 0, Ordering::Relaxed);
                    self.connected.store(true, Ordering::Release);
                    self.stats.connects.fetch_add(1, Ordering::Relaxed);
                    st.link = Some(link);
                    st.backoff = self.tuning.backoff_first;
                    st.retry_at = None;
                    st.last = None;
                    if first {
                        info!(
                            "{}: connected: {} MiB{} on {} ({}-byte blocks, up to {} per \
                             request, {}{})",
                            self.name,
                            e.size >> 20,
                            if self.read_only() { ", read-only" } else { "" },
                            self.target,
                            bs,
                            len,
                            how,
                            if e.flags & FLAG_CAN_MULTI_CONN != 0 {
                                ", multi-connection"
                            } else {
                                ""
                            }
                        );
                    } else {
                        info!("{}: reconnected to {}", self.name, self.target);
                    }
                }
                Err(e) => {
                    debug!("{}: {}: {e} (retrying)", self.name, self.target);
                    self.stats.failures.fetch_add(1, Ordering::Relaxed);
                    // An attempt the deadline cut short "timed out" without the server having
                    // had its say: that must not hide what an earlier one found.
                    let found =
                        |f: &Option<Fail>| f.as_ref().is_some_and(|f| !matches!(f, Fail::Timeout));
                    if !matches!(e, Fail::Timeout) || !found(&st.last) {
                        st.last = Some(e);
                    }
                    st.retry_at = Some(Instant::now() + st.backoff);
                    st.backoff = st.backoff.saturating_mul(2).min(self.tuning.backoff_max);
                }
            }
        }
        let Some(link) = st.link.as_ref() else {
            // Not reached: the loop only ends with a link in place.
            return Err(Fail::Timeout);
        };
        Ok(link)
    }

    /// Takes the connection and ends its session (nothing waits past `by`); whether there
    /// was one.
    fn release(&self, st: &mut State, by: Instant) -> bool {
        let Some(link) = st.link.take() else {
            return false;
        };
        link.disc(by);
        // Dropped here, without the state lock mattering: the stack closes it on its next step.
        drop(link);
        self.connected.store(false, Ordering::Release);
        st.retry_at = None;
        st.backoff = self.tuning.backoff_first;
        true
    }

    /// A request failed because its connection did: give the connection up, and the next
    /// attempt opens a new one. Nothing waits past the I/O call's own `deadline`.
    fn lose(&self, st: &mut State, why: &Fail, deadline: Instant) {
        if self.release(st, deadline.min(Instant::now() + DISC_TIMEOUT)) {
            self.stats.lost.fetch_add(1, Ordering::Relaxed);
            warn!("{}: connection lost ({why}); reconnecting", self.name);
        }
    }

    /// One request on a working connection, reconnecting as it takes. `Err`: the server
    /// answered with an error (not repeated), or no connection carried it within
    /// [`Tuning::recover_timeout`] of the call.
    fn io(&self, cmd: u16, offset: u64, data: &mut Data) -> Result<(), BlockError> {
        let budget = self.tuning.recover_timeout;
        let deadline = Instant::now() + budget;
        // The wait for the device itself is bounded too: a caller never queues behind a
        // stalled one for longer than its own recovery would take.
        if !self.gate.acquire_timeout(budget) {
            warn!("{}: busy for more than {:?}; I/O failed", self.name, budget);
            return Err(BlockError::Io);
        }
        let _owner = Owner(&self.gate);
        let mut st = self.state.lock();
        loop {
            // A new cookie for every send.
            st.handle = st.handle.wrapping_add(1);
            let handle = st.handle;
            let link = match self.link_until(&mut st, deadline) {
                Ok(link) => link,
                Err(e) => {
                    warn!(
                        "{}: no connection to {} within {:?} ({e}); I/O failed",
                        self.name, self.target, budget
                    );
                    return Err(BlockError::Io);
                }
            };
            // An export without `NBD_CMD_FLUSH` has nothing to be asked (module docs).
            if cmd == CMD_FLUSH && !link.flush {
                return Ok(());
            }
            let r = link.request(
                cmd,
                handle,
                offset,
                data,
                deadline,
                self.tuning.request_timeout,
            );
            match r {
                Ok(()) => {
                    self.stats.requests.fetch_add(1, Ordering::Relaxed);
                    return Ok(());
                }
                Err(Fail::Server { code, .. }) => {
                    self.stats.server_errors.fetch_add(1, Ordering::Relaxed);
                    // It says it is going away: end the session as the protocol wants.
                    if code == ESHUTDOWN {
                        self.lose(&mut st, &Fail::code(code), deadline);
                    }
                    return Err(BlockError::Io);
                }
                Err(e) => {
                    if matches!(e, Fail::Timeout) {
                        self.stats.timeouts.fetch_add(1, Ordering::Relaxed);
                    }
                    self.lose(&mut st, &e, deadline);
                }
            }
        }
    }

    /// A read or a write: in requests of whole blocks, as large as the server takes them.
    fn transfer(&self, cmd: u16, lba: u64, data: &mut Data) -> Result<(), BlockError> {
        // (`block_size` is the trait's: never 0, so a request always carries whole blocks.)
        let bs = self.block_size();
        let each = self.request_len.load(Ordering::Relaxed).max(bs);
        let mut done = 0;
        while done < data.len() {
            let k = each.min(data.len() - done);
            self.io(
                cmd,
                lba * bs as u64 + done as u64,
                &mut data.part(done..done + k),
            )?;
            done += k;
        }
        Ok(())
    }
}

impl BlockDevice for NbdBlock {
    fn name(&self) -> &str {
        &self.name
    }
    fn block_size(&self) -> usize {
        let bs = self.block_size.load(Ordering::Relaxed);
        if bs == 0 { 512 } else { bs }
    }
    fn num_blocks(&self) -> u64 {
        self.blocks.load(Ordering::Relaxed)
    }
    fn read_only(&self) -> bool {
        self.read_only.load(Ordering::Relaxed)
    }
    fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        block::check_range(self, lba, buf.len())?;
        self.transfer(
            CMD_READ,
            lba,
            &mut Data {
                write: &[],
                read: buf,
            },
        )
    }
    fn write_blocks(&self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        block::check_range(self, lba, buf.len())?;
        if self.read_only() {
            return Err(BlockError::ReadOnly);
        }
        self.transfer(
            CMD_WRITE,
            lba,
            &mut Data {
                write: buf,
                read: &mut [],
            },
        )
    }
    /// See "Flush" in the module docs. (`io` looks at the connection it has by then, so a
    /// flush after a reconnection follows the export as the server describes it now.)
    fn flush(&self) -> Result<(), BlockError> {
        self.io(CMD_FLUSH, 0, &mut Data::none())
    }
}

impl Drop for NbdBlock {
    fn drop(&mut self) {
        let mut st = self.state.lock();
        self.release(&mut st, Instant::now() + DISC_TIMEOUT);
    }
}

/// The device `nbd=<ip>:<port>[/<export>]` asks for, connected within [`BOOT_TIMEOUT`]
/// (or `nbdwait=`).
/// `None` — said in the log — for a bad argument or a server that does not answer.
pub fn create_from_bootargs(spec: &'static str) -> Option<Arc<dyn BlockDevice>> {
    let Some(target) = parse_target(spec) else {
        warn!("nbd: nbd={spec}: expected <ip>:<port>[/<export>], ignored");
        return None;
    };
    let timeout = boot_timeout();
    match NbdBlock::open("nbd0", target, Tuning::default(), Instant::now() + timeout) {
        Ok(dev) => Some(dev),
        Err(e) => {
            let hint = if matches!(e, Fail::Net(NErr::NetDown)) {
                "; the interface has no address (ip=ADDR/PREFIX,GATEWAY gives it one)"
            } else {
                ""
            };
            warn!(
                "nbd: nbd={spec}: no connection within {} s ({e}){hint}",
                timeout.as_secs()
            );
            None
        }
    }
}
