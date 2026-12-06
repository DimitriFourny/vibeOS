//! Self-tests of the NBD client: a small NBD server inside the kernel — loopback, fixed
//! newstyle, simple replies, with a fault on demand — faces `NbdBlock` as a real one would.

use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use core::time::Duration;

use vibe_abi::{fs as vfs, signals};
use vibe_net::{Ipv4Addr, Kind, SocketAddr};

use super::{
    BlockDevice, BlockError, C_FIXED_NEWSTYLE, CMD_DISC, CMD_FLAG_FUA, CMD_FLUSH, CMD_READ,
    CMD_WRITE, FIXED_NEWSTYLE, FLAG_CAN_MULTI_CONN, FLAG_HAS_FLAGS, FLAG_READ_ONLY,
    FLAG_SEND_FLUSH, FLAG_SEND_FUA, Fail, INFO_BLOCK_SIZE, INFO_EXPORT, INIT_MAGIC, NbdBlock,
    OPT_GO, OPTION_MAGIC, OPTION_REPLY_LEN, OPTION_REPLY_MAGIC, REP_ACK, REP_INFO, REQUEST_LEN,
    REQUEST_MAGIC, SIMPLE_REPLY_MAGIC, Target, Tuning, be16, be32, be64, parse_target, recv_exact,
    send_all, skip, wait,
};
use crate::fs::FileSystem;
use crate::fs::disk::DiskFs;
use crate::net::{self, Socket};
use crate::sched::{self, JoinHandle};
use crate::sync::{Event, SpinLock};
use crate::test::settled_free_bytes;
use crate::time::Instant;
use crate::{kprint, ktest};

const EXPORT: &str = "disk.img";
/// `NBD_REP_ERR_UNKNOWN`: there is no such export.
const ERR_UNKNOWN: u32 = 1 << 31 | 6;
/// errno values, as the protocol carries them.
const EIO: u32 = 5;
const EINVAL: u32 = 22;
const ENOSPC: u32 = 28;

/// One loopback port per server: a connection the server closed first keeps its port in
/// TIME-WAIT for a while.
const PORT_ROUNDTRIP: u16 = 4247;
const PORT_DROP: u16 = 4248;
const PORT_TIMEOUT: u16 = 4249;
const PORT_OUTAGE: u16 = 4250;
const PORT_FS: u16 = 4251;
const PORT_READ_ONLY: u16 = 4252;
const PORT_4K: u16 = 4253;
const PORT_16K: u16 = 4254;
const PORT_FUA: u16 = 4255;
const PORT_WRITE_THROUGH: u16 = 4256;

/// Short limits, so the tests that wait for one to pass do not wait long.
fn tuning() -> Tuning {
    Tuning {
        connect_timeout: Duration::from_secs(2),
        request_timeout: Duration::from_millis(600),
        recover_timeout: Duration::from_secs(2),
        backoff_first: Duration::from_millis(50),
        backoff_max: Duration::from_millis(200),
        chunk: 8 * 1024,
    }
}

/// Opens the test server's export.
fn open(srv: &Server) -> Arc<NbdBlock> {
    NbdBlock::open(
        "nbdtest",
        srv.target(EXPORT),
        tuning(),
        Instant::now() + Duration::from_secs(5),
    )
    .expect("connect to the test server")
}

/// Sleeps in small steps until `cond` holds; panics naming `what` if it never does.
fn soon(what: &str, secs: u64, mut cond: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    while !cond() {
        assert!(Instant::now() < end, "{what}: not within {secs} s");
        sched::sleep(Duration::from_millis(5));
    }
}

/// A pattern of `n` bytes that says where each byte sits (and which `salt` made it).
fn pattern(n: usize, salt: u8) -> Vec<u8> {
    (0..n).map(|i| ((i * 7 + (i >> 9)) as u8) ^ salt).collect()
}

fn requests(srv: &Server) -> u64 {
    srv.ctl.replies.load(Ordering::Relaxed) as u64
}

// ------------------------------------------------------------------------------------------
// The server
// ------------------------------------------------------------------------------------------

/// What a test server advertises.
#[derive(Clone, Copy)]
struct Offer {
    /// The only export it serves.
    export: &'static str,
    /// Transmission flags, besides `NBD_FLAG_HAS_FLAGS`.
    flags: u16,
    min_block: u32,
    max_payload: u32,
}

