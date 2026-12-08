//! Network subsystem: kernel glue around the pure `vibe-net` stack.
//!
//! * One [`Stack`] (up to [`vibe_net::MAX_IFACES`] Ethernet NICs plus loopback) behind a
//!   sleeping mutex. Socket syscalls lock it, do their step, then let the stack transmit what
//!   became sendable across every attached NIC and publish readiness changes as object
//!   signals — all before unlocking ([`with`]). User memory is never touched with the lock
//!   held: data is copied to/from kernel buffers outside it.
//! * The `net` kernel thread does everything time- or device-driven: it synchronises the
//!   registered [`NetDevice`]s (boot devices and hot-plugged / unregistered devices), drains
//!   received frames per device (`ingest_on`), runs the stack's timers and transmits for all
//!   interfaces in one pass (`process_all`) with one earliest deadline (a `WaitQueue` wait:
//!   an idle stack takes no wakeups), and finishes closes of dropped sockets when no other
//!   step did it first.
//! * [`socket::Socket`] is the kernel object (`obj::SOCKET`): a stack socket id plus a
//!   `SignalState` (`READABLE` / `WRITABLE` / `PEER_CLOSED`), so sockets work with
//!   `OBJECT_WAIT_MANY` like everything else. Blocking calls wait on those signals.
//!
//! * [`watch::NetWatch`] objects (`obj::NET_WATCH`) are told when any interface's link,
//!   presence, routing metric or configuration changes: after every step ([`Net::after`],
//!   whoever ran it) the visible [`Shape`] across all slots is compared with the last one; a
//!   difference bumps the generation and asserts each live watch's `SIGNALED`. Counters are
//!   not part of it, so traffic wakes nobody.
//!
//! Lock order: stack mutex → socket registry / watch list spinlocks → signal-state
//! spinlocks. Device access (receive, transmit) happens only with the stack mutex held; NIC
//! interrupt handlers touch neither, they only kick the thread.
//!
//! Configuration: `net=off` on the kernel command line leaves all NICs alone (loopback still
//! works); `ip=ADDR/PREFIX,GATEWAY[,DNS]` configures interface 0 statically; every other
//! interface (and interface 0 without `ip=`) runs DHCP in the background (boot does not wait
//! for it).

pub mod socket;
#[cfg(feature = "selftest")]
mod tests;
pub mod watch;

use alloc::collections::BTreeMap;
use alloc::sync::Weak;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use vibe_abi::{NetIfaceInfo, SockAddr, net as nabi};
use vibe_net::{
    Config, DEFAULT_METRIC, IfaceId, Ipv4Addr, Link, MAX_IFACES, MacAddr, Readiness, SocketId,
    Stack,
};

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

