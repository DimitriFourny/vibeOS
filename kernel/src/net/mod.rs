//! Network subsystem: kernel glue around the pure `vibe-net` stack.
//!
//! * One [`Stack`] (the NIC, if any, plus loopback) behind a sleeping mutex. Socket syscalls
//!   lock it, do their step, then let the stack transmit what became sendable and publish
//!   readiness changes as object signals — all before unlocking ([`with`]). User memory is
//!   never touched with the lock held: data is copied to/from kernel buffers outside it.
//! * The `net` kernel thread does everything time- or device-driven: it drains received
//!   frames when the NIC interrupt kicks it, runs the stack's timers when its one-shot
//!   deadline passes (a `WaitQueue` wait with that deadline: an idle stack has no deadline,
//!   so an idle system takes no wakeups), and finishes closes of dropped sockets when no
//!   other step did it first (a drop may happen with the stack lock held, so it only queues
//!   the close; the next step, whoever runs it, applies it).
//! * [`socket::Socket`] is the kernel object (`obj::SOCKET`): a stack socket id plus a
//!   `SignalState` (`READABLE` / `WRITABLE` / `PEER_CLOSED`), so sockets work with
//!   `OBJECT_WAIT_MANY` like everything else. Blocking calls wait on those signals.
//!
//! * [`watch::NetWatch`] objects (`obj::NET_WATCH`) are told when the interface's link or
//!   configuration changes: after every step ([`Net::after`], whoever ran it) the visible
//!   [`Shape`] is compared with the last one; a difference bumps the generation and asserts
//!   each live watch's `SIGNALED`. Counters are not part of it, so traffic wakes nobody.
//!
//! Lock order: stack mutex → socket registry / watch list spinlocks → signal-state
//! spinlocks. Device access (receive, transmit) happens only with the stack mutex held; the
//! NIC interrupt handler touches neither, it only kicks the thread.
//!
//! Configuration: `net=off` on the kernel command line leaves the NIC alone (loopback
//! still works); `ip=ADDR/PREFIX,GATEWAY[,DNS]` configures statically; otherwise DHCP runs
//! in the background (boot does not wait for it).

pub mod socket;
#[cfg(feature = "selftest")]
mod tests;
pub mod watch;

use alloc::collections::BTreeMap;
use alloc::sync::Weak;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use vibe_net::{Config, Ipv4Addr, Link, Readiness, SocketId, Stack};

use crate::drivers::net::NetDevice;
use crate::sync::{Mutex, Once, SpinLock, WaitQueue};
use crate::time::{self, Instant};
use crate::{bootargs, info, sched, warn};

/// The stack's randomness: the ISN/port SipHash key and the seed of the generator for values
/// sent in the clear, two separate CSPRNG draws (see `vibe_net::rng` for why they must stay
/// unrelated). Without an entropy source the network still runs, on clock-derived values that
/// an observer can guess: say so once.
/// Filled in place: no copy of the key is left in a returned value.
fn stack_seed(seed: &mut vibe_net::rng::Seed) {
    let ok = crate::random::fill(&mut seed.isn_key).is_ok()
        && crate::random::fill(&mut seed.stream).is_ok();
    if !ok {
        warn!("net: no entropy source: TCP sequence numbers, ports and DHCP ids are predictable");
        let t = time::ticks();
        seed.isn_key[..8].copy_from_slice(&t.to_le_bytes());
        seed.stream[..8].copy_from_slice(&t.rotate_left(29).to_le_bytes());
        seed.stream[8] = 1;
    }
}

pub use socket::Socket;
pub use watch::NetWatch;

/// What a net watch reports changes of: everything `NET_INFO` shows except counters and
/// DHCP timers.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Shape {
    link_up: bool,
    addr: Option<(Ipv4Addr, u8)>,
    gateway: Option<Ipv4Addr>,
    dns: [Option<Ipv4Addr>; vibe_net::dhcp::MAX_DNS],
    dhcp: bool,
}

impl Shape {
    fn of(st: &Stack) -> Shape {
        let i = st.info();
        Shape {
            link_up: i.present && i.link_up,
            addr: i.addr,
            gateway: i.gateway,
            dns: i.dns,
            dhcp: i.dhcp.is_some(),
        }
    }
}

struct Inner {
    stack: Stack,
    events: Vec<(SocketId, Readiness)>,
    objs: Vec<(alloc::sync::Arc<Socket>, Readiness)>,
    /// Address last logged (to report DHCP results once).
    shown_addr: Option<(Ipv4Addr, u8)>,
    shown_link: bool,
    /// The shape net watches were last told about.
    shape: Shape,
}