impl Default for Offer {
    fn default() -> Self {
        Offer {
            export: EXPORT,
            flags: FLAG_SEND_FLUSH | FLAG_SEND_FUA | FLAG_CAN_MULTI_CONN,
            min_block: 1,
            // The protocol's "no fixed limit on request payloads".
            max_payload: u32::MAX,
        }
    }
}

/// A fault armed for the next request of a connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    /// Close the connection without answering.
    Drop,
    /// The same, after a write's data arrived and was left unread: that close is a reset.
    Reset,
    /// Read it and answer nothing until the test says so; then drop the connection.
    Stall,
    /// Answer with this error code.
    Error(u32),
}

/// What the tests share with the server thread.
struct Ctl {
    fault: SpinLock<Option<Fault>>,
    /// Ends a stall.
    go: Event,
    /// No listener and no session: the server "went away".
    gone: AtomicBool,
    stop: AtomicBool,
    /// The export name the client asked for, and whether it asked for the size constraints.
    asked: SpinLock<(String, bool)>,
    flushes: AtomicUsize,
    fua_writes: AtomicUsize,
    discs: AtomicUsize,
    sessions: AtomicUsize,
    /// Replies sent, successful ones and errors alike.
    replies: AtomicUsize,
}

/// The server: a kernel thread serving a zeroed image on loopback.
struct Server {
    port: u16,
    ctl: Arc<Ctl>,
    thread: Option<JoinHandle>,
}

impl Server {
    fn start(port: u16, bytes: usize, offer: Offer) -> Server {
        let ctl = Arc::new(Ctl {
            fault: SpinLock::new(None),
            go: Event::new(),
            gone: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            asked: SpinLock::new((String::new(), false)),
            flushes: AtomicUsize::new(0),
            fua_writes: AtomicUsize::new(0),
            discs: AtomicUsize::new(0),
            sessions: AtomicUsize::new(0),
            replies: AtomicUsize::new(0),
        });
        // Listening before the thread starts: a client's first connection is never refused
        // because the server is not ready yet.
        let l = listener(port).expect("listen");
        let c = ctl.clone();
        let thread = sched::spawn("nbd-test-server", move || {
            serve(c, vec![0u8; bytes], l, port, offer)
        })
        .expect("spawn the test server");
        Server {
            port,
            ctl,
            thread: Some(thread),
        }
    }

    fn target(&self, export: &'static str) -> Target {
        Target {
            addr: SocketAddr::v4(Ipv4Addr::LOCALHOST, self.port),
            export,
        }
    }

    fn arm(&self, fault: Fault) {
        *self.ctl.fault.lock() = Some(fault);
    }

    fn flushes(&self) -> u64 {
        self.ctl.flushes.load(Ordering::Relaxed) as u64
    }

    fn fua_writes(&self) -> u64 {
        self.ctl.fua_writes.load(Ordering::Relaxed) as u64
    }

    fn discs(&self) -> u64 {
        self.ctl.discs.load(Ordering::Relaxed) as u64
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.ctl.stop.store(true, Ordering::Release);
        self.ctl.go.set();
        if let Some(t) = self.thread.take() {
            t.join();
        }
    }
}

/// How often the server looks at `stop` and `gone` while waiting for a connection.
const ACCEPT_POLL: Duration = Duration::from_millis(100);
/// How long one step of a session may wait for the client; then the connection is dropped.
const STEP: Duration = Duration::from_secs(10);

/// Serves until told to stop. While "gone" it has no listener (the port refuses
/// connections); when it is back, it listens again.
fn serve(ctl: Arc<Ctl>, mut image: Vec<u8>, l: Arc<Socket>, port: u16, offer: Offer) {
    let mut listening = Some(l);
    loop {
        let Some(l) = listening.take() else { return };
        while !ctl.stop.load(Ordering::Acquire) && !ctl.gone.load(Ordering::Acquire) {
            if let Err(Fail::Timeout) = wait(&l, signals::READABLE, Instant::now() + ACCEPT_POLL) {
                continue;
            }
            let Some(s) = accept(&l) else { break };
            ctl.sessions.fetch_add(1, Ordering::Relaxed);
            session(&s, &mut image, offer, &ctl);
        }
        // No listener until the outage ends.
        drop(l);
        while ctl.gone.load(Ordering::Acquire) && !ctl.stop.load(Ordering::Acquire) {
            sched::sleep(Duration::from_millis(20));
        }
        if ctl.stop.load(Ordering::Acquire) {
            return;
        }
        // (None: the port is taken; the test that wanted this server fails on its own.)
        listening = listener(port);
    }
}