/// What a net watch reports changes of for one interface: everything visible except counters
/// and DHCP lease timers.
#[derive(Clone, Copy, PartialEq, Eq)]
struct IfaceShape {
    id: u8,
    link_up: bool,
    addr: Option<(Ipv4Addr, u8)>,
    gateway: Option<Ipv4Addr>,
    dns: [Option<Ipv4Addr>; vibe_net::dhcp::MAX_DNS],
    dhcp: bool,
    metric: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Shape([Option<IfaceShape>; MAX_IFACES]);

impl Shape {
    fn of(st: &Stack) -> Shape {
        let mut arr = [None; MAX_IFACES];
        for (slot, dst) in arr.iter_mut().enumerate() {
            if let Some(i) = st.iface_info(IfaceId(slot as u8)) {
                *dst = Some(IfaceShape {
                    id: i.id.0,
                    link_up: i.present && i.link_up,
                    addr: i.addr,
                    gateway: i.gateway,
                    dns: i.dns,
                    dhcp: i.dhcp.is_some(),
                    metric: i.metric,
                });
            }
        }
        Shape(arr)
    }
}

struct IfaceSlot {
    dev: &'static dyn NetDevice,
    id: IfaceId,
    admin_down: bool,
    configured_at: u64,
    /// Address last logged (to report DHCP results once).
    shown_addr: Option<(Ipv4Addr, u8)>,
    shown_link: bool,
}

impl IfaceSlot {
    fn effective_link(&self) -> bool {
        self.dev.link_up() && !self.admin_down
    }
}

fn same_dev(a: &'static dyn NetDevice, b: &'static dyn NetDevice) -> bool {
    core::ptr::eq(
        a as *const dyn NetDevice as *const (),
        b as *const dyn NetDevice as *const (),
    )
}

struct Inner {
    stack: Stack,
    ifaces: Vec<IfaceSlot>,
    events: Vec<(SocketId, Readiness)>,
    objs: Vec<(alloc::sync::Arc<Socket>, Readiness)>,
    /// The shape net watches were last told about.
    shape: Shape,
}

pub struct Net {
    inner: Mutex<Inner>,
    disabled: bool,
    /// Socket objects by stack id, with their creating process.
    sockets: SpinLock<BTreeMap<u32, (Weak<Socket>, u64)>>,
    closing: SpinLock<Vec<SocketId>>,
    /// Primary interface (`IfaceId::PRIMARY`) address timestamp for `NET_INFO`.
    configured_at: AtomicU64,
    watches: SpinLock<Vec<Weak<NetWatch>>>,
    /// Link/configuration changes so far (`NetInfo::generation`).
    generation: AtomicU32,
}

static NET: Once<Net> = Once::new();
static KICK: AtomicBool = AtomicBool::new(false);
static DEVICES_DIRTY: AtomicBool = AtomicBool::new(false);
static WAKE: WaitQueue = WaitQueue::new();
/// The deadline the network thread sleeps until (`u64::MAX`: none). A step that needs an
/// earlier one kicks the thread.
static ARMED: AtomicU64 = AtomicU64::new(u64::MAX);
/// Frames handed to the stack per device per pass of the thread (bounded lock hold time).
const RX_BUDGET: usize = 256;
/// Readiness changes published per batch (the vectors for them are allocated at boot).
const EVENT_BATCH: usize = 128;

/// Wakes the network thread (IRQ-safe).
pub fn kick() {
    KICK.store(true, Ordering::Release);
    WAKE.wake_all();
}

/// Notifies the network thread that a device was registered or unregistered (hot-plug).
pub fn devices_changed() {
    DEVICES_DIRTY.store(true, Ordering::Release);
    kick();
}

/// The subsystem, once initialised.
pub fn get() -> Option<&'static Net> {
    NET.get()
}

/// The stack sees a NIC through this (only with the stack mutex held).
#[derive(Clone, Copy)]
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

fn attach_device(
    stack: &mut Stack,
    ifaces: &mut Vec<IfaceSlot>,
    dev: &'static dyn NetDevice,
    now: u64,
    allow_bootarg_ip: bool,
) -> Option<(IfaceId, &'static str)> {
    let id = match stack.add_iface(MacAddr(dev.mac()), dev.mtu()) {
        Ok(id) => id,
        Err(e) => {
            warn!("net: cannot add {}: {:?}", dev.name(), e);
            return None;
        }
    };
    // Deterministic default route preference across interfaces (100, 110, 120, 130);
    // changeable at runtime with `CONFIG_METRIC`.
    let metric = DEFAULT_METRIC + (id.0 as u32) * 10;
    let _ = stack.set_metric(id, metric);
    let link_up = dev.link_up();
    let _ = stack.set_link_on(id, link_up, now);

    let mut how = "DHCP";
    if allow_bootarg_ip && id == IfaceId::PRIMARY {
        match bootargs::value("ip").map(|v| (v, static_config(v))) {
            Some((_, Some((addr, gw, dns)))) => {
                let dns: Vec<Ipv4Addr> = dns.into_iter().collect();
                if stack
                    .configure_static_on(id, Some(addr), gw, &dns)
                    .is_err()
                {
                    warn!("net: invalid ip= configuration, using DHCP");
                    let _ = stack.start_dhcp_on(id, now);
                } else {
                    how = "static";
                }
            }
            Some((v, None)) => {
                warn!(
                    "net: cannot parse ip={} (ADDR/PREFIX,GATEWAY[,DNS]), using DHCP",
                    v
                );
                let _ = stack.start_dhcp_on(id, now);
            }
            None => {
                let _ = stack.start_dhcp_on(id, now);
            }
        }
    } else {
        let _ = stack.start_dhcp_on(id, now);
    }

    let initial_addr = stack.iface_addr(id);
    ifaces.push(IfaceSlot {
        dev,
        id,
        admin_down: false,
        configured_at: if initial_addr.is_some() {
            now.max(1)
        } else {
            0
        },
        shown_addr: None,
        shown_link: link_up,
    });
    Some((id, how))
}