pub struct Net {
    inner: Mutex<Inner>,
    dev: Option<&'static dyn NetDevice>,
    disabled: bool,
    /// Socket objects by stack id, with their creating process.
    sockets: SpinLock<BTreeMap<u32, (Weak<Socket>, u64)>>,
    closing: SpinLock<Vec<SocketId>>,
    configured_at: AtomicU64,
    /// `NET_CONFIGURE` took the link down.
    admin_down: AtomicBool,
    watches: SpinLock<Vec<Weak<NetWatch>>>,
    /// Link/configuration changes so far (`NetInfo::generation`).
    generation: AtomicU32,
}

static NET: Once<Net> = Once::new();
static KICK: AtomicBool = AtomicBool::new(false);
static WAKE: WaitQueue = WaitQueue::new();
/// The deadline the network thread sleeps until (`u64::MAX`: none). A step that needs an
/// earlier one kicks the thread.
static ARMED: AtomicU64 = AtomicU64::new(u64::MAX);
/// Frames handed to the stack per pass of the thread (bounded lock hold time).
const RX_BUDGET: usize = 256;
/// Readiness changes published per batch (the vectors for them are allocated at boot).
const EVENT_BATCH: usize = 128;

/// Wakes the network thread (IRQ-safe).
pub fn kick() {
    KICK.store(true, Ordering::Release);
    WAKE.wake_all();
}

/// The subsystem, once initialised.
pub fn get() -> Option<&'static Net> {
    NET.get()
}