fn listener(port: u16) -> Option<Arc<Socket>> {
    net::with(|st, _| {
        let id = st.socket(Kind::Tcp)?;
        let l = Socket::new(id, Kind::Tcp, st.readiness(id));
        st.bind(id, SocketAddr::v4(Ipv4Addr::LOCALHOST, port))?;
        st.listen(id, 8)?;
        Ok::<_, vibe_net::Error>(l)
    })?
    .ok()
}

fn accept(l: &Socket) -> Option<Arc<Socket>> {
    net::with(|st, _| {
        let (id, _) = st.accept(l.id()).ok()?;
        Some(Socket::new(id, Kind::Tcp, st.readiness(id)))
    })?
}

/// The server side of one connection, from the greeting to its end.
fn session(sock: &Socket, image: &mut [u8], offer: Offer, ctl: &Ctl) {
    if negotiate(sock, image.len(), offer, ctl).is_err() {
        return; // dropped: the stack closes it on its next step
    }
    let mut h = [0u8; REQUEST_LEN];
    loop {
        if ctl.gone.load(Ordering::Acquire) {
            return;
        }
        if recv_exact(sock, &mut h, Instant::now() + STEP).is_err() {
            return;
        }
        if h[..4] != REQUEST_MAGIC.to_be_bytes() {
            return;
        }
        let cmd = be16(&h[6..8]);
        let flags = be16(&h[4..6]);
        let (handle, offset, len) = (be64(&h[8..16]), be64(&h[16..24]), be32(&h[24..]) as usize);
        let fault = ctl.fault.lock().take();
        let until = Instant::now() + STEP;
        // What the protocol lets a client ask for, given what this server advertised.
        let min = offer.min_block as u64;
        let in_range = len > 0
            && len <= offer.max_payload as usize
            && offset.is_multiple_of(min)
            && (len as u64).is_multiple_of(min)
            && offset
                .checked_add(len as u64)
                .is_some_and(|e| e <= image.len() as u64);
        match cmd {
            CMD_DISC => {
                ctl.discs.fetch_add(1, Ordering::Relaxed);
                return;
            }
            CMD_WRITE => {
                if flags & CMD_FLAG_FUA != 0 {
                    ctl.fua_writes.fetch_add(1, Ordering::Relaxed);
                }
                if fault == Some(Fault::Reset) {
                    // Its data has arrived by now and stays unread.
                    sched::sleep(Duration::from_millis(100));
                    return;
                }
                if !in_range {
                    // Beyond the export: the data is still owed, the answer is "no space".
                    if skip(sock, len, until).is_err()
                        || reply(ctl, sock, handle, ENOSPC, &[], until).is_err()
                    {
                        return;
                    }
                    continue;
                }
                let at = offset as usize;
                if recv_exact(sock, &mut image[at..at + len], until).is_err() {
                    return;
                }
            }
            CMD_READ | CMD_FLUSH => {}
            _ => {
                if reply(ctl, sock, handle, EINVAL, &[], until).is_err() {
                    return;
                }
                continue;
            }
        }
        // The armed fault, now that the request is whole.
        match fault {
            None => {}
            Some(Fault::Error(code)) => {
                if reply(ctl, sock, handle, code, &[], until).is_err() {
                    return;
                }
                continue;
            }
            Some(Fault::Stall) => {
                ctl.go.wait();
                return;
            }
            Some(Fault::Drop | Fault::Reset) => return,
        }
        let sent = match cmd {
            CMD_WRITE => reply(ctl, sock, handle, 0, &[], until),
            CMD_FLUSH => {
                ctl.flushes.fetch_add(1, Ordering::Relaxed);
                reply(ctl, sock, handle, 0, &[], until)
            }
            // A read outside the export or its constraints is refused; nothing follows.
            _ if !in_range => reply(ctl, sock, handle, EINVAL, &[], until),
            _ => reply(
                ctl,
                sock,
                handle,
                0,
                &image[offset as usize..offset as usize + len],
                until,
            ),
        };
        if sent.is_err() {
            return;
        }
    }
}

