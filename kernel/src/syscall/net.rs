//! Network syscalls (`vibe_abi::sys::NET_FIRST..=NET_LAST`): sockets and the interface.
//!
//! Every call copies user memory in or out *outside* the stack lock (`net::with` runs only
//! kernel-memory work), so a faulting or paged-out user buffer never stalls the network.
//! Blocking calls loop: try the operation, and on "would block" wait for the socket's
//! signals (or the deadline, or cancellation) and retry.

use alloc::sync::Arc;
use alloc::vec::Vec;

use vibe_abi::{
    DEADLINE_INFINITE, DatagramInfo, NetConfig, NetIfaceInfo, NetInfo, NetSocket, SockAddr,
    SocketInfo, net as nabi, rights, signals, sys,
};
use vibe_net::{Error as NErr, IfaceId, IpAddr, Ipv4Addr, Kind, Shutdown, SocketAddr, Stack, tcp};

use super::SysResult;
use crate::net::{self, NetWatch, Socket};
use crate::object::signal::{self, WaitOutcome};
use crate::object::{Error, KResult, ObjRef, Resource};
use crate::proc;
use crate::proc::usercopy::{
    Pod, check_range, copy_from_user, copy_to_user, read_user, write_user,
};
use crate::time::Instant;

// SAFETY: repr(C) structs of integers and byte arrays without implicit padding (sizes
// asserted in vibe-abi), so every byte is initialised and any bit pattern is valid.
unsafe impl Pod for SockAddr {}
// SAFETY: as above.
unsafe impl Pod for DatagramInfo {}
// SAFETY: as above.
unsafe impl Pod for SocketInfo {}
// SAFETY: as above.
unsafe impl Pod for NetInfo {}
// SAFETY: as above.
unsafe impl Pod for NetConfig {}
// SAFETY: as above.
unsafe impl Pod for NetSocket {}
// SAFETY: as above.
unsafe impl Pod for NetIfaceInfo {}

const SOCKET_RIGHTS: u32 = rights::BASIC | rights::READ | rights::WRITE;
/// Bytes moved per stack call by send/recv (the TCP buffer size: more cannot fit anyway).
const CHUNK: usize = nabi::TCP_BUFFER;

pub fn call(nr: u64, a: &[u64; 6]) -> SysResult {
    match nr {
        sys::SOCKET_CREATE => create(a[0], a[1], a[2], a[3]),
        sys::SOCKET_BIND => bind(hv(a[0])?, a[1]),
        sys::SOCKET_CONNECT => connect(hv(a[0])?, a[1], a[2]),
        sys::SOCKET_LISTEN => listen(hv(a[0])?, a[1]),
        sys::SOCKET_ACCEPT => accept(hv(a[0])?, a[1], a[2]),
        sys::SOCKET_SEND => send(hv(a[0])?, a[1], a[2], None, a[3], a[4]),
        sys::SOCKET_RECV => recv(hv(a[0])?, a[1], a[2], None, a[3], a[4]),
        sys::SOCKET_SENDTO => send(hv(a[0])?, a[1], a[2], Some(a[3]), a[4], a[5]),
        sys::SOCKET_RECVFROM => recv(hv(a[0])?, a[1], a[2], Some(a[3]), a[4], a[5]),
        sys::SOCKET_SHUTDOWN => shutdown(hv(a[0])?, a[1]),
        sys::SOCKET_INFO => socket_info(hv(a[0])?, a[1], a[2]),
        sys::NET_INFO => net_info(a[0], a[1], hv(a[2])?),
        sys::NET_CONFIGURE => net_configure(hv(a[0])?, a[1], a[2]),
        sys::NET_SOCKETS => net_sockets(a[0], a[1]),
        sys::NET_WATCH => net_watch(),
        sys::NET_IFACES => net_ifaces(a[0], a[1], hv(a[2])?),
        sys::NET_CONFIGURE_IFACE => net_configure_iface(hv(a[0])?, a[1], a[2], a[3]),
        _ => Err(Error::NOSYS),
    }
}

fn hv(v: u64) -> KResult<u32> {
    u32::try_from(v).map_err(|_| Error::BAD_HANDLE)
}

