//! Service control: asking init to apply a service's settings now, and learning its state.
//! Today the one managed service is the SSH server (`/bin/sshd`).
//!
//! ## Authority: the capability channel
//!
//! init creates one channel, the *connector*, and keeps its read end. Holding a write end
//! is the whole authority: a duplicate with exactly [`CAP_RIGHTS`] (`TRANSFER | WRITE |
//! WAIT`: no `READ`, so a holder cannot see other clients' connections, no `DUPLICATE`)
//! goes to the desktop session (the compositor, which passes it on only to `apps.conf`
//! entries flagged `services`, i.e. Settings) and, in test boots, to `/bin/tests`. sshd, the
//! programs it starts, the console shell and every other app never get one.
//!
//! What it does *not* protect: any program can write `/data/etc/sshd.conf` and
//! `/data/etc/ssh/authorized_keys` (vibeOS has no permission bits yet), and such a change
//! applies at the next boot (keys: at the next connection). The capability only gates
//! applying settings *now* (restarting the server) and watching its state.
//!
//! **Finding it** ([`take_startup`]): the first startup handle that is a channel whose
//! rights are exactly [`CAP_RIGHTS`]. Stream handles (0 = input, 1 = output) and tty control
//! channels always carry `READ`, so they never match; handles 0 and 1 are not even looked at
//! when either is a `READ`-capable channel (a program started with streams), and the
//! declared error stream ([`crate::process::take_stderr`]) never is.
//!
//! ## Protocol
//!
//! * Connect ([`Client::connect`]): the client creates a channel pair and writes one message
//!   on the capability: [`CONNECT_MAGIC`] and one handle, its peer's end. init answers on
//!   that channel with a state snapshot at once and again after every change. A client that
//!   sees `PEER_CLOSED`, or no snapshot within a moment (callers choose the deadline; the
//!   Settings page uses 2 s in its event loop), is not managed here (init full, or no init
//!   service at all).
//! * Client → init: one byte, the operation ([`RELOAD_SSHD`]). Each operation names what it
//!   does, so a later service never changes the meaning of an existing one. Unknown
//!   operations are ignored; other messages count against the client.
//! * init → client: [`SshdState`] ([`STATE_LEN`] bytes), a full snapshot: the latest one
//!   read is the truth ([`Client::latest`]). Snapshots are coalesced per client: what can
//!   wait in a client's queue is bounded by the channel's queue (64), the newest last, and
//!   a client that does not read gets the newest state when it reads again.
//! * sshd → init ([`Reporter`], `sshd --report`: startup handle 0 is a write-only status
//!   channel): [`Report`]s of [`REPORT_LEN`] bytes, only numbers and fixed codes, so nothing
//!   sshd sends can put free text on a Settings page. init range-checks every field and
//!   closes a status channel that floods it.
//!
//! The server side, the part of init that runs sshd, is [`manager`].

use alloc::vec::Vec;

use vibe_abi::{obj, rights};

use crate::channel::Channel;
use crate::error::{Error, Result};
use crate::handle::{AsHandle, Handle};

pub mod manager;

/// First bytes of a connect message.
pub const CONNECT_MAGIC: &[u8; 4] = b"VSC1";
/// Rights of the capability handle (and of sshd's status handle): write and wait only.
pub const CAP_RIGHTS: u32 = rights::TRANSFER | rights::WRITE | rights::WAIT;
/// Client → init: re-read `/data/etc/sshd.conf` and the boot argument now: stop sshd if it
/// runs (ending its sessions) and start it again; it exits at once when disabled.
pub const RELOAD_SSHD: u8 = 1;

