//! init's side of service control: runs the SSH server, restarts it after crashes, applies
//! settings on request, and keeps its clients informed. Event-driven and never blocking: the
//! owner puts [`Manager::wait_items`] into its one wait set (with [`Manager::deadline`]),
//! then calls [`Manager::service`] after every wake-up. `/bin/tests` runs the same code with
//! fake programs (`tests child:fakesshd`), so the guest tests exercise what init runs.
//!
//! ## What one call of [`Manager::service`] does, and its bounds
//!
//! * a restart that is due: one spawn;
//! * the connector: at most [`CONNECTS_PER_TURN`] connect messages; at most [`MAX_CLIENTS`]
//!   clients, a connect beyond that (or malformed) has its channel closed;
//! * sshd's status channel: at most [`REPORTS_PER_TURN`] reports, each range-checked; more
//!   than [`REPORT_BUDGET`] in one second, or [`REPORT_GARBAGE`] malformed ones, and the
//!   channel is closed for that run (one log line); the state then follows the process alone;
//! * a start that has not reported within [`START_LIMIT`] (a server that never says Ready,
//!   or a program that ignores `--report` and keeps the channel open): counted as settled,
//!   shown as running without a port, so a reload can stop it;
//! * sshd's exit, if it has exited: the phase, a restart deadline;
//! * each client: at most [`MESSAGES_PER_TURN`] messages. A client is dropped for its own
//!   behaviour ([`CLIENT_STRIKES`] malformed messages, its queue still full [`CLIENT_STALL`]
//!   after a snapshot could not be delivered, its end closed) or when init cannot write to
//!   it otherwise (`LIMIT`: init's share of unread channel bytes exhausted, or any other
//!   write error) or cannot wait on its handle ([`Manager::repair`]);
//! * reloads: folded, at most one stop/start in flight (a reload asked while sshd starts or
//!   stops is applied once, after it has settled; one asked during a stop is the start that
//!   follows the stop);
//! * snapshots: one write per client whose view is out of date; a full queue keeps the newest
//!   state for when the client reads (`WRITABLE` is waited on only then). What waits in a
//!   client's queue is bounded by the channel's queue (64 snapshots): the newest is last.
//!
//! Every wait item it adds is cleared by that work (or bounded and progressing), so the
//! owner's loop never spins: a connector that cannot be read (an error other than
//! `SHOULD_WAIT`, e.g. init's handle table full) is left alone for a minute (one log line
//! each time), then read again.

use alloc::string::String;
use alloc::vec::Vec;

use vibe_abi::{WaitItem, obj, rights, signals};

use super::{BootArg, CAP_RIGHTS, CONNECT_MAGIC, Phase, RELOAD_SSHD, Report, SshdState, reason};
use crate::channel::Channel;
use crate::error::{Error, Result};
use crate::handle::{AsHandle, Handle, wait_item};
use crate::println;
use crate::process::{Command, Process};
use crate::time::{Duration, Instant};

pub const MAX_CLIENTS: usize = 8;
pub const CONNECTS_PER_TURN: usize = 4;
pub const MESSAGES_PER_TURN: usize = 8;
pub const CLIENT_STRIKES: u32 = 8;
pub const CLIENT_STALL: Duration = Duration::from_secs(30);
/// A start that has not reported Ready (or a refusal) by then counts as settled.
pub const START_LIMIT: Duration = Duration::from_secs(15);
/// How long the connector is left alone after a read error other than `SHOULD_WAIT`.
const CONNECTOR_PAUSE: Duration = Duration::from_secs(60);
/// At most one "refused a client" line per this interval.
const REFUSED_LOG_INTERVAL: Duration = Duration::from_secs(60);
pub const REPORTS_PER_TURN: usize = 8;
pub const REPORT_BUDGET: u32 = 64;
pub const REPORT_GARBAGE: u32 = 4;
/// Crash restarts before giving up; a run this long resets the count.
pub const MAX_RESTARTS: u32 = 5;
pub const HEALTHY: Duration = Duration::from_secs(600);

/// sshd's clean refusals: not restarted.
const EXIT_DISABLED: i64 = 0;
const EXIT_CONFIG: i64 = 2;
const EXIT_REFUSED: i64 = 3;