pub fn map_err(e: NErr) -> Error {
    match e {
        NErr::WouldBlock => Error::SHOULD_WAIT,
        NErr::Invalid => Error::INVALID,
        NErr::BadState => Error::BAD_STATE,
        NErr::AddrInUse => Error::ADDR_IN_USE,
        NErr::NotConnected => Error::NOT_CONNECTED,
        NErr::Refused => Error::CONN_REFUSED,
        NErr::Reset => Error::CONN_RESET,
        NErr::TimedOut => Error::TIMED_OUT,
        NErr::Unreachable => Error::UNREACHABLE,
        NErr::NetDown => Error::NET_DOWN,
        NErr::NoBuffers => Error::LIMIT,
        NErr::NoMemory => Error::NO_MEMORY,
        NErr::TooBig => Error::TOO_BIG,
        NErr::Closed => Error::PEER_CLOSED,
        NErr::BadSocket => Error::BAD_HANDLE,
    }
}

/// Runs `f` on the stack (`NET_DOWN` before the subsystem exists).
fn with<R>(f: impl FnOnce(&mut Stack, u64) -> R) -> KResult<R> {
    net::with(f).ok_or(Error::NET_DOWN)
}

fn socket(h: u32, need: u32) -> KResult<Arc<Socket>> {
    proc::current().get::<Socket>(h, need)
}

pub fn to_sockaddr(a: SocketAddr) -> SockAddr {
    match a.ip {
        IpAddr::V4(v) => SockAddr::v4(v.0, a.port),
    }
}

pub fn from_sockaddr(s: &SockAddr) -> KResult<SocketAddr> {
    match s.family {
        nabi::FAMILY_IPV4 => {
            let a = s.ipv4().ok_or(Error::INVALID)?;
            Ok(SocketAddr::v4(Ipv4Addr(a), s.port))
        }
        nabi::FAMILY_IPV6 => Err(Error::UNSUPPORTED),
        _ => Err(Error::INVALID),
    }
}

fn read_addr(ptr: u64) -> KResult<SocketAddr> {
    from_sockaddr(&read_user::<SockAddr>(ptr as usize)?)
}

fn deadline(d: u64) -> Option<Instant> {
    (d != DEADLINE_INFINITE).then(|| Instant::from_nanos(d))
}

fn same_object(a: &ObjRef, b: &Arc<Socket>) -> bool {
    Arc::as_ptr(a) as *const () == Arc::as_ptr(b) as *const ()
}

/// The blocking pattern: `op` until it stops saying `WouldBlock`, sleeping on `mask` in
/// between. `deadline` 0 never blocks (`SHOULD_WAIT`). Stops with `CANCELED` if the process
/// is killed or handle `h` no longer refers to `s`.
fn blocking<T>(
    s: &Arc<Socket>,
    h: u32,
    mask: u32,
    dl: u64,
    mut op: impl FnMut(&mut Stack, u64) -> Result<T, NErr>,
) -> KResult<T> {
    let p = proc::current();
    loop {
        let r = with(|st, now| {
            let r = op(st, now);
            if matches!(r, Err(NErr::WouldBlock)) {
                // Never sleep on a stale signal: sync it with the stack's view now.
                s.set_readiness(st.readiness(s.id()));
            }
            r
        })?;
        match r {
            Err(NErr::WouldBlock) => {}
            r => return r.map_err(map_err),
        }
        if dl == 0 {
            return Err(Error::SHOULD_WAIT);
        }
        let gone = || {
            p.with_handles(|t| match t.get(h) {
                Ok(e) => !same_object(&e.obj, s),
                Err(_) => true,
            })
        };
        match signal::wait(&[(s.signal_state(), mask)], deadline(dl), || {
            proc::current_should_stop() || gone()
        }) {
            WaitOutcome::Satisfied => {}
            WaitOutcome::TimedOut => return Err(Error::TIMED_OUT),
            WaitOutcome::Canceled => return Err(Error::CANCELED),
        }
    }
}