/// Where the SSH server is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum Phase {
    /// Not running: disabled (sshd exited 0), or never started (no settings file).
    #[default]
    Off = 0,
    /// Started, not listening yet.
    Starting = 1,
    /// Listening on [`SshdState::port`] (0: running, port not reported).
    Running = 2,
    /// Being stopped to apply new settings; it starts again right after.
    Stopping = 3,
    /// Refused to start ([`SshdState::reason`]): bad settings (exit 2) or no entropy source,
    /// host key or port (exit 3). Not restarted.
    Failed = 4,
    /// Crashed or was killed; starts again in [`SshdState::retry_secs`].
    Restarting = 5,
    /// Crashed too often: not restarted until settings are applied again.
    GaveUp = 6,
    /// `/bin/sshd` could not be started at all.
    Unavailable = 7,
}

impl Phase {
    fn from_u8(v: u8) -> Option<Phase> {
        Some(match v {
            0 => Phase::Off,
            1 => Phase::Starting,
            2 => Phase::Running,
            3 => Phase::Stopping,
            4 => Phase::Failed,
            5 => Phase::Restarting,
            6 => Phase::GaveUp,
            7 => Phase::Unavailable,
            _ => return None,
        })
    }
}

/// Why sshd refused to start ([`SshdState::reason`], `reason_arg` in brackets).
pub mod reason {
    pub const NONE: u8 = 0;
    /// `sshd.conf` has an error (the line number).
    pub const CONF_LINE: u8 = 1;
    /// `sshd.conf` is unreadable, too large or not UTF-8.
    pub const CONF_UNREADABLE: u8 = 2;
    /// The `sshd=` boot argument is not `on`, `off` or a port.
    pub const BOOT_ARG: u8 = 3;
    /// No entropy source: host and session keys need random bytes.
    pub const NO_ENTROPY: u8 = 4;
    /// The host key file is corrupt.
    pub const HOST_KEY_CORRUPT: u8 = 5;
    /// The host key file cannot be read.
    pub const HOST_KEY_UNREADABLE: u8 = 6;
    /// The host key cannot be created (`/data` missing or not writable).
    pub const HOST_KEY_WRITE: u8 = 7;
    /// The port is in use (the port).
    pub const PORT_IN_USE: u8 = 8;
    /// Listening failed otherwise (the port).
    pub const LISTEN_FAILED: u8 = 9;
    /// Bad command-line arguments.
    pub const ARGUMENTS: u8 = 10;
    pub const MAX: u8 = 10;

    /// Whether `arg` is in range for `reason` (anything else is replaced by 0).
    pub fn arg_ok(reason: u8, arg: u32) -> bool {
        match reason {
            CONF_LINE => arg <= super::MAX_CONF_LINE,
            PORT_IN_USE | LISTEN_FAILED => arg <= u16::MAX as u32,
            _ => arg == 0,
        }
    }
}

/// Highest line number a settings file of 4 KiB can have.
pub const MAX_CONF_LINE: u32 = 4097;
/// Largest connection count init accepts in a report.
pub const MAX_CONNS: u16 = 1024;

/// The `sshd=` boot argument, as far as it may be shown: up to 16 ASCII letters and digits
/// (`on`, `off`, `2222`); anything else is "present but not shown" (sshd refuses it anyway).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct BootArg {
    pub present: bool,
    len: u8,
    text: [u8; 16],
}

impl BootArg {
    pub const NONE: BootArg = BootArg {
        present: false,
        len: 0,
        text: [0; 16],
    };
    const HIDDEN: u8 = 0xff;

    pub fn new(v: Option<&str>) -> BootArg {
        let Some(v) = v else { return BootArg::NONE };
        let mut b = BootArg {
            present: true,
            len: BootArg::HIDDEN,
            text: [0; 16],
        };
        if v.len() <= 16 && v.bytes().all(|c| c.is_ascii_alphanumeric()) {
            b.len = v.len() as u8;
            b.text[..v.len()].copy_from_slice(v.as_bytes());
        }
        b
    }

    /// The value (`""` for a bare `sshd`), or `None` if absent or not showable.
    pub fn value(&self) -> Option<&str> {
        if !self.present || self.len as usize > 16 {
            return None;
        }
        core::str::from_utf8(&self.text[..self.len as usize]).ok()
    }
}