/// A simple reply; a successful one carries `data` (a read's).
fn reply(
    ctl: &Ctl,
    sock: &Socket,
    handle: u64,
    error: u32,
    data: &[u8],
    until: Instant,
) -> Result<(), Fail> {
    // Counted before anything is queued: a client that saw this reply can never
    // run ahead of the counter.
    ctl.replies.fetch_add(1, Ordering::Relaxed);
    let mut r = [0u8; 16];
    r[..4].copy_from_slice(&SIMPLE_REPLY_MAGIC.to_be_bytes());
    r[4..8].copy_from_slice(&error.to_be_bytes());
    r[8..].copy_from_slice(&handle.to_be_bytes());
    send_all(sock, &r, until)?;
    send_all(sock, data, until)
}

fn option_reply(sock: &Socket, kind: u32, data: &[u8], until: Instant) -> Result<(), Fail> {
    let mut h = [0u8; OPTION_REPLY_LEN];
    h[..8].copy_from_slice(&OPTION_REPLY_MAGIC.to_be_bytes());
    h[8..12].copy_from_slice(&OPT_GO.to_be_bytes());
    h[12..16].copy_from_slice(&kind.to_be_bytes());
    h[16..].copy_from_slice(&(data.len() as u32).to_be_bytes());
    send_all(sock, &h, until)?;
    send_all(sock, data, until)
}

/// The server side of the negotiation: the greeting, the client's flags, `NBD_OPT_GO`.
fn negotiate(sock: &Socket, size: usize, offer: Offer, ctl: &Ctl) -> Result<(), Fail> {
    let until = Instant::now() + STEP;
    let mut hello = [0u8; 18];
    hello[..8].copy_from_slice(&INIT_MAGIC.to_be_bytes());
    hello[8..16].copy_from_slice(&OPTION_MAGIC.to_be_bytes());
    hello[16..].copy_from_slice(&FIXED_NEWSTYLE.to_be_bytes());
    send_all(sock, &hello, until)?;

    let mut cf = [0u8; 4];
    recv_exact(sock, &mut cf, until)?;
    if be32(&cf) != C_FIXED_NEWSTYLE {
        return Err(Fail::Protocol(
            "the client's flags are not exactly fixed newstyle",
        ));
    }

    // The one option that must come: `NBD_OPT_GO`. (An option's header is magic, option and
    // length: 16 bytes; the reply's has the reply type in between.)
    let mut h = [0u8; 16];
    recv_exact(sock, &mut h, until)?;
    let len = be32(&h[12..]) as usize;
    if be64(&h[..8]) != OPTION_MAGIC || be32(&h[8..12]) != OPT_GO || !(6..=1024).contains(&len) {
        return Err(Fail::Protocol("expected one NBD_OPT_GO"));
    }
    let mut d = [0u8; 1024];
    recv_exact(sock, &mut d[..len], until)?;
    let name_len = be32(&d) as usize;
    if name_len + 6 > len {
        return Err(Fail::Protocol("the name is longer than the option"));
    }
    let name = &d[4..4 + name_len];
    let nreqs = be16(&d[4 + name_len..]) as usize;
    let mut reqs = &d[6 + name_len..len];
    if reqs.len() != 2 * nreqs {
        return Err(Fail::Protocol(
            "the list of information requests is not as long as said",
        ));
    }
    let mut wants_sizes = false;
    for _ in 0..nreqs {
        wants_sizes |= be16(reqs) == INFO_BLOCK_SIZE;
        reqs = &reqs[2..];
    }
    *ctl.asked.lock() = (String::from_utf8_lossy(name).into_owned(), wants_sizes);

    if name != offer.export.as_bytes() {
        option_reply(sock, ERR_UNKNOWN, b"no such export", until)?;
        return Err(Fail::code(ERR_UNKNOWN));
    }
    let mut info = [0u8; 12];
    info[..2].copy_from_slice(&INFO_EXPORT.to_be_bytes());
    info[2..10].copy_from_slice(&(size as u64).to_be_bytes());
    info[10..].copy_from_slice(&(offer.flags | FLAG_HAS_FLAGS).to_be_bytes());
    option_reply(sock, REP_INFO, &info, until)?;
    let mut sizes = [0u8; 14];
    sizes[..2].copy_from_slice(&INFO_BLOCK_SIZE.to_be_bytes());
    sizes[2..6].copy_from_slice(&offer.min_block.to_be_bytes());
    sizes[6..10].copy_from_slice(&offer.min_block.max(4096).to_be_bytes());
    sizes[10..].copy_from_slice(&offer.max_payload.to_be_bytes());
    option_reply(sock, REP_INFO, &sizes, until)?;
    option_reply(sock, REP_ACK, &[], until)
}