fn create(family: u64, kind: u64, cap: u64, flags: u64) -> SysResult {
    match family {
        f if f == nabi::FAMILY_IPV4 as u64 => {}
        f if f == nabi::FAMILY_IPV6 as u64 => return Err(Error::UNSUPPORTED),
        _ => return Err(Error::INVALID),
    }
    // `cap` is reserved for a future network capability handle.
    if cap != 0 || flags != 0 {
        return Err(Error::INVALID);
    }
    let kind = match u32::try_from(kind).map_err(|_| Error::INVALID)? {
        nabi::KIND_STREAM => Kind::Tcp,
        nabi::KIND_DGRAM => Kind::Udp,
        nabi::KIND_PING => Kind::Ping,
        _ => return Err(Error::INVALID),
    };
    let p = proc::current();
    if !p.with_handles(|t| t.has_room(1)) {
        return Err(Error::LIMIT);
    }
    let s = with(|st, _| {
        let id = st.socket(kind)?;
        Ok::<_, NErr>(Socket::new(id, kind, st.readiness(id)))
    })?
    .map_err(map_err)?;
    // On failure the object drops and closes the stack socket.
    Ok(p.add_handle(s, SOCKET_RIGHTS)? as u64)
}

fn bind(h: u32, addr: u64) -> SysResult {
    let a = read_addr(addr)?;
    let s = socket(h, rights::WRITE)?;
    with(|st, _| st.bind(s.id(), a))?.map_err(map_err)?;
    Ok(0)
}

fn connect(h: u32, addr: u64, dl: u64) -> SysResult {
    let a = read_addr(addr)?;
    let s = socket(h, rights::WRITE)?;
    let id = s.id();
    // First call starts it (or reports it is already under way)...
    let started = with(|st, now| match st.connect(id, a, now) {
        Ok(()) => Ok(()),
        // A previous non-blocking connect is in progress: wait for it.
        Err(NErr::WouldBlock) => Ok(()),
        Err(NErr::BadState) => match st.connect_status(id) {
            // Called again after it completed: report the outcome.
            Ok(()) => Ok(()),
            Err(NErr::NotConnected) => Err(NErr::BadState), // listening
            Err(e) => Err(e),
        },
        Err(e) => Err(e),
    })?;
    started.map_err(map_err)?;
    if s.kind() != Kind::Tcp {
        return Ok(0);
    }
    // ...then wait for the handshake.
    blocking(
        &s,
        h,
        signals::WRITABLE | signals::PEER_CLOSED,
        dl,
        |st, _| st.connect_status(id),
    )?;
    Ok(0)
}

fn listen(h: u32, backlog: u64) -> SysResult {
    let s = socket(h, rights::WRITE)?;
    let b = backlog.min(nabi::BACKLOG_MAX as u64) as usize;
    with(|st, _| st.listen(s.id(), b))?.map_err(map_err)?;
    Ok(0)
}

fn accept(h: u32, peer_out: u64, dl: u64) -> SysResult {
    if peer_out != 0 {
        check_range(peer_out as usize, core::mem::size_of::<SockAddr>())?;
    }
    let s = socket(h, rights::READ)?;
    let p = proc::current();
    if !p.with_handles(|t| t.has_room(1)) {
        return Err(Error::LIMIT);
    }
    let (child, peer) = blocking(&s, h, signals::READABLE, dl, |st, _| {
        let (id, peer) = st.accept(s.id())?;
        Ok((Socket::new(id, Kind::Tcp, st.readiness(id)), peer))
    })?;
    let nh = p.add_handle(child, SOCKET_RIGHTS)?;
    if peer_out != 0 {
        let _ = write_user(peer_out as usize, &to_sockaddr(peer));
    }
    Ok(nh as u64)
}

/// A zeroed buffer of `n` bytes, or `NO_MEMORY`.
fn buffer(n: usize) -> KResult<Vec<u8>> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|_| Error::NO_MEMORY)?;
    v.resize(n, 0);
    Ok(v)
}

/// Stream data moves through one page: a larger contiguous block can be missing while plenty
/// of memory is free, and user memory is never touched with the stack locked.
const PIECE: usize = 4096;