/// The program run as the server: `path args... --report [--boot VALUE]`.
pub struct Program {
    pub path: String,
    pub args: Vec<String>,
    /// The `sshd=` boot argument, passed on as `--boot VALUE`.
    pub boot: Option<String>,
}

struct Run {
    proc: Process,
    /// sshd's reports (`None`: none asked, closed by sshd, or closed for flooding).
    status: Option<Channel>,
    /// Listening, refused, or no reports to wait for: a reload may stop it now.
    settled: bool,
    /// Killed to apply settings: its exit is not a crash.
    killing: bool,
    window: Instant,
    in_window: u32,
    garbage: u32,
    failure: (u8, u32),
}

struct Client {
    ch: Channel,
    /// Has not received the current state yet.
    dirty: bool,
    /// When a snapshot first found its queue full.
    full_since: Option<Instant>,
    strikes: u32,
}

pub struct Manager {
    connector: Channel,
    /// Not read until then after an error other than `SHOULD_WAIT` (see the module docs).
    connector_paused: Option<Instant>,
    cap: Handle,
    clients: Vec<Client>,
    program: Program,
    run: Option<Run>,
    state: SshdState,
    restarts: u32,
    started: Instant,
    restart_at: Option<Instant>,
    reload: bool,
    pending_reload: bool,
    starts: u32,
    start_limit: Duration,
    client_stall: Duration,
    refused_logged: Option<Instant>,
    buf: Vec<u8>,
    handles: Vec<Handle>,
}

impl Manager {
    /// A manager for `program`, with its capability channel. Nothing runs until
    /// [`Manager::start`] or a reload.
    pub fn new(program: Program) -> Result<Manager> {
        let (connector, cap) = Channel::create()?;
        let cap = cap
            .into_handle()
            .duplicate(rights::DUPLICATE | CAP_RIGHTS)?;
        let m = Manager {
            connector,
            connector_paused: None,
            cap,
            clients: Vec::new(),
            run: None,
            state: SshdState {
                boot: BootArg::new(program.boot.as_deref()),
                ..SshdState::default()
            },
            program,
            restarts: 0,
            started: Instant::now(),
            restart_at: None,
            reload: false,
            pending_reload: false,
            starts: 0,
            start_limit: START_LIMIT,
            client_stall: CLIENT_STALL,
            refused_logged: None,
            buf: Vec::new(),
            handles: Vec::new(),
        };
        Ok(m)
    }

    /// Starts the program now (init at boot: when `sshd=` is given or the settings file
    /// exists).
    pub fn start(&mut self) {
        if self.run.is_none() {
            self.spawn();
        }
    }

    /// A capability for a client: a write-only duplicate ([`CAP_RIGHTS`]), plus `DUPLICATE`
    /// when `extra` asks (the compositor, which hands out its own duplicates).
    pub fn capability(&self, extra: u32) -> Result<Handle> {
        self.cap.duplicate(CAP_RIGHTS | (extra & rights::DUPLICATE))
    }

    pub fn state(&self) -> &SshdState {
        &self.state
    }

    pub fn clients(&self) -> usize {
        self.clients.len()
    }

    /// Shorter limits for tests: [`START_LIMIT`] and [`CLIENT_STALL`]. init never calls it.
    #[doc(hidden)]
    pub fn set_limits(&mut self, start: Duration, stall: Duration) {
        self.start_limit = start;
        self.client_stall = stall;
    }

    /// Whether the current run's status channel is still read (tests: cut-offs).
    pub fn status_open(&self) -> bool {
        self.run.as_ref().is_some_and(|r| r.status.is_some())
    }

    /// Programs started so far (tests: folded reloads).
    pub fn starts(&self) -> u32 {
        self.starts
    }

    /// Kills the program and waits for it (tests; blocking).
    pub fn shutdown(&mut self) {
        if let Some(r) = self.run.take() {
            let _ = r.proc.kill();
            let _ = r.proc.wait();
        }
        self.restart_at = None;
        self.state.phase = Phase::Off;
    }

    /// The server's pid while it runs.
    pub fn pid(&self) -> Option<u64> {
        self.run.as_ref().map(|r| r.proc.pid())
    }