// ------------------------------------------------------------------------------------------
// Tests
// ------------------------------------------------------------------------------------------

ktest!(
    fn nbd_target_argument() {
        let t = parse_target("10.0.2.2:10809").unwrap();
        assert_eq!(
            (t.addr, t.export),
            (SocketAddr::v4(Ipv4Addr([10, 0, 2, 2]), 10809), "")
        );
        assert_eq!(t.to_string(), "10.0.2.2:10809");
        let t = parse_target("127.0.0.1:9/disk.img").unwrap();
        assert_eq!((t.addr.port, t.export), (9, "disk.img"));
        assert_eq!(t.to_string(), "127.0.0.1:9/disk.img");
        // An empty name is the server's default export.
        assert_eq!(parse_target("1.2.3.4:1/").unwrap().export, "");
        for bad in [
            "",
            "10.0.2.2",
            "10.0.2.2:",
            "10.0.2.2:0",
            "10.0.2.2:70000",
            "10.0.2.2:x",
            "10.0.2:1",
            "300.1.1.1:2",
            "host:2",
            "[::1]:2",
            "10.0.2.2:-1",
            "10.0.2.2:+1",
            "10.0.2.2:1.5",
            "::1:2",
        ] {
            assert!(parse_target(bad).is_none(), "{bad:?}");
        }
    }
);

ktest!(
    fn nbd_read_write_flush_roundtrip() {
        let base = settled_free_bytes();
        let sockets = open_count();
        let srv = Server::start(PORT_ROUNDTRIP, 8 << 20, Offer::default());
        // An export that is not there is refused, and the refusal says which. (First: the
        // test server keeps one session at a time. Each attempt is refused, and the device
        // keeps trying until its deadline: what it reports is still the server's answer.)
        let miss = NbdBlock::open(
            "nbdmiss",
            srv.target("no-such-export"),
            tuning(),
            Instant::now() + Duration::from_secs(2),
        );
        match miss {
            Err(e @ Fail::Server { code, .. }) => {
                assert_eq!(code, ERR_UNKNOWN, "{e}");
                // What the server sent along came through.
                assert!(e.to_string().ends_with("(no such export)"), "{e}");
            }
            Err(e) => panic!("refused another way: {e}"),
            Ok(_) => panic!("a missing export was accepted"),
        }

        let dev = open(&srv);
        // Negotiated as the protocol says: the export by name, its size constraints asked for.
        assert!(dev.connected() && !dev.read_only());
        assert_eq!((dev.block_size(), dev.num_blocks()), (512, (8 << 20) / 512));
        assert_eq!(*srv.ctl.asked.lock(), (String::from(EXPORT), true));
        // (The refused export above was asked for once per attempt, with backoff.)
        assert!(srv.ctl.sessions.load(Ordering::Relaxed) >= 2);
        // Out of range and unaligned requests never leave the device.
        let mut edge = [0u8; 512];
        assert_eq!(
            dev.read_blocks(dev.num_blocks(), &mut edge),
            Err(BlockError::OutOfRange)
        );
        assert_eq!(
            dev.read_blocks(1, &mut edge[..100]),
            Err(BlockError::Unaligned)
        );

        // 40 KiB written and read back: five requests each (the test's chunk is 8 KiB), then
        // one block that was never written, still zero.
        let pat = pattern(40 << 10, 0);
        dev.write_blocks(2000, &pat).unwrap();
        let mut back = vec![0u8; pat.len()];
        dev.read_blocks(2000, &mut back).unwrap();
        assert_eq!(back, pat);
        dev.read_blocks(1999, &mut edge).unwrap();
        assert!(edge.iter().all(|&b| b == 0));
        let s = dev.stats();
        assert_eq!(
            (s.requests, s.connects, s.lost, s.timeouts, s.server_errors),
            (11, 1, 0, 0, 0)
        );
        assert_eq!(requests(&srv), 11);

        // A flush is one command, answered.
        dev.flush().unwrap();
        assert_eq!((srv.flushes(), dev.stats().requests), (1, 12));

        // An error reply fails that request and only that: the connection stays.
        srv.arm(Fault::Error(EIO));
        assert_eq!(dev.read_blocks(2000, &mut edge), Err(BlockError::Io));
        assert_eq!(dev.stats().server_errors, 1);
        assert!(dev.connected());
        assert_eq!(dev.stats().connects, 1);
        dev.read_blocks(2000, &mut edge).unwrap();
        assert_eq!(edge[..], pat[..512]);
        let s = dev.stats();
        assert_eq!(requests(&srv), s.requests + s.server_errors);

        // The device ends its session as the protocol wants...
        dev.disconnect();
        assert!(!dev.connected());
        soon("NBD_CMD_DISC", 2, || srv.discs() == 1);
        // ...and the next I/O opens a new one.
        dev.read_blocks(2000, &mut edge).unwrap();
        assert_eq!(dev.stats().connects, 2);
        // Dropping it ends that one too.
        drop(dev);
        soon("session ended by DISC", 2, || srv.discs() == 2);
        drop((srv, pat, back));
        // Everything is given back: no socket buffer held, and no socket left (those the
        // client closed first stay in TIME-WAIT for 2 s before they go), memory back.
        soon("socket buffers released", 2, || buffer_bytes() == 0);
        soon("sockets closed", 5, || open_count() <= sockets);
        crate::test::expect_free_back(base, 64 << 10, "nbd round trip");
    }
);