/// A snapshot of the SSH server's state (init → clients).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct SshdState {
    pub phase: Phase,
    /// The port listened on ([`Phase::Running`]; 0 when not reported).
    pub port: u16,
    /// Authenticated connections (remote sessions) open.
    pub conns: u16,
    /// [`reason`] of the last refusal ([`Phase::Failed`]).
    pub reason: u8,
    pub reason_arg: u32,
    /// Exit code of the last run that ended otherwise than for a reload.
    pub exit_code: i32,
    /// [`Phase::Restarting`]: delay before the next start.
    pub retry_secs: u32,
    /// Restarts after crashes since the last healthy run.
    pub restarts: u32,
    /// Bumped at every change: tells snapshots apart.
    pub seq: u32,
    pub boot: BootArg,
    /// The host public key the running server reported (Ed25519, 32 bytes): the page shows
    /// this one, not the `.pub` file any local program can rewrite.
    pub host_key: Option<[u8; 32]>,
}

pub const STATE_LEN: usize = 84;
const STATE_KIND: u8 = 1;

impl SshdState {
    pub fn encode(&self) -> [u8; STATE_LEN] {
        let mut b = [0u8; STATE_LEN];
        b[0] = STATE_KIND;
        b[1] = self.phase as u8;
        b[2..4].copy_from_slice(&self.port.to_le_bytes());
        b[4..6].copy_from_slice(&self.conns.to_le_bytes());
        b[6] = self.reason;
        b[7] = self.boot.present as u8;
        b[8] = self.boot.len;
        b[12..16].copy_from_slice(&self.exit_code.to_le_bytes());
        b[16..20].copy_from_slice(&self.reason_arg.to_le_bytes());
        b[20..24].copy_from_slice(&self.retry_secs.to_le_bytes());
        b[24..28].copy_from_slice(&self.restarts.to_le_bytes());
        b[28..32].copy_from_slice(&self.seq.to_le_bytes());
        b[32..48].copy_from_slice(&self.boot.text);
        if let Some(k) = &self.host_key {
            b[48] = 1;
            b[52..84].copy_from_slice(k);
        }
        b
    }

    /// `None` for anything that is not a well-formed snapshot.
    pub fn decode(b: &[u8]) -> Option<SshdState> {
        if b.len() != STATE_LEN || b[0] != STATE_KIND || b[7] > 1 || b[48] > 1 {
            return None;
        }
        let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
        let u32_at = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
        let reason = b[6];
        let reason_arg = u32_at(16);
        if reason > reason::MAX || !reason::arg_ok(reason, reason_arg) {
            return None;
        }
        let mut text = [0u8; 16];
        text.copy_from_slice(&b[32..48]);
        let boot = BootArg {
            present: b[7] == 1,
            len: b[8],
            text,
        };
        if boot.len != BootArg::HIDDEN
            && (boot.len > 16
                || !boot.text[..boot.len as usize]
                    .iter()
                    .all(u8::is_ascii_alphanumeric))
        {
            return None;
        }
        Some(SshdState {
            phase: Phase::from_u8(b[1])?,
            port: u16_at(2),
            conns: u16_at(4),
            reason,
            reason_arg,
            exit_code: u32_at(12) as i32,
            retry_secs: u32_at(20),
            restarts: u32_at(24),
            seq: u32_at(28),
            boot,
            host_key: (b[48] == 1).then(|| b[52..84].try_into().unwrap()),
        })
    }
}

/// sshd → init.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Report {
    /// Listening on this port.
    Ready(u16),
    /// About to exit with a refusal: a [`reason`] and its argument.
    Failed(u8, u32),
    /// Authenticated connections now open.
    Conns(u16),
    /// The host public key being served (sent before Ready). Any 32 bytes are a value: the
    /// check is the length.
    HostKey([u8; 32]),
}