    /// Adds what to wait for (all cleared or progressed by [`Manager::service`]).
    pub fn wait_items(&self, items: &mut Vec<WaitItem>) {
        if self.connector_paused.is_none() {
            items.push(wait_item(&self.connector, signals::READABLE));
        }
        if let Some(r) = &self.run {
            items.push(wait_item(&r.proc, signals::TERMINATED));
            if let Some(s) = &r.status {
                items.push(wait_item(s, signals::READABLE | signals::PEER_CLOSED));
            }
        }
        for c in &self.clients {
            let mut s = signals::READABLE | signals::PEER_CLOSED;
            if c.dirty {
                s |= signals::WRITABLE;
            }
            items.push(wait_item(&c.ch, s));
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        let stall = self
            .clients
            .iter()
            .filter_map(|c| c.full_since.map(|t| t + self.client_stall))
            .min();
        let start = self
            .run
            .as_ref()
            .filter(|r| !r.settled && !r.killing)
            .map(|_| self.started + self.start_limit);
        [self.restart_at, stall, start, self.connector_paused]
            .into_iter()
            .flatten()
            .min()
    }

    /// Does whatever is due (see the module docs for the bounds).
    pub fn service(&mut self) {
        let before = self.state;
        if let Some(t) = self.restart_at
            && Instant::now() >= t
        {
            self.restart_at = None;
            self.spawn();
        }
        self.accept();
        self.read_reports();
        // Before the exit: a reload read together with a stopped server's exit is the start
        // that follows the stop.
        self.read_clients();
        self.check_start_limit();
        self.check_exit();
        if core::mem::take(&mut self.reload) {
            self.apply_reload();
        }
        if self.state != before {
            self.state.seq = self.state.seq.wrapping_add(1);
            for c in &mut self.clients {
                c.dirty = true;
            }
        }
        self.flush();
    }

    /// After a failed wait: drops whatever handle cannot be waited on (each tested alone,
    /// without blocking) so the owner's loop cannot spin on it.
    pub fn repair(&mut self) {
        let bad = |h: &Handle| {
            let mut it = [wait_item(h, signals::READABLE)];
            !matches!(
                crate::handle::wait_many(&mut it, Some(Instant::from_nanos(0))),
                Ok(_) | Err(Error::TIMED_OUT)
            )
        };
        self.clients.retain(|c| !bad(c.ch.as_handle()));
        if let Some(r) = &mut self.run {
            if r.status.as_ref().is_some_and(|s| bad(s.as_handle())) {
                r.status = None;
                r.settled = true;
            }
            if bad(r.proc.as_handle()) {
                // Never forget a server that may still run (it would hold its port).
                let _ = r.proc.kill();
                println!("init: lost track of {}; killed it", self.program.path);
                self.run = None;
                self.state.phase = Phase::Off;
            }
        }
    }

    fn spawn(&mut self) {
        let status = Channel::create().ok().and_then(|(mine, theirs)| {
            let h = theirs.into_handle().duplicate(CAP_RIGHTS).ok()?;
            Some((mine, h))
        });
        let mut cmd =
            Command::new(&self.program.path).args(self.program.args.iter().map(|s| s.as_str()));
        let mut status_mine = None;
        if let Some((mine, theirs)) = status {
            cmd = cmd.arg("--report").handle(theirs);
            status_mine = Some(mine);
        }
        if let Some(v) = &self.program.boot {
            cmd = cmd.arg("--boot").arg(v);
        }
        self.started = Instant::now();
        self.starts += 1;
        match cmd.spawn() {
            Ok(proc) => {
                let settled = status_mine.is_none();
                self.run = Some(Run {
                    proc,
                    status: status_mine,
                    settled,
                    killing: false,
                    window: Instant::now(),
                    in_window: 0,
                    garbage: 0,
                    failure: (reason::NONE, 0),
                });
                self.state.phase = if settled {
                    Phase::Running
                } else {
                    Phase::Starting
                };
                self.state.port = 0;
                self.state.conns = 0;
                self.state.retry_secs = 0;
                self.state.host_key = None;
            }
            Err(e) => {
                println!("init: cannot start {}: {:?}", self.program.path, e);
                self.run = None;
                self.state.phase = Phase::Unavailable;
            }
        }
    }

    fn accept(&mut self) {
        match self.connector_paused {
            Some(t) if Instant::now() < t => return,
            Some(_) => self.connector_paused = None,
            None => {}
        }
        for _ in 0..CONNECTS_PER_TURN {
            match self.connector.read(&mut self.buf, &mut self.handles) {
                Ok(()) => {}
                Err(Error::SHOULD_WAIT) => break,
                Err(e) => {
                    // The message stays queued (READABLE stays set): pause rather than spin.
                    println!(
                        "init: service control: cannot read connects ({:?}); retrying in a minute",
                        e
                    );
                    self.connector_paused = Some(Instant::after(CONNECTOR_PAUSE));
                    break;
                }
            }
            // Dropping refused handles closes them: the client sees PEER_CLOSED.
            let mut hs = core::mem::take(&mut self.handles);
            let ok = self.buf == CONNECT_MAGIC[..]
                && hs.len() == 1
                && hs[0].info().is_ok_and(|i| {
                    let need = rights::READ | rights::WRITE | rights::WAIT;
                    i.obj_type == obj::CHANNEL && i.rights & need == need
                });
            if ok && self.clients.len() < MAX_CLIENTS {
                let h = hs.pop().unwrap();
                self.clients.push(Client {
                    ch: Channel::from_handle(h),
                    dirty: true,
                    full_since: None,
                    strikes: 0,
                });
            } else if ok
                && self
                    .refused_logged
                    .is_none_or(|t| t.elapsed() >= REFUSED_LOG_INTERVAL)
            {
                self.refused_logged = Some(Instant::now());
                println!(
                    "init: service control: {} clients already, refusing more",
                    MAX_CLIENTS
                );
            }
        }
        self.buf = Vec::new();
    }

    fn read_reports(&mut self) {
        let Some(r) = &mut self.run else { return };
        let mut close = None;
        if let Some(st) = &r.status {
            for _ in 0..REPORTS_PER_TURN {
                match st.read(&mut self.buf, &mut self.handles) {
                    Ok(()) => {}
                    Err(Error::SHOULD_WAIT) => break,
                    Err(_) => {
                        // sshd closed it: it is exiting (the exit says how).
                        close = Some(None);
                        break;
                    }
                }
                self.handles.clear();
                let now = Instant::now();
                if now - r.window >= Duration::from_secs(1) {
                    r.window = now;
                    r.in_window = 0;
                }
                r.in_window += 1;
                if r.in_window > REPORT_BUDGET {
                    close = Some(Some("floods it"));
                    break;
                }
                match Report::decode(&self.buf) {
                    Some(Report::Ready(port)) => {
                        r.settled = true;
                        if !r.killing {
                            self.state.phase = Phase::Running;
                            self.state.port = port;
                        }
                    }
                    Some(Report::Failed(why, arg)) => r.failure = (why, arg),
                    Some(Report::Conns(n)) => self.state.conns = n,
                    Some(Report::HostKey(k)) => {
                        if !r.killing {
                            self.state.host_key = Some(k);
                        }
                    }
                    None => {
                        r.garbage += 1;
                        if r.garbage >= REPORT_GARBAGE {
                            close = Some(Some("sends malformed reports"));
                            break;
                        }
                    }
                }
            }
        }
        self.buf = Vec::new();
        if let Some(why) = close {
            if let Some(why) = why.as_ref() {
                println!(
                    "init: sshd's status channel {}: closed; following the process only",
                    why
                );
            }
            r.status = None;
            r.settled = true;
            if why.is_some() && self.state.phase == Phase::Starting {
                // Closed by us: it runs, its port not reported.
                self.state.phase = Phase::Running;
            }
        }
        if r.settled && self.pending_reload && !r.killing {
            self.pending_reload = false;
            self.reload = true;
        }
    }

    /// A start that has not reported in time counts as settled (see the module docs).
    fn check_start_limit(&mut self) {
        let Some(r) = &mut self.run else { return };
        if r.settled || r.killing || self.started.elapsed() < self.start_limit {
            return;
        }
        println!(
            "init: {} has not reported in {} s; counted as started",
            self.program.path,
            self.start_limit.as_secs()
        );
        r.settled = true;
        if self.state.phase == Phase::Starting {
            self.state.phase = Phase::Running;
        }
        if core::mem::take(&mut self.pending_reload) {
            self.reload = true;
        }
    }

    fn check_exit(&mut self) {
        let Some(r) = &self.run else { return };
        let code = match r.proc.try_wait() {
            Ok(Some(c)) => c,
            Ok(None) => return,
            Err(_) => 0,
        };
        let r = self.run.take().unwrap();
        self.state.port = 0;
        self.state.conns = 0;
        self.state.host_key = None;
        if r.killing {
            // This start reads the settings as they are now: it is the reload asked during
            // the stop too.
            self.pending_reload = false;
            self.reload = false;
            self.spawn();
            return;
        }
        self.state.exit_code = code as i32;
        match code {
            EXIT_DISABLED => self.state.phase = Phase::Off,
            EXIT_CONFIG | EXIT_REFUSED => {
                self.state.phase = Phase::Failed;
                // No report (none asked, or a closed channel): the exit code alone.
                (self.state.reason, self.state.reason_arg) = r.failure;
            }
            _ => {
                if self.started.elapsed() >= HEALTHY {
                    self.restarts = 0;
                }
                if self.restarts >= MAX_RESTARTS {
                    println!(
                        "init: {} exited with {}; giving up after {} restarts",
                        self.program.path, code, self.restarts
                    );
                    self.state.phase = Phase::GaveUp;
                } else {
                    let delay = 1u32 << self.restarts;
                    self.restarts += 1;
                    println!(
                        "init: {} exited with {}, restarting in {} s",
                        self.program.path, code, delay
                    );
                    self.restart_at = Some(Instant::after(Duration::from_secs(delay as u64)));
                    self.state.phase = Phase::Restarting;
                    self.state.retry_secs = delay;
                }
                self.state.restarts = self.restarts;
            }
        }
        if self.state.phase != Phase::Failed {
            self.state.reason = reason::NONE;
            self.state.reason_arg = 0;
        }
        if core::mem::take(&mut self.pending_reload) {
            self.reload = true;
        }
    }

    fn read_clients(&mut self) {
        let mut i = 0;
        while i < self.clients.len() {
            let mut drop_it = false;
            for _ in 0..MESSAGES_PER_TURN {
                let c = &mut self.clients[i];
                match c.ch.read(&mut self.buf, &mut self.handles) {
                    Ok(()) => {
                        if self.buf.len() == 1 && self.handles.is_empty() {
                            if self.buf[0] == RELOAD_SSHD {
                                self.reload = true;
                            }
                            // Unknown operations are ignored (a newer client).
                        } else {
                            c.strikes += 1;
                            if c.strikes >= CLIENT_STRIKES {
                                println!(
                                    "init: service control: a client sent malformed messages; disconnected"
                                );
                                drop_it = true;
                            }
                        }
                        self.handles.clear();
                        if drop_it {
                            break;
                        }
                    }
                    Err(Error::SHOULD_WAIT) => break,
                    Err(_) => {
                        drop_it = true;
                        break;
                    }
                }
            }
            if drop_it {
                self.clients.swap_remove(i);
            } else {
                i += 1;
            }
        }
        self.buf = Vec::new();
    }

    fn apply_reload(&mut self) {
        self.restarts = 0;
        self.state.restarts = 0;
        self.restart_at = None;
        match &mut self.run {
            Some(r) if r.killing || !r.settled => self.pending_reload = true,
            Some(r) => match r.proc.kill() {
                Ok(()) => {
                    r.killing = true;
                    self.state.phase = Phase::Stopping;
                }
                Err(e) => println!("init: cannot stop {}: {:?}", self.program.path, e),
            },
            None => self.spawn(),
        }
    }

    fn flush(&mut self) {
        let snap = self.state.encode();
        let now = Instant::now();
        let stall = self.client_stall;
        self.clients.retain_mut(|c| {
            if c.dirty {
                match c.ch.write(&snap, &mut Vec::new()) {
                    Ok(()) => {
                        c.dirty = false;
                        c.full_since = None;
                    }
                    Err(Error::SHOULD_WAIT) => {
                        let since = *c.full_since.get_or_insert(now);
                        if now - since >= stall {
                            println!(
                                "init: service control: a client stopped reading; disconnected"
                            );
                            return false;
                        }
                    }
                    Err(_) => return false,
                }
            }
            true
        });
    }
}