/// Sockets the stack still holds, those in TIME-WAIT included.
fn open_count() -> usize {
    net::with(|st, _| st.socket_count()).unwrap()
}

/// Bytes of socket buffers charged.
fn buffer_bytes() -> usize {
    net::with(|st, _| st.buffer_bytes()).unwrap()
}

ktest!(
    fn nbd_survives_a_dropped_connection() {
        let srv = Server::start(PORT_DROP, 4 << 20, Offer::default());
        let dev = open(&srv);
        let first = pattern(4096, 1);
        let second = pattern(12 * 1024, 2);
        let third = pattern(12 * 1024, 0x11);
        dev.write_blocks(100, &first).unwrap();
        dev.flush().unwrap();

        // The server closes the connection without answering: the write is carried by a
        // new one.
        srv.arm(Fault::Drop);
        dev.write_blocks(5000, &second).unwrap();
        let s = dev.stats();
        assert_eq!((s.lost, s.connects, s.failures, s.timeouts), (1, 2, 0, 0));
        // A reset in the middle of a write (its data left unread).
        srv.arm(Fault::Reset);
        dev.write_blocks(6000, &third).unwrap();
        assert_eq!(dev.stats().lost, 2);
        assert_eq!(dev.stats().connects, 3);
        assert_eq!(dev.stats().timeouts, 0);
        // Everything written is intact, before and after the drops.
        for (lba, data) in [(100, &first), (5000, &second), (6000, &third)] {
            let mut got = vec![0u8; data.len()];
            dev.read_blocks(lba, &mut got).unwrap();
            assert_eq!(&got, data, "block {lba}");
        }
        // A flush that lands on a lost connection is repeated on the new one.
        srv.arm(Fault::Drop);
        dev.flush().unwrap();
        assert_eq!(srv.flushes(), 2);
        assert_eq!(dev.stats().lost, 3);
        assert!(dev.connected());
        drop(dev);
    }
);

ktest!(
    fn nbd_request_times_out_and_recovers() {
        let srv = Server::start(PORT_TIMEOUT, 4 << 20, Offer::default());
        let dev = open(&srv);
        let data = pattern(8192, 3);
        dev.write_blocks(10, &data).unwrap();

        // The server reads the request and answers nothing. The call gives up on that
        // connection when the request times out, and altogether when the recovery time is
        // over: it fails, it does not hang (the stalled server takes no new one either).
        srv.arm(Fault::Stall);
        let t0 = Instant::now();
        assert_eq!(
            dev.read_blocks(10, &mut vec![0u8; 512]),
            Err(BlockError::Io)
        );
        let took = t0.elapsed();
        assert!(
            took >= tuning().recover_timeout,
            "failed after {took:?}, before the recovery time was over"
        );
        assert!(
            took < tuning().recover_timeout + Duration::from_secs(10),
            "failed after {took:?}"
        );
        kprint!("  (gave up after {} ms)\n", took.as_millis());
        assert!(!dev.connected());
        let s = dev.stats();
        assert_eq!((s.timeouts, s.lost, s.requests), (1, 1, 1));
        assert!(s.failures >= 1, "no second connection was tried: {s:?}");

        // The stall ends; the next I/O is carried by a new connection.
        srv.ctl.go.set();
        let mut got = vec![0u8; data.len()];
        dev.read_blocks(10, &mut got).unwrap();
        assert_eq!(got, data);
        assert!(dev.connected());
        assert_eq!(dev.stats().connects, 2);
        assert_eq!(dev.stats().timeouts, 1);
        drop(dev);
    }
);