/// Length of every report but [`Report::HostKey`] ([`HOST_KEY_REPORT_LEN`]).
pub const REPORT_LEN: usize = 8;
pub const HOST_KEY_REPORT_LEN: usize = 8 + 32;

impl Report {
    pub fn encode(&self) -> Vec<u8> {
        let mut b = alloc::vec![0u8; REPORT_LEN];
        let (kind, a, c) = match *self {
            Report::Ready(p) => (1, 0, p as u32),
            Report::Failed(r, arg) => (2, r, arg),
            Report::Conns(n) => (3, 0, n as u32),
            Report::HostKey(k) => {
                b[0] = 4;
                b.extend_from_slice(&k);
                return b;
            }
        };
        b[0] = kind;
        b[1] = a;
        b[4..8].copy_from_slice(&c.to_le_bytes());
        b
    }

    /// `None` for anything malformed or out of range.
    pub fn decode(b: &[u8]) -> Option<Report> {
        if b.len() == HOST_KEY_REPORT_LEN && b[0] == 4 && b[1..8] == [0; 7] {
            return Some(Report::HostKey(b[8..].try_into().unwrap()));
        }
        if b.len() != REPORT_LEN || b[2] != 0 || b[3] != 0 {
            return None;
        }
        let v = u32::from_le_bytes(b[4..8].try_into().unwrap());
        match (b[0], b[1]) {
            (1, 0) if (1..=u16::MAX as u32).contains(&v) => Some(Report::Ready(v as u16)),
            (2, r) if r != reason::NONE && r <= reason::MAX && reason::arg_ok(r, v) => {
                Some(Report::Failed(r, v))
            }
            (3, 0) if v <= MAX_CONNS as u32 => Some(Report::Conns(v as u16)),
            _ => None,
        }
    }
}

fn is_cap(h: &Handle) -> bool {
    h.info()
        .is_ok_and(|i| i.obj_type == obj::CHANNEL && i.rights == CAP_RIGHTS)
}

fn readable_channel(index: usize) -> bool {
    crate::start::startup_handle_type(index) == Some(obj::CHANNEL)
        && crate::start::startup_handle_rights(index).is_some_and(|r| r & rights::READ != 0)
}

/// The service-control capability this process was started with, if any (see the module
/// docs for the convention).
pub fn take_startup() -> Option<Handle> {
    take_with_rights(CAP_RIGHTS)
}

/// The capability as a launcher holds it ([`CAP_RIGHTS`] plus `DUPLICATE`, to hand out
/// write-only duplicates): init gives it to the desktop session only.
pub fn take_startup_for_launcher() -> Option<Handle> {
    take_with_rights(CAP_RIGHTS | rights::DUPLICATE)
}

fn take_with_rights(want: u32) -> Option<Handle> {
    let n = crate::start::startup_handle_count();
    let first = if readable_channel(0) || readable_channel(1) {
        2
    } else {
        0
    };
    let err = crate::process::stderr_index();
    (first..n).find_map(|i| {
        (Some(i) != err
            && crate::start::startup_handle_type(i) == Some(obj::CHANNEL)
            && crate::start::startup_handle_rights(i) == Some(want))
        .then(|| crate::start::take_startup_handle(i))
        .flatten()
    })
}

/// A duplicate of a launcher's capability for one app (exactly [`CAP_RIGHTS`]).
pub fn duplicate_for_app(launcher_cap: &Handle) -> Result<Handle> {
    launcher_cap.duplicate(CAP_RIGHTS)
}

/// A connection to init's service control.
#[derive(Debug)]
pub struct Client {
    ch: Channel,
}