/// Late-init stage (after the drivers): creates the stack, attaches every registered NIC,
/// starts DHCP and spawns the network thread. Never waits for the network.
pub fn init() {
    let t0 = Instant::now();
    let disabled = bootargs::value("net") == Some("off");
    let ram = crate::mm::frame::managed_pages() * crate::mm::PAGE_SIZE;
    let cfg = Config {
        mac: None,
        mtu: 1500,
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

    let mut ifaces = Vec::with_capacity(MAX_IFACES);
    let mut configured_primary = 0u64;
    if !disabled {
        for dev in crate::drivers::net::all() {
            if let Some((id, how)) = attach_device(&mut stack, &mut ifaces, dev, now, true) {
                if id == IfaceId::PRIMARY && stack.iface_addr(id).is_some() {
                    configured_primary = now.max(1);
                }
                info!(
                    "net: {} (id {}) configured by {} ({} us)",
                    dev.name(),
                    id.0,
                    how,
                    t0.elapsed().as_micros()
                );
            }
        }
    }
    let count = ifaces.len();
    let shape = Shape::of(&stack);
    let net = Net {
        inner: Mutex::new(Inner {
            stack,
            ifaces,
            events: Vec::with_capacity(EVENT_BATCH),
            objs: Vec::with_capacity(EVENT_BATCH),
            shape,
        }),
        disabled,
        sockets: SpinLock::new(BTreeMap::new()),
        closing: SpinLock::new(Vec::new()),
        configured_at: AtomicU64::new(configured_primary),
        watches: SpinLock::new(Vec::new()),
        generation: AtomicU32::new(0),
    };
    if NET.set(net).is_err() {
        return;
    }
    // Clear any pre-init dirty mark; devices registered after `all()` above will re-set it.
    if sched::spawn("net", worker).is_err() {
        warn!("net: cannot start the network thread");
        return;
    }
    if disabled {
        info!("net: disabled (net=off), loopback only");
    } else if count == 0 {
        info!("net: no network device, loopback only");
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

    /// Reconciles `g.ifaces` with the device registry (`drivers::net::all()`): hot-plugs new
    /// devices via `add_iface` and removes unregistered ones via `remove_iface`.
    fn sync_devices(&self, g: &mut Inner, now: u64) {
        if self.disabled {
            return;
        }
        let reg = crate::drivers::net::all();
        // 1. Remove devices no longer registered.
        let mut i = 0;
        while i < g.ifaces.len() {
            let dev = g.ifaces[i].dev;
            if reg.iter().any(|&d| same_dev(d, dev)) {
                i += 1;
            } else {
                let slot = g.ifaces.remove(i);
                let _ = g.stack.remove_iface(slot.id);
                if slot.id == IfaceId::PRIMARY {
                    self.configured_at.store(0, Ordering::Relaxed);
                }
                info!("net: {} (id {}) removed", slot.dev.name(), slot.id.0);
            }
        }
        // 2. Attach newly registered devices.
        for dev in reg {
            if g.ifaces.iter().any(|s| same_dev(s.dev, dev)) {
                continue;
            }
            if let Some((id, how)) =
                attach_device(&mut g.stack, &mut g.ifaces, dev, now, false)
            {
                info!(
                    "net: {} (id {}) attached (hot-plug, {})",
                    dev.name(),
                    id.0,
                    how
                );
            }
        }
    }

    /// Timers, loopback and transmission across all interfaces; signals; makes sure the
    /// thread's deadline is early enough.
    fn after(&self, g: &mut Inner, now: u64) {
        let mut dev_links = [DevLink(None); MAX_IFACES];
        let mut ids = [IfaceId::PRIMARY; MAX_IFACES];
        let mut count = 0usize;
        for slot in g.ifaces.iter().take(MAX_IFACES) {
            dev_links[count] = DevLink(Some(slot.dev));
            ids[count] = slot.id;
            count += 1;
        }
        let [l0, l1, l2, l3] = &mut dev_links;
        let mut pairs: [(IfaceId, &mut dyn Link); MAX_IFACES] = [
            (ids[0], l0),
            (ids[1], l1),
            (ids[2], l2),
            (ids[3], l3),
        ];
        g.stack.process_all(&mut pairs[..count], now);
        for slot in &g.ifaces {
            slot.dev.tx_flush();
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

    /// Logs configuration changes (DHCP results, link changes) for every interface. Thread only.
    fn log_changes(&self, g: &mut Inner, now: u64) {
        for slot in &mut g.ifaces {
            let Some(i) = g.stack.iface_info(slot.id) else {
                continue;
            };
            if i.addr != slot.shown_addr {
                slot.shown_addr = i.addr;
                match i.addr {
                    Some((a, p)) => {
                        slot.configured_at = now.max(1);
                        if slot.id == IfaceId::PRIMARY {
                            self.configured_at.store(slot.configured_at, Ordering::Relaxed);
                        }
                        info!(
                            "net: {} {}/{} gateway {} dns {} ({}) at {} ms",
                            slot.dev.name(),
                            a,
                            p,
                            OptIp(i.gateway),
                            OptIp(i.dns[0]),
                            if i.dhcp.is_some() { "dhcp" } else { "static" },
                            now / 1_000_000
                        );
                    }
                    None => {
                        slot.configured_at = 0;
                        if slot.id == IfaceId::PRIMARY {
                            self.configured_at.store(0, Ordering::Relaxed);
                        }
                        info!("net: {} address released", slot.dev.name());
                    }
                }
            }
            if i.present && i.link_up != slot.shown_link {
                slot.shown_link = i.link_up;
                info!(
                    "net: {} link {}",
                    slot.dev.name(),
                    if i.link_up { "up" } else { "down" }
                );
            }
        }
    }

    /// Interface 0's device, if attached (kept for `NET_INFO` and existing self-tests).
    pub fn device(&self) -> Option<&'static dyn NetDevice> {
        let g = self.inner.lock();
        g.ifaces
            .iter()
            .find(|s| s.id == IfaceId::PRIMARY)
            .map(|s| s.dev)
    }

    pub fn disabled(&self) -> bool {
        self.disabled
    }

    /// True if `id` currently has an attached device.
    pub fn has_iface(&self, id: IfaceId) -> bool {
        let g = self.inner.lock();
        g.ifaces.iter().any(|s| s.id == id)
    }

    /// Administratively takes interface `id` down or up. Returns `false` if no such interface.
    pub fn set_admin_down_on(&self, id: IfaceId, down: bool) -> bool {
        let mut g = self.inner.lock();
        let now = time::now_ns();
        let Some(pos) = g.ifaces.iter().position(|s| s.id == id) else {
            return false;
        };
        g.ifaces[pos].admin_down = down;
        let up = g.ifaces[pos].effective_link();
        self.close_dropped(&mut g.stack, now);
        let _ = g.stack.set_link_on(id, up, now);
        self.after(&mut g, now);
        true
    }

    pub fn set_admin_down(&self, down: bool) {
        let _ = self.set_admin_down_on(IfaceId::PRIMARY, down);
    }

    /// Snapshot of every attached interface for `NET_IFACES`, sorted by `id`.
    pub fn iface_snapshots(&self) -> Vec<NetIfaceInfo> {
        let g = self.inner.lock();
        let now = time::now_ns();
        let generation = self.generation();
        let mut out = Vec::with_capacity(g.ifaces.len());
        for slot in &g.ifaces {
            let Some(i) = g.stack.iface_info(slot.id) else {
                continue;
            };
            let mut rec = NetIfaceInfo {
                id: i.id.0 as u32,
                flags: nabi::FLAG_PRESENT,
                metric: i.metric,
                mtu: i.mtu as u32,
                generation,
                ..Default::default()
            };
            let name_bytes = slot.dev.name().as_bytes();
            let nlen = name_bytes.len().min(rec.name.len());
            rec.name[..nlen].copy_from_slice(&name_bytes[..nlen]);
            rec.name_len = nlen as u32;
            rec.mac[..6].copy_from_slice(&i.mac.0);
            if i.link_up {
                rec.flags |= nabi::FLAG_LINK_UP;
            }
            if let Some((a, p)) = i.addr {
                rec.flags |= nabi::FLAG_CONFIGURED;
                rec.addr = SockAddr::v4(a.0, 0);
                rec.prefix = p as u32;
                rec.configured_ns = slot.configured_at;
            }
            if let Some(gw) = i.gateway {
                rec.gateway = SockAddr::v4(gw.0, 0);
            }
            for (dst, d) in rec.dns.iter_mut().zip(i.dns) {
                if let Some(d) = d {
                    *dst = SockAddr::v4(d.0, 53);
                }
            }
            if let Some(s) = i.dhcp {
                use vibe_net::dhcp::State as D;
                rec.flags |= nabi::FLAG_DHCP;
                rec.dhcp_state = match s {
                    D::Init | D::Selecting => nabi::DHCP_SELECTING,
                    D::Requesting => nabi::DHCP_REQUESTING,
                    D::Bound => nabi::DHCP_BOUND,
                    D::Renewing => nabi::DHCP_RENEWING,
                    D::Rebinding => nabi::DHCP_REBINDING,
                    D::Stopped => nabi::DHCP_OFF,
                };
                if let Some(l) = i.lease {
                    rec.lease_secs = l.lease_secs;
                    rec.lease_remaining_ns = l.expires_at.saturating_sub(now);
                }
            }
            let c = i.counters;
            rec.rx_packets = c.rx_frames;
            rec.rx_bytes = c.rx_bytes;
            rec.tx_packets = c.tx_frames;
            rec.tx_bytes = c.tx_bytes;
            rec.rx_dropped =
                c.rx_dropped + c.rx_errors + c.fragments_dropped + slot.dev.rx_dropped();
            rec.tx_dropped = c.tx_dropped;
            out.push(rec);
        }
        out.sort_by_key(|r| r.id);
        out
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
            if DEVICES_DIRTY.swap(false, Ordering::AcqRel) {
                net.sync_devices(&mut g, now);
            }
            net.close_dropped(&mut g.stack, now);
            // Poll link state and drain received frames for every attached device.
            let Inner { stack, ifaces, .. } = &mut *g;
            for slot in ifaces.iter() {
                let _ = stack.set_link_on(slot.id, slot.effective_link(), now);
                let id = slot.id;
                let n = slot.dev.receive(RX_BUDGET, &mut |f| stack.ingest_on(id, f, now));
                if n >= RX_BUDGET {
                    more = true;
                }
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
            || KICK.swap(false, Ordering::AcqRel) || DEVICES_DIRTY.load(Ordering::Acquire),
            deadline.map(Instant::from_nanos),
        );
    }
}