ktest!(
    fn nbd_unreachable_server_fails_in_time() {
        let srv = Server::start(PORT_OUTAGE, 4 << 20, Offer::default());
        let dev = open(&srv);
        // (The client closes first: the port is free of TIME-WAITs for the server's return.)
        dev.disconnect();
        srv.ctl.gone.store(true, Ordering::Release);
        sched::sleep(Duration::from_millis(300));

        // Nothing answers: the call fails once the recovery time is over, having retried.
        let t0 = Instant::now();
        assert_eq!(dev.read_blocks(7, &mut vec![0u8; 512]), Err(BlockError::Io));
        let took = t0.elapsed();
        assert!(
            took >= tuning().recover_timeout,
            "failed after {took:?}, before the recovery time was over"
        );
        assert!(
            took < tuning().recover_timeout + Duration::from_secs(10),
            "failed after {took:?}"
        );
        kprint!("  (gave up after {} ms)\n", took.as_millis());
        let s = dev.stats();
        assert!(s.failures >= 3, "it did not keep trying: {s:?}");
        assert_eq!((s.lost, s.requests), (0, 0));
        assert!(!dev.connected());

        // The server is back: the next call gets through (its attempts wait for their turn
        // until the port answers).
        srv.ctl.gone.store(false, Ordering::Release);
        let data = pattern(4096, 4);
        dev.write_blocks(7, &data).unwrap();
        let mut got = vec![0u8; data.len()];
        dev.read_blocks(7, &mut got).unwrap();
        assert_eq!(got, data);
        assert!(dev.connected());
        assert_eq!(dev.stats().connects, 2);
        drop(dev);
    }
);

ktest!(
    fn nbd_concurrent_callers_and_vibe_fs_volume() {
        let srv = Server::start(PORT_FS, 16 << 20, Offer::default());
        let raw = open(&srv);
        let dev: Arc<dyn BlockDevice> = raw.clone();
        // Four callers at once on one device: each its own region, each its own pattern.
        let workers: Vec<_> = (0..4u8)
            .map(|t| {
                let dev = dev.clone();
                sched::spawn("nbd-io", move || {
                    let lba = 1000 + t as u64 * 2000;
                    // Whole blocks, and more than twelve requests' worth.
                    let data = pattern(100_352, t);
                    for _ in 0..3 {
                        dev.write_blocks(lba, &data).unwrap();
                        let mut back = vec![0u8; data.len()];
                        dev.read_blocks(lba, &mut back).unwrap();
                        assert_eq!(back, data);
                    }
                    dev.flush().unwrap();
                })
                .expect("spawn")
            })
            .collect();
        for w in workers {
            assert_eq!(w.join(), 0);
        }
        // Each: 3 x (13 requests writing 100,352 bytes, 13 reading them) and a flush.
        let served = raw.stats().requests;
        assert!(served >= 4 * (3 * 2 * 13 + 1), "{served} requests");
        assert_eq!((raw.stats().lost, raw.stats().timeouts), (0, 0));

        // A vibe-fs volume on it: formatted over the network, used, synced, consistent.
        DiskFs::format(&dev).expect("format over NBD");
        let fs = DiskFs::mount(dev.clone(), false, false).expect("mount over NBD");
        let root = fs.root();
        let dir = fs.create(&*root, "nbd", vfs::KIND_DIR, true).unwrap();
        let f = fs.create(&*dir, "file.bin", vfs::KIND_FILE, true).unwrap();
        let data = pattern(300 << 10, 5);
        for (k, piece) in data.chunks(64 << 10).enumerate() {
            assert_eq!(f.write_at((k * (64 << 10)) as u64, piece), Ok(piece.len()));
        }
        // The connection is lost under it; the commit goes through on a new one.
        srv.arm(Fault::Drop);
        fs.sync().unwrap();
        assert_eq!(raw.stats().lost, 1);
        assert!(!fs.read_only() && !fs.has_errors());
        let mut got = Vec::new();
        let mut piece = vec![0u8; 64 << 10];
        while got.len() < data.len() {
            let n = f.read_at(got.len() as u64, &mut piece).unwrap();
            assert!(n > 0);
            got.extend_from_slice(&piece[..n]);
        }
        assert_eq!(got, data);
        fs.sync().unwrap();
        assert!(!fs.dirty());
        assert!(fs.fsck_clean().unwrap());
        assert!(raw.stats().requests > served);
        drop((f, dir, root, fs, dev, raw));
    }
);