/// The stack sees the NIC through this (only with the stack mutex held).
struct DevLink(Option<&'static dyn NetDevice>);

impl Link for DevLink {
    fn tx_buffer(&mut self) -> Option<&mut [u8]> {
        let (p, n) = self.0?.tx_slot()?;
        // SAFETY: `tx_slot` reserved this DMA buffer for us until `tx_commit`; we are its only
        // user (stack mutex held), and the slice's lifetime is tied to `&mut self`, which the
        // stack does not hold across `commit` or the next `tx_buffer`.
        Some(unsafe { core::slice::from_raw_parts_mut(p, n) })
    }

    fn commit(&mut self, len: usize) {
        if let Some(d) = self.0 {
            d.tx_commit(len);
        }
    }
}

/// `ip=` contents: address/prefix, gateway, DNS server.
type StaticConfig = ((Ipv4Addr, u8), Option<Ipv4Addr>, Option<Ipv4Addr>);

/// Parses `ip=ADDR/PREFIX,GATEWAY[,DNS]` (GATEWAY may be empty).
fn static_config(s: &str) -> Option<StaticConfig> {
    let mut it = s.split(',');
    let (a, p) = it.next()?.split_once('/')?;
    let addr = Ipv4Addr::parse(a)?;
    let prefix: u8 = p.parse().ok().filter(|p| (1..=32).contains(p))?;
    let gw = match it.next() {
        None | Some("") => None,
        Some(g) => Some(Ipv4Addr::parse(g)?),
    };
    let dns = match it.next() {
        None | Some("") => None,
        Some(d) => Some(Ipv4Addr::parse(d)?),
    };
    Some(((addr, prefix), gw, dns))
}

/// Late-init stage (after the drivers): creates the stack, starts DHCP and the thread.
/// Never waits for the network.
pub fn init() {
    let t0 = Instant::now();
    let disabled = bootargs::value("net") == Some("off");
    let dev = if disabled {
        None
    } else {
        crate::drivers::net::first()
    };
    let ram = crate::mm::frame::managed_pages() * crate::mm::PAGE_SIZE;
    let cfg = Config {
        mac: dev.map(|d| vibe_net::MacAddr(d.mac())),
        mtu: dev.map_or(1500, |d| d.mtu()),
        max_sockets: vibe_abi::net::SOCKETS_MAX,
        // Socket buffers may take at most 1/8 of RAM (and never more than 64 MiB).
        buffer_budget: (ram / 8).min(64 << 20),
        ..Config::default()
    };
    let mut seed = vibe_net::rng::Seed {
        isn_key: [0; 16],
        stream: [0; 32],
    };
    stack_seed(&mut seed);
    let now = time::now_ns();
    let mut stack = Stack::new(cfg, &seed, now);
    drop(seed); // erases the kernel's copy
    let mut how = "loopback only";
    if let Some(d) = dev {
        stack.set_link(d.link_up(), now);
        match bootargs::value("ip").map(|v| (v, static_config(v))) {
            Some((_, Some((addr, gw, dns)))) => {
                let dns: Vec<Ipv4Addr> = dns.into_iter().collect();
                if stack.configure_static(Some(addr), gw, &dns).is_err() {
                    warn!("net: invalid ip= configuration, using DHCP");
                    stack.start_dhcp(now);
                    how = "DHCP";
                } else {
                    how = "static";
                }
            }
            Some((v, None)) => {
                warn!(
                    "net: cannot parse ip={} (ADDR/PREFIX,GATEWAY[,DNS]), using DHCP",
                    v
                );
                stack.start_dhcp(now);
                how = "DHCP";
            }
            None => {
                stack.start_dhcp(now);
                how = "DHCP";
            }
        }
    }
    let shape = Shape::of(&stack);
    let net = Net {
        inner: Mutex::new(Inner {
            stack,
            events: Vec::with_capacity(EVENT_BATCH),
            objs: Vec::with_capacity(EVENT_BATCH),
            shown_addr: None,
            shown_link: true,
            shape,
        }),
        dev,
        disabled,
        sockets: SpinLock::new(BTreeMap::new()),
        closing: SpinLock::new(Vec::new()),
        configured_at: AtomicU64::new(0),
        admin_down: AtomicBool::new(false),
        watches: SpinLock::new(Vec::new()),
        generation: AtomicU32::new(0),
    };
    if NET.set(net).is_err() {
        return;
    }
    if sched::spawn("net", worker).is_err() {
        warn!("net: cannot start the network thread");
        return;
    }
    match (disabled, dev) {
        (true, _) => info!("net: disabled (net=off), loopback only"),
        (false, None) => info!("net: no network device, loopback only"),
        (false, Some(d)) => info!(
            "net: {} configured by {} ({} us)",
            d.name(),
            how,
            t0.elapsed().as_micros()
        ),
    }
}

/// Runs `f` on the stack, then lets it make progress and publishes readiness changes.
/// `None` before initialisation.
pub fn with<R>(f: impl FnOnce(&mut Stack, u64) -> R) -> Option<R> {
    let net = NET.get()?;
    let mut g = net.inner.lock();
    Some(net.step(&mut g, f))
}

/// Like [`with`] without the progress part (no timers, loopback, transmission or readiness
/// publication): for a call made of several pieces, whose last piece goes through [`with`],
/// which then does all of it once.
pub fn with_deferred<R>(f: impl FnOnce(&mut Stack, u64) -> R) -> Option<R> {
    let net = NET.get()?;
    let mut g = net.inner.lock();
    let now = time::now_ns();
    Some(f(&mut g.stack, now))
}

impl Net {
    /// One step with the stack lock held: queued closes, `f`, then progress and signals.
    fn step<R>(&self, g: &mut Inner, f: impl FnOnce(&mut Stack, u64) -> R) -> R {
        let now = time::now_ns();
        self.close_dropped(&mut g.stack, now);
        let r = f(&mut g.stack, now);
        self.after(g, now);
        r
    }

    /// Closes the stack sockets of dropped socket objects. Every step does this first, not
    /// only the network thread: a closed connection keeps its buffers until then, and a
    /// thread busy with loopback traffic never waits for the network thread, so while that
    /// thread is not scheduled (busy CPUs, a descheduled vCPU) a connect/close loop would
    /// pile up closes until the stack's buffer budget ran out.
    fn close_dropped(&self, st: &mut Stack, now: u64) {
        let closing = core::mem::take(&mut *self.closing.lock());
        for id in closing {
            st.close(id, now);
        }
    }

    /// Timers, loopback and transmission; signals; makes sure the thread's deadline is
    /// early enough.
    fn after(&self, g: &mut Inner, now: u64) {
        let mut link = DevLink(self.dev);
        g.stack.process(&mut link, now);
        if let Some(d) = self.dev {
            d.tx_flush();
        }
        // In batches through two vectors sized at boot: no allocation here, however many
        // sockets changed.
        let mut events = core::mem::take(&mut g.events);
        let mut objs = core::mem::take(&mut g.objs);
        loop {
            let more = g.stack.take_events_max(&mut events, EVENT_BATCH);
            if !events.is_empty() {
                {
                    let reg = self.sockets.lock();
                    objs.extend(
                        events
                            .drain(..)
                            .filter_map(|(id, r)| Some((reg.get(&id.0)?.0.upgrade()?, r))),
                    );
                }
                // Outside the registry lock: dropping the last reference of a socket closed
                // meanwhile takes that lock again.
                for (s, r) in objs.drain(..) {
                    s.set_readiness(r);
                }
            }
            if !more {
                break;
            }
        }
        g.events = events;
        g.objs = objs;
        let shape = Shape::of(&g.stack);
        if shape != g.shape {
            g.shape = shape;
            self.changed();
        }
        if let Some(d) = g.stack.next_deadline()
            && d < ARMED.load(Ordering::Acquire)
        {
            kick();
        }
    }

    /// Logs configuration changes (DHCP results, link changes). Thread only.
    fn log_changes(&self, g: &mut Inner, now: u64) {
        let link = self.link_up();
        if g.stack.addr() == g.shown_addr && link == g.shown_link {
            return;
        }
        let i = g.stack.info();
        if i.addr != g.shown_addr {
            g.shown_addr = i.addr;
            match i.addr {
                Some((a, p)) => {
                    self.configured_at.store(now.max(1), Ordering::Relaxed);
                    info!(
                        "net: {}/{} gateway {} dns {} ({}) at {} ms",
                        a,
                        p,
                        OptIp(i.gateway),
                        OptIp(i.dns[0]),
                        if i.dhcp.is_some() { "dhcp" } else { "static" },
                        now / 1_000_000
                    );
                }
                None => {
                    self.configured_at.store(0, Ordering::Relaxed);
                    info!("net: address released");
                }
            }
        }
        if i.present && i.link_up != g.shown_link {
            g.shown_link = i.link_up;
            info!("net: link {}", if i.link_up { "up" } else { "down" });
        }
    }

    pub fn device(&self) -> Option<&'static dyn NetDevice> {
        self.dev
    }

    pub fn disabled(&self) -> bool {
        self.disabled
    }

    pub fn set_admin_down(&self, down: bool) {
        self.admin_down.store(down, Ordering::Release);
        kick();
    }

    fn link_up(&self) -> bool {
        self.dev.is_some_and(|d| d.link_up()) && !self.admin_down.load(Ordering::Acquire)
    }

    pub fn configured_at(&self) -> u64 {
        self.configured_at.load(Ordering::Relaxed)
    }

    pub fn generation(&self) -> u32 {
        self.generation.load(Ordering::Acquire)
    }

    fn add_watch(&self, w: &alloc::sync::Arc<NetWatch>) {
        let mut ws = self.watches.lock();
        ws.retain(|w| w.strong_count() > 0);
        ws.push(alloc::sync::Arc::downgrade(w));
    }

    /// The link or configuration changed (stack lock held): tell every watch.
    fn changed(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        let mut ws = self.watches.lock();
        ws.retain(|w| match w.upgrade() {
            Some(w) => {
                w.fire();
                true
            }
            None => false,
        });
    }

    fn register(&self, s: &alloc::sync::Arc<Socket>) {
        self.sockets
            .lock()
            .insert(s.id().0, (alloc::sync::Arc::downgrade(s), s.pid()));
    }

    /// A socket object went away: its stack socket is closed by the next step (the drop may
    /// happen with the stack lock held); the kick makes sure there is one.
    fn dropped(&self, id: SocketId) {
        self.sockets.lock().remove(&id.0);
        self.closing.lock().push(id);
        kick();
    }

    /// The creating process of each socket object (by stack id).
    pub fn owners(&self) -> BTreeMap<u32, u64> {
        // (No upgrade under the lock: dropping a last reference would take it again.)
        self.sockets
            .lock()
            .iter()
            .map(|(&id, (_, pid))| (id, *pid))
            .collect()
    }

    /// Sockets whose objects exist.
    pub fn open_sockets(&self) -> usize {
        self.sockets.lock().len()
    }
}

struct OptIp(Option<Ipv4Addr>);

impl core::fmt::Display for OptIp {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.0 {
            Some(a) => write!(f, "{}", a),
            None => f.write_str("none"),
        }
    }
}

fn worker() {
    let Some(net) = NET.get() else { return };
    loop {
        let mut more = false;
        let deadline = {
            let mut g = net.inner.lock();
            let now = time::now_ns();
            net.close_dropped(&mut g.stack, now);
            if let Some(d) = net.dev {
                g.stack.set_link(net.link_up(), now);
                let stack = &mut g.stack;
                let n = d.receive(RX_BUDGET, &mut |f| stack.ingest(f, now));
                more = n >= RX_BUDGET;
            }
            net.after(&mut g, now);
            net.log_changes(&mut g, now);
            let d = g.stack.next_deadline();
            ARMED.store(d.unwrap_or(u64::MAX), Ordering::Release);
            d
        };
        if more {
            continue;
        }
        WAKE.wait_until_deadline(
            || KICK.swap(false, Ordering::AcqRel),
            deadline.map(Instant::from_nanos),
        );
    }
}