impl Client {
    /// Connects through the capability `cap` (does not wait for the first snapshot).
    pub fn connect(cap: &Handle) -> Result<Client> {
        if !is_cap(cap) {
            return Err(Error::ACCESS);
        }
        let (mine, theirs) = Channel::create()?;
        let theirs = theirs.into_handle();
        crate::sys::channel_write(cap.raw(), CONNECT_MAGIC, &[theirs.raw()])?;
        // Now owned by the message.
        let _ = theirs.into_raw();
        Ok(Client { ch: mine })
    }

    /// The newest snapshot queued, if any (drains the queue without blocking).
    /// `PEER_CLOSED` once init dropped this client and nothing is left to read.
    pub fn latest(&self) -> Result<Option<SshdState>> {
        let mut buf = Vec::new();
        let mut hs = Vec::new();
        let mut last = None;
        // A queue holds at most `CHANNEL_QUEUE_MAX` messages.
        for _ in 0..=vibe_abi::limits::CHANNEL_QUEUE_MAX {
            match self.ch.read(&mut buf, &mut hs) {
                Ok(()) => {
                    if let Some(s) = SshdState::decode(&buf) {
                        last = Some(s);
                    }
                }
                Err(Error::SHOULD_WAIT) => break,
                Err(Error::PEER_CLOSED) if last.is_some() => break,
                Err(e) => return Err(e),
            }
        }
        Ok(last)
    }

    /// Waits for the next snapshot until `deadline` (tests, command-line tools).
    pub fn next(&self, deadline: Option<crate::time::Instant>) -> Result<SshdState> {
        use vibe_abi::signals;
        loop {
            if let Some(s) = self.latest()? {
                return Ok(s);
            }
            self.ch
                .as_handle()
                .wait(signals::READABLE | signals::PEER_CLOSED, deadline)?;
        }
    }

    /// Asks init to apply the SSH server's settings now ([`RELOAD_SSHD`]).
    pub fn reload_sshd(&self) -> Result<()> {
        self.ch.write(&[RELOAD_SSHD], &mut Vec::new())
    }

    /// The raw channel (tests send malformed messages through it).
    pub fn channel(&self) -> &Channel {
        &self.ch
    }
}

impl AsHandle for Client {
    fn as_handle(&self) -> &Handle {
        self.ch.as_handle()
    }
}

/// sshd's side of its status channel (`--report`).
pub struct Reporter {
    ch: Channel,
    /// A connection count not delivered yet (queue full): sent at the next [`Reporter::flush`].
    pending: Option<u16>,
}

impl Reporter {
    /// Startup handle 0, if it is a write-only channel ([`CAP_RIGHTS`]).
    pub fn from_startup() -> Option<Reporter> {
        if crate::start::startup_handle_type(0) != Some(obj::CHANNEL)
            || crate::start::startup_handle_rights(0) != Some(CAP_RIGHTS)
        {
            return None;
        }
        Some(Reporter {
            ch: Channel::from_handle(crate::start::take_startup_handle(0)?),
            pending: None,
        })
    }

    fn send(&self, r: Report) -> Result<()> {
        self.ch.write(&r.encode(), &mut Vec::new())
    }

    /// The host public key, then [`Reporter::ready`].
    pub fn host_key(&mut self, key: &[u8; 32]) {
        let _ = self.send(Report::HostKey(*key));
    }

    pub fn ready(&mut self, port: u16) {
        let _ = self.send(Report::Ready(port));
    }

    /// Best effort: the exit code tells init the category anyway.
    pub fn failed(&mut self, reason: u8, arg: u32) {
        let _ = self.send(Report::Failed(reason, arg));
    }

    /// The number of authenticated connections changed (never blocks: a full queue keeps
    /// the newest count for [`Reporter::flush`]).
    pub fn conns(&mut self, n: u16) {
        self.pending = Some(n);
        self.flush();
    }