ktest!(
    fn nbd_read_only_block_sizes_and_flush_kinds() {
        // A read-only export.
        let srv = Server::start(
            PORT_READ_ONLY,
            1 << 20,
            Offer {
                flags: FLAG_READ_ONLY,
                ..Offer::default()
            },
        );
        let dev = open(&srv);
        assert!(dev.read_only());
        assert_eq!(dev.write_blocks(0, &[0u8; 512]), Err(BlockError::ReadOnly));
        dev.read_blocks(0, &mut vec![0u8; 512]).unwrap();
        assert_eq!((dev.stats().requests, requests(&srv)), (1, 1));
        drop((dev, srv));

        // A 4 KiB minimum block: the device has 4 KiB blocks, and requests no larger than the
        // server's maximum payload.
        let srv = Server::start(
            PORT_4K,
            4 << 20,
            Offer {
                min_block: 4096,
                max_payload: 4096,
                ..Offer::default()
            },
        );
        let dev = open(&srv);
        assert_eq!((dev.block_size(), dev.num_blocks()), (4096, 1024));
        assert_eq!(
            dev.read_blocks(0, &mut [0u8; 512]),
            Err(BlockError::Unaligned)
        );
        assert_eq!(
            dev.read_blocks(1024, &mut [0u8; 4096]),
            Err(BlockError::OutOfRange)
        );
        let data = pattern(8192, 6);
        dev.write_blocks(0, &data).unwrap();
        assert_eq!(dev.stats().requests, 2);
        let mut got = vec![0u8; data.len()];
        dev.read_blocks(0, &mut got).unwrap();
        assert_eq!(got, data);
        drop((dev, srv));

        // A minimum block above the filesystem's own: refused, and said why.
        let srv = Server::start(
            PORT_16K,
            8 << 20,
            Offer {
                min_block: 16384,
                ..Offer::default()
            },
        );
        let r = NbdBlock::open(
            "nbd16k",
            srv.target(EXPORT),
            tuning(),
            Instant::now() + Duration::from_millis(500),
        );
        match r {
            Err(e @ Fail::Protocol(_)) => kprint!("  (16 KiB minimum block: {e})\n"),
            Err(e) => panic!("refused another way: {e}"),
            Ok(_) => panic!("a 16 KiB minimum block was accepted"),
        }
        drop(srv);

        // FUA and no FLUSH: every write carries the flag, so a flush has nothing to ask.
        let srv = Server::start(
            PORT_FUA,
            1 << 20,
            Offer {
                flags: FLAG_SEND_FUA,
                ..Offer::default()
            },
        );
        let dev = open(&srv);
        dev.write_blocks(3, &pattern(4096, 7)).unwrap();
        dev.flush().unwrap();
        assert_eq!(
            (srv.fua_writes(), srv.flushes(), dev.stats().requests),
            (1, 0, 1)
        );
        drop((dev, srv));

        // Neither: write-through, a flush is nothing.
        let srv = Server::start(
            PORT_WRITE_THROUGH,
            1 << 20,
            Offer {
                flags: 0,
                ..Offer::default()
            },
        );
        let dev = open(&srv);
        dev.write_blocks(3, &pattern(512, 8)).unwrap();
        dev.flush().unwrap();
        assert_eq!(
            (srv.fua_writes(), srv.flushes(), dev.stats().requests),
            (0, 0, 1)
        );
    }
);