fn send(h: u32, buf: u64, len: u64, to: Option<u64>, flags: u64, dl: u64) -> SysResult {
    if flags != 0 {
        return Err(Error::INVALID);
    }
    let (buf, len) = (buf as usize, len as usize);
    check_range(buf, len)?;
    let to = match to {
        Some(p) => Some(read_addr(p)?),
        None => None,
    };
    let s = socket(h, rights::WRITE)?;
    let id = s.id();
    if s.kind() != Kind::Tcp {
        if len > 65535 {
            return Err(Error::TOO_BIG);
        }
        // One datagram, buffered whole (its size, fallibly), after the path said it fits:
        // TOO_BIG never turns into NO_MEMORY.
        if len > PIECE {
            let limit = with(|st, _| st.datagram_limit(id, to))?.map_err(map_err)?;
            if len > limit {
                return Err(Error::TOO_BIG);
            }
        }
        let mut tmp = buffer(len)?;
        copy_from_user(&mut tmp, buf)?;
        let sent = blocking(
            &s,
            h,
            signals::WRITABLE | signals::PEER_CLOSED,
            dl,
            |st, now| match to {
                Some(a) => st.send_to(id, &tmp, a, now),
                None => st.send(id, &tmp, now),
            },
        )?;
        return Ok(sent as u64);
    }
    if to.is_some() {
        return Err(Error::INVALID); // no addressed sends on a stream
    }
    // A stream: up to `CHUNK` bytes, a page at a time; blocking only until the first piece
    // is (partly) taken, then as much as fits now (a short write is allowed).
    let want = len.min(CHUNK);
    let mut page = buffer(want.min(PIECE))?;
    let first = page.len();
    copy_from_user(&mut page[..first], buf)?;
    let mut done = blocking(
        &s,
        h,
        signals::WRITABLE | signals::PEER_CLOSED,
        dl,
        |st, now| st.send(id, &page[..first], now),
    )?;
    // The next pieces only queue bytes; one full step at the end sends them.
    let mut deferred = false;
    while done < want && done % PIECE == 0 {
        let k = (want - done).min(PIECE);
        if copy_from_user(&mut page[..k], buf + done).is_err() {
            break; // what was queued counts; the next call reports the fault
        }
        deferred = true;
        match net::with_deferred(|st, now| st.send(id, &page[..k], now)).ok_or(Error::NET_DOWN)? {
            Ok(n) => {
                done += n;
                if n < k {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    if deferred {
        with(|_, _| ())?;
    }
    Ok(done as u64)
}

fn recv(h: u32, buf: u64, len: u64, info: Option<u64>, flags: u64, dl: u64) -> SysResult {
    if flags != 0 {
        return Err(Error::INVALID);
    }
    let (buf, len) = (buf as usize, len as usize);
    check_range(buf, len)?;
    let info = info.filter(|&p| p != 0);
    if let Some(p) = info {
        check_range(p as usize, core::mem::size_of::<DatagramInfo>())?;
    }
    let s = socket(h, rights::READ)?;
    let id = s.id();
    let dgram = s.kind() != Kind::Tcp;
    if info.is_some() && !dgram {
        return Err(Error::INVALID);
    }
    if dgram {
        // The datagram's own buffer comes out of the queue: no copy, nothing to allocate.
        let (data, m) = blocking(
            &s,
            h,
            signals::READABLE | signals::PEER_CLOSED,
            dl,
            |st, _| st.recv_datagram(id),
        )?;
        let n = data.len().min(len);
        copy_to_user(buf, &data[..n])?;
        if let Some(p) = info {
            let di = DatagramInfo {
                from: to_sockaddr(m.from),
                len: m.len as u32,
                ttl: m.ttl,
                flags: if n < m.len { nabi::DGRAM_TRUNCATED } else { 0 },
                _pad: [0; 2],
            };
            write_user(p as usize, &di)?;
        }
        return Ok(n as u64);
    }
    // A stream: up to `CHUNK` bytes, a page at a time; blocking until there is data, then
    // whatever else is there now.
    let want = len.min(CHUNK);
    let mut page = buffer(want.min(PIECE))?;
    let first = page.len();
    let n = blocking(
        &s,
        h,
        signals::READABLE | signals::PEER_CLOSED,
        dl,
        |st, _| st.recv(id, &mut page[..first]),
    )?;
    copy_to_user(buf, &page[..n])?;
    let mut done = n;
    // The next pieces only take bytes; one full step at the end announces the window.
    let mut deferred = false;
    while done < want && n == first && done % PIECE == 0 {
        let k = (want - done).min(PIECE);
        deferred = true;
        // End of stream or an error after data: this call returns the data, the next one
        // reports them (they stay pending in the stack).
        let m = match net::with_deferred(|st, _| st.recv(id, &mut page[..k])) {
            Some(Ok(m)) if m > 0 => m,
            _ => break,
        };
        if let Err(e) = copy_to_user(buf + done, &page[..m]) {
            with(|_, _| ())?;
            return Err(e);
        }
        done += m;
        if m < k {
            break;
        }
    }
    if deferred {
        with(|_, _| ())?;
    }
    Ok(done as u64)
}

fn shutdown(h: u32, how: u64) -> SysResult {
    let how = match u32::try_from(how).map_err(|_| Error::INVALID)? {
        nabi::SHUT_READ => Shutdown::Read,
        nabi::SHUT_WRITE => Shutdown::Write,
        nabi::SHUT_BOTH => Shutdown::Both,
        _ => return Err(Error::INVALID),
    };
    let s = socket(h, rights::WRITE)?;
    with(|st, _| st.shutdown(s.id(), how))?.map_err(map_err)?;
    Ok(0)
}

pub fn tcp_state(s: tcp::State) -> u32 {
    use tcp::State as T;
    match s {
        T::Closed => nabi::TCP_CLOSED,
        T::Listen => nabi::TCP_LISTEN,
        T::SynSent => nabi::TCP_SYN_SENT,
        T::SynReceived => nabi::TCP_SYN_RECEIVED,
        T::Established => nabi::TCP_ESTABLISHED,
        T::FinWait1 => nabi::TCP_FIN_WAIT1,
        T::FinWait2 => nabi::TCP_FIN_WAIT2,
        T::CloseWait => nabi::TCP_CLOSE_WAIT,
        T::Closing => nabi::TCP_CLOSING,
        T::LastAck => nabi::TCP_LAST_ACK,
        T::TimeWait => nabi::TCP_TIME_WAIT,
    }
}

fn socket_info(h: u32, out: u64, len: u64) -> SysResult {
    if (len as usize) < core::mem::size_of::<SocketInfo>() {
        return Err(Error::BUFFER_TOO_SMALL);
    }
    let s = socket(h, 0)?;
    let i = with(|st, _| st.socket_info(s.id()))?.map_err(map_err)?;
    let si = SocketInfo {
        kind: match i.kind {
            Some(Kind::Tcp) => nabi::KIND_STREAM,
            Some(Kind::Udp) => nabi::KIND_DGRAM,
            _ => nabi::KIND_PING,
        },
        state: i.tcp_state.map_or(0, tcp_state),
        local: to_sockaddr(i.local),
        peer: i.remote.map_or(SockAddr::default(), to_sockaddr),
        recv_queued: i.recv_queued as u32,
        send_queued: i.send_queued as u32,
        error: i.error.map_or(0, |e| map_err(e).0 as u32),
        flags: 0,
        mss: i.mss,
        cwnd: i.cwnd,
        srtt_ns: i.srtt_ns,
        rto_ns: i.rto_ns,
        retransmits: i.retransmits,
    };
    write_user(out as usize, &si)?;
    Ok(core::mem::size_of::<SocketInfo>() as u64)
}

/// The interface state for `NET_INFO` (also used by self-tests).
pub fn info() -> NetInfo {
    let mut ni = NetInfo::default();
    let Some(n) = net::get() else { return ni };
    let Some(i) = net::with(|st, _| st.info()) else {
        return ni;
    };
    let now = crate::time::now_ns();
    if n.disabled() {
        ni.flags |= nabi::FLAG_DISABLED;
    }
    if i.present {
        ni.flags |= nabi::FLAG_PRESENT;
        ni.mac[..6].copy_from_slice(&i.mac.0);
    }
    if i.present && i.link_up {
        ni.flags |= nabi::FLAG_LINK_UP;
    }
    if let Some((a, p)) = i.addr {
        ni.flags |= nabi::FLAG_CONFIGURED;
        ni.addr = SockAddr::v4(a.0, 0);
        ni.prefix = p as u32;
        ni.configured_ns = n.configured_at();
    }
    if let Some(g) = i.gateway {
        ni.gateway = SockAddr::v4(g.0, 0);
    }
    for (slot, d) in ni.dns.iter_mut().zip(i.dns) {
        if let Some(d) = d {
            *slot = SockAddr::v4(d.0, 53);
        }
    }
    if let Some(s) = i.dhcp {
        use vibe_net::dhcp::State as D;
        ni.flags |= nabi::FLAG_DHCP;
        ni.dhcp_state = match s {
            D::Init | D::Selecting => nabi::DHCP_SELECTING,
            D::Requesting => nabi::DHCP_REQUESTING,
            D::Bound => nabi::DHCP_BOUND,
            D::Renewing => nabi::DHCP_RENEWING,
            D::Rebinding => nabi::DHCP_REBINDING,
            D::Stopped => nabi::DHCP_OFF,
        };
        if let Some(l) = i.lease {
            ni.lease_secs = l.lease_secs;
            ni.lease_remaining_ns = l.expires_at.saturating_sub(now);
        }
    }
    ni.mtu = i.mtu as u32;
    let c = i.counters;
    ni.rx_packets = c.rx_frames;
    ni.rx_bytes = c.rx_bytes;
    ni.tx_packets = c.tx_frames;
    ni.tx_bytes = c.tx_bytes;
    ni.rx_dropped =
        c.rx_dropped + c.rx_errors + c.fragments_dropped + n.device().map_or(0, |d| d.rx_dropped());
    ni.tx_dropped = c.tx_dropped;
    ni.sockets = i.sockets as u32;
    ni.tcp_connections = i.tcp_connections as u32;
    ni.buffer_bytes = i.buffer_bytes as u64;
    ni.tcp_retransmits = c.tcp_retransmits;
    ni.generation = n.generation();
    ni
}

fn net_info(out: u64, len: u64, watch: u32) -> SysResult {
    if (len as usize) < core::mem::size_of::<NetInfo>() {
        return Err(Error::BUFFER_TOO_SMALL);
    }
    check_range(out as usize, core::mem::size_of::<NetInfo>())?;
    if watch != 0 {
        // Cleared before the snapshot: a change made after it asserts the signal again.
        proc::current()
            .get::<NetWatch>(watch, rights::READ)?
            .clear();
    }
    write_user(out as usize, &info())?;
    Ok(core::mem::size_of::<NetInfo>() as u64)
}

const WATCH_RIGHTS: u32 = rights::BASIC | rights::READ;

fn net_watch() -> SysResult {
    let p = proc::current();
    if !p.with_handles(|t| t.has_room(1)) {
        return Err(Error::LIMIT);
    }
    p.add_handle(NetWatch::new(), WATCH_RIGHTS).map(u64::from)
}

/// `NET_CONFIGURE` authority: a resource with `MANAGE` (root) or `NET_ADMIN` (the reduced
/// handle given to the Settings app), checked in the usual order (handle, type, rights).
fn require_net_admin(res: u32) -> KResult<()> {
    let (is_resource, r) = proc::current().with_handles(|t| {
        t.get(res).map(|e| {
            (
                crate::object::downcast_ref::<Resource>(&e.obj).is_some(),
                e.rights,
            )
        })
    })?;
    if !is_resource {
        return Err(Error::WRONG_TYPE);
    }
    if r & (rights::MANAGE | rights::NET_ADMIN) == 0 {
        return Err(Error::ACCESS);
    }
    Ok(())
}

fn net_ifaces(out: u64, cap: u64, watch: u32) -> SysResult {
    let cap = usize::try_from(cap).map_err(|_| Error::INVALID)?;
    let rec = core::mem::size_of::<NetIfaceInfo>();
    check_range(out as usize, cap.checked_mul(rec).ok_or(Error::FAULT)?)?;
    if watch != 0 {
        // Cleared before the snapshot: a change made after it asserts the signal again.
        proc::current()
            .get::<NetWatch>(watch, rights::READ)?
            .clear();
    }
    let Some(n) = net::get() else {
        return Ok(0);
    };
    let snaps = n.iface_snapshots();
    let k = snaps.len().min(cap);
    if k > 0 {
        copy_to_user(out as usize, crate::proc::usercopy::slice_bytes(&snaps[..k]))?;
    }
    Ok(snaps.len() as u64)
}

fn net_configure(res: u32, cfg: u64, len: u64) -> SysResult {
    configure_target(res, IfaceId::PRIMARY, cfg, len, Error::NET_DOWN)
}

fn net_configure_iface(res: u32, iface_id: u64, cfg: u64, len: u64) -> SysResult {
    require_net_admin(res)?;
    let id = u8::try_from(iface_id)
        .ok()
        .filter(|&v| (v as usize) < vibe_net::MAX_IFACES)
        .map(IfaceId)
        .ok_or(Error::NOT_FOUND)?;
    configure_target(res, id, cfg, len, Error::NOT_FOUND)
}

fn configure_target(
    res: u32,
    id: IfaceId,
    cfg: u64,
    len: u64,
    missing_err: Error,
) -> SysResult {
    require_net_admin(res)?;
    if (len as usize) < core::mem::size_of::<NetConfig>() {
        return Err(Error::INVALID);
    }
    let c: NetConfig = read_user(cfg as usize)?;
    let n = net::get().ok_or(Error::NET_DOWN)?;
    if !n.has_iface(id) {
        return Err(missing_err);
    }
    let opt = |s: &SockAddr| -> KResult<Option<Ipv4Addr>> {
        if s.family == 0 {
            Ok(None)
        } else {
            Ok(Some(from_sockaddr(s)?.ip.v4()))
        }
    };
    match c.op {
        nabi::CONFIG_DHCP => {
            with(|st, now| st.start_dhcp_on(id, now))?.map_err(map_err)?;
        }
        nabi::CONFIG_STATIC => {
            let addr = opt(&c.addr)?.map(|a| (a, c.prefix.min(255) as u8));
            let gw = opt(&c.gateway)?;
            let mut dns = alloc::vec::Vec::new();
            for d in &c.dns {
                if let Some(a) = opt(d)? {
                    dns.push(a);
                }
            }
            with(|st, _| st.configure_static_on(id, addr, gw, &dns))?.map_err(map_err)?;
        }
        nabi::CONFIG_LINK_DOWN | nabi::CONFIG_LINK_UP => {
            if !n.set_admin_down_on(id, c.op == nabi::CONFIG_LINK_DOWN) {
                return Err(missing_err);
            }
        }
        nabi::CONFIG_METRIC => {
            with(|st, _| st.set_metric(id, c.prefix))?.map_err(map_err)?;
        }
        _ => return Err(Error::INVALID),
    }
    net::kick();
    Ok(0)
}

fn net_sockets(out: u64, cap: u64) -> SysResult {
    let cap = usize::try_from(cap).map_err(|_| Error::INVALID)?;
    let rec = core::mem::size_of::<NetSocket>();
    check_range(out as usize, cap.checked_mul(rec).ok_or(Error::FAULT)?)?;
    let n = net::get().ok_or(Error::NET_DOWN)?;
    let owners = n.owners();
    // A page of records at a time (a thousand sockets would need a block of over 100 KiB),
    // the stack locked only while a batch is taken.
    let per = (PIECE / rec).min(PIECE / core::mem::size_of::<vibe_net::SocketSummary>());
    let mut batch = alloc::vec::Vec::new();
    batch.try_reserve_exact(per).map_err(|_| Error::NO_MEMORY)?;
    let mut recs: alloc::vec::Vec<NetSocket> = alloc::vec::Vec::new();
    recs.try_reserve_exact(per).map_err(|_| Error::NO_MEMORY)?;
    let (mut from, mut total) = (Some(0), 0);
    while let Some(f) = from {
        batch.clear();
        let now;
        (from, now) = with(|st, now| (st.sockets_from(f, per, &mut batch), now))?;
        if batch.is_empty() && from.is_some() {
            return Err(Error::NO_MEMORY);
        }
        recs.clear();
        for s in batch.iter() {
            if total + recs.len() >= cap {
                break;
            }
            let mut flags = 0;
            if !s.open && !s.unaccepted {
                flags |= nabi::SOCK_ORPHAN;
            }
            if s.unaccepted {
                flags |= nabi::SOCK_UNACCEPTED;
            }
            recs.push(NetSocket {
                id: s.id.0,
                kind: match s.kind {
                    Kind::Tcp => nabi::KIND_STREAM,
                    Kind::Udp => nabi::KIND_DGRAM,
                    Kind::Ping => nabi::KIND_PING,
                },
                state: s.tcp_state.map_or(0, tcp_state),
                flags,
                local: to_sockaddr(s.local),
                peer: s.remote.map_or(SockAddr::default(), to_sockaddr),
                recv_queued: s.recv_queued as u32,
                send_queued: s.send_queued as u32,
                buffer_bytes: s.buffer_bytes as u32,
                pid: owners.get(&s.id.0).copied().unwrap_or(0) as u32,
                age_ns: now.saturating_sub(s.created),
                timer_ns: s.deadline.map_or(0, |d| d.saturating_sub(now).max(1)),
            });
        }
        copy_to_user(
            out as usize + total.min(cap) * rec,
            crate::proc::usercopy::slice_bytes(&recs),
        )?;
        total += batch.len();
    }
    Ok(total as u64)
}