    pub fn flush(&mut self) {
        if let Some(n) = self.pending
            && self.send(Report::Conns(n)) != Err(Error::SHOULD_WAIT)
        {
            self.pending = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_round_trip() {
        let s = SshdState {
            phase: Phase::Failed,
            port: 2222,
            conns: 3,
            reason: reason::PORT_IN_USE,
            reason_arg: 2222,
            exit_code: -9,
            retry_secs: 16,
            restarts: 5,
            seq: 77,
            boot: BootArg::new(Some("off")),
            host_key: Some([7; 32]),
        };
        let b = s.encode();
        assert_eq!(SshdState::decode(&b), Some(s));
        assert_eq!(SshdState::decode(&b).unwrap().boot.value(), Some("off"));
        assert_eq!(SshdState::decode(&b[..83]), None);
        let mut bad = b;
        bad[48] = 2;
        assert_eq!(SshdState::decode(&bad), None);
        let mut short = Report::HostKey([1; 32]).encode();
        short.pop();
        assert_eq!(Report::decode(&short), None);
        let mut odd = Report::HostKey([1; 32]).encode();
        odd[3] = 1;
        assert_eq!(Report::decode(&odd), None);
        let mut bad = b;
        bad[1] = 8;
        assert_eq!(SshdState::decode(&bad), None);
        let mut bad = b;
        bad[6] = reason::MAX + 1;
        assert_eq!(SshdState::decode(&bad), None);
        let mut bad = b;
        bad[0] = 2;
        assert_eq!(SshdState::decode(&bad), None);
        // Boot text: letters and digits only.
        let mut bad = b;
        bad[32] = b'\n';
        assert_eq!(SshdState::decode(&bad), None);
        let d = SshdState::default();
        assert_eq!(SshdState::decode(&d.encode()), Some(d));
    }

    #[test]
    fn boot_arg_shown_only_when_plain() {
        assert_eq!(BootArg::new(None).value(), None);
        assert_eq!(BootArg::new(Some("")).value(), Some(""));
        assert_eq!(BootArg::new(Some("2222")).value(), Some("2222"));
        let hidden = BootArg::new(Some("on\x1b[2J"));
        assert!(hidden.present);
        assert_eq!(hidden.value(), None);
        assert_eq!(BootArg::new(Some("aaaaaaaaaaaaaaaaa")).value(), None);
        let s = SshdState {
            boot: hidden,
            ..SshdState::default()
        };
        assert_eq!(SshdState::decode(&s.encode()), Some(s));
    }

    #[test]
    fn reports_are_range_checked() {
        for r in [
            Report::Ready(22),
            Report::Ready(65535),
            Report::Failed(reason::CONF_LINE, 3),
            Report::Failed(reason::NO_ENTROPY, 0),
            Report::Failed(reason::PORT_IN_USE, 2222),
            Report::Conns(0),
            Report::Conns(6),
            Report::HostKey([0xa5; 32]),
            Report::HostKey([0; 32]),
        ] {
            assert_eq!(Report::decode(&r.encode()), Some(r));
        }
        for bad in [
            Report::Ready(0),
            Report::Failed(reason::NONE, 0),
            Report::Failed(reason::MAX + 1, 0),
            Report::Failed(reason::NO_ENTROPY, 5),
            Report::Failed(reason::CONF_LINE, 100_000),
            Report::Conns(MAX_CONNS + 1),
        ] {
            assert_eq!(Report::decode(&bad.encode()), None, "{bad:?}");
        }
        assert_eq!(Report::decode(&[1, 0, 0, 0, 22, 0, 0]), None);
        assert_eq!(Report::decode(&[9, 0, 0, 0, 22, 0, 0, 0]), None);
        assert_eq!(Report::decode(&[1, 0, 1, 0, 22, 0, 0, 0]), None);
        // Every 8-byte pattern decodes to something in range or to nothing.
        let mut x = 0x1234_5678_9abc_def0u64;
        for _ in 0..100_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            if let Some(r) = Report::decode(&x.to_le_bytes()) {
                assert_eq!(Report::decode(&r.encode()), Some(r));
            }
        }
    }
}
