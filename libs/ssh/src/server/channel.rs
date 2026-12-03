//! The connection protocol (RFC 4254) on the server side: `session` channels only, with
//! flow control in both directions and the requests a remote shell needs.
//!
//! Windows: the client may send at most [`LOCAL_WINDOW`] unacknowledged bytes; the glue says
//! what it delivered ([`super::Server::channel_consumed`]) and the window is re-opened in
//! batches. A client that overruns the window or the packet size is disconnected. Our sends
//! are bounded by the client's window and packet size, and by the output buffer.

use alloc::string::String;
use alloc::vec::Vec;

use super::{Ev, Server};
use crate::error::{Error, Result};
use crate::msg::*;
use crate::wire::{Reader, put_string, put_u32};
use vibe_crypto::rand::CryptoRng;

/// The receive window each channel offers (and the most the glue must be able to buffer).
pub const LOCAL_WINDOW: u32 = 64 * 1024;
/// The largest data packet the client may send.
pub const LOCAL_MAX_PACKET: u32 = 32 * 1024;
/// Smallest packet size we accept from the client (tinier ones are only a way to make us
/// spend a packet per byte).
const MIN_REMOTE_PACKET: u32 = 256;
/// Longest `exec` command (it travels as one argument within `ARGS_MAX`).
pub const MAX_COMMAND: usize = 3072;
/// `env` requests kept per channel.
const MAX_ENV: usize = 8;

/// The terminal a `pty-req` asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pty {
    /// The `TERM` value (letters, digits, `-`, `_`, `.`, `+`; at most 64 bytes).
    pub term: String,
    pub size: WinSize,
}

/// Character cells and pixels (0 = unknown), as `pty-req` and `window-change` carry them
/// (clamped to 16 bits).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WinSize {
    pub cols: u16,
    pub rows: u16,
    pub width_px: u16,
    pub height_px: u16,
}

/// Signals a client can send (`signal` requests; others are ignored).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signal {
    Int,
    Term,
    Kill,
    Hup,
    Quit,
}

#[derive(Debug)]
pub(crate) struct Channel {
    remote_id: u32,
    /// What the client still accepts from us.
    remote_window: u32,
    remote_max_packet: u32,
    /// What the client may still send us before we re-open the window.
    local_window: u32,
    /// Delivered by the glue, not yet re-advertised.
    consumed: u32,
    pub(crate) started: bool,
    pub(crate) pty: Option<Pty>,
    pub(crate) env: Vec<(String, String)>,
    pub(crate) command: Option<String>,
    peer_eof: bool,
    peer_closed: bool,
    sent_eof: bool,
    sent_close: bool,
}

impl Channel {
    pub(crate) fn peer_eof(&self) -> bool {
        self.peer_eof
    }
}

fn win(r: &mut Reader<'_>) -> Result<WinSize> {
    let c = |v: u32| v.min(u16::MAX as u32) as u16;
    Ok(WinSize {
        cols: c(r.u32()?),
        rows: c(r.u32()?),
        width_px: c(r.u32()?),
        height_px: c(r.u32()?),
    })
}

fn valid_term(t: &str) -> bool {
    !t.is_empty()
        && t.len() <= 64
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.+".contains(&b))
}

/// `env` names passed through: `LANG`, `LC_*` (and `TERM`, without a pty).
fn env_allowed(name: &str) -> bool {
    name == "LANG"
        || name == "TERM"
        || (name.len() > 3
            && name.len() <= 32
            && name.starts_with("LC_")
            && name[3..]
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b == b'_'))
}

fn env_value_ok(v: &str) -> bool {
    v.len() <= 128 && v.bytes().all(|b| (0x20..0x7f).contains(&b))
}

impl<R: CryptoRng> Server<R> {
    fn channel(&mut self, id: u32) -> Result<&mut Channel> {
        self.channels
            .get_mut(id as usize)
            .and_then(|c| c.as_mut())
            .ok_or(Error::proto("message for an unknown channel"))
    }

    pub(super) fn conn_message(&mut self, p: &[u8]) -> Result<Option<Ev>> {
        let mut r = Reader::new(&p[1..]);
        match p[0] {
            GLOBAL_REQUEST => {
                let name = r.string()?;
                let want_reply = r.bool()?;
                if name == b"no-more-sessions@openssh.com" {
                    self.no_more_sessions = true;
                }
                // Nothing is granted (forwarding, host key rotation, ...); keep-alives get
                // the failure they expect.
                if want_reply {
                    self.send_conn(&[&[REQUEST_FAILURE]])?;
                }
                Ok(None)
            }
            CHANNEL_OPEN => self.open(&mut r),
            CHANNEL_WINDOW_ADJUST => {
                let id = r.u32()?;
                let add = r.u32()?;
                r.finish()?;
                let c = self.channel(id)?;
                c.remote_window = c
                    .remote_window
                    .checked_add(add)
                    .ok_or(Error::proto("window larger than 2^32-1"))?;
                Ok(None)
            }
            CHANNEL_DATA | CHANNEL_EXTENDED_DATA => {
                let id = r.u32()?;
                if p[0] == CHANNEL_EXTENDED_DATA {
                    r.u32()?;
                }
                let data = r.string()?;
                r.finish()?;
                let off = p.len() - data.len();
                let len = data.len() as u32;
                let c = self.channel(id)?;
                if c.peer_eof || c.peer_closed {
                    return Err(Error::proto("data after EOF"));
                }
                if len > LOCAL_MAX_PACKET {
                    return Err(Error::proto("data packet larger than advertised"));
                }
                if len > c.local_window {
                    return Err(Error::proto("channel window exceeded"));
                }
                c.local_window -= len;
                if p[0] == CHANNEL_DATA && c.started && !c.sent_close && len > 0 {
                    return Ok(Some(Ev::Data {
                        channel: id,
                        off,
                        len: len as usize,
                    }));
                }
                // Not for the program (stderr from a client, data before the program
                // started or after we closed): dropped, window given back.
                self.consumed_inner(id, len as usize)?;
                Ok(None)
            }
            CHANNEL_EOF => {
                let id = r.u32()?;
                r.finish()?;
                let c = self.channel(id)?;
                if c.peer_eof || c.peer_closed {
                    return Err(Error::proto("duplicate EOF"));
                }
                c.peer_eof = true;
                Ok(c.started.then_some(Ev::Eof { channel: id }))
            }
            CHANNEL_CLOSE => {
                let id = r.u32()?;
                r.finish()?;
                let c = self.channel(id)?;
                if c.peer_closed {
                    return Err(Error::proto("duplicate CLOSE"));
                }
                c.peer_closed = true;
                let (remote, sent_close) = (c.remote_id, c.sent_close);
                if !sent_close {
                    let mut m = [CHANNEL_CLOSE, 0, 0, 0, 0];
                    m[1..].copy_from_slice(&remote.to_be_bytes());
                    self.send_conn(&[&m])?;
                }
                self.channels[id as usize] = None;
                Ok(Some(Ev::Closed { channel: id }))
            }
            CHANNEL_REQUEST => self.request(&mut r),
            // We never open channels or send channel requests that want replies.
            _ => Err(Error::proto("unexpected connection message")),
        }
    }

    fn open(&mut self, r: &mut Reader<'_>) -> Result<Option<Ev>> {
        let ty = r.string()?;
        let sender = r.u32()?;
        let window = r.u32()?;
        let max_packet = r.u32()?;
        let fail = |s: &mut Self, code: u32, why: &[u8]| -> Result<Option<Ev>> {
            let mut m = Vec::with_capacity(32 + why.len());
            m.push(CHANNEL_OPEN_FAILURE);
            put_u32(&mut m, sender);
            put_u32(&mut m, code);
            put_string(&mut m, why);
            put_string(&mut m, b"");
            s.send_conn(&[&m])?;
            Ok(None)
        };
        if ty != b"session" {
            // direct-tcpip, forwarded-tcpip, x11, auth-agent@openssh.com, ...
            return fail(
                self,
                OPEN_ADMINISTRATIVELY_PROHIBITED,
                b"only session channels",
            );
        }
        r.finish()?;
        if self.no_more_sessions {
            return fail(self, OPEN_ADMINISTRATIVELY_PROHIBITED, b"no more sessions");
        }
        if max_packet < MIN_REMOTE_PACKET {
            return fail(
                self,
                OPEN_RESOURCE_SHORTAGE,
                b"maximum packet size too small",
            );
        }
        let Some(id) = self.channels.iter().position(|c| c.is_none()) else {
            return fail(self, OPEN_RESOURCE_SHORTAGE, b"too many channels");
        };
        self.channels[id] = Some(Channel {
            remote_id: sender,
            remote_window: window,
            remote_max_packet: max_packet.min(LOCAL_MAX_PACKET),
            local_window: LOCAL_WINDOW,
            consumed: 0,
            started: false,
            pty: None,
            env: Vec::new(),
            command: None,
            peer_eof: false,
            peer_closed: false,
            sent_eof: false,
            sent_close: false,
        });
        let mut m = Vec::with_capacity(17);
        m.push(CHANNEL_OPEN_CONFIRMATION);
        put_u32(&mut m, sender);
        put_u32(&mut m, id as u32);
        put_u32(&mut m, LOCAL_WINDOW);
        put_u32(&mut m, LOCAL_MAX_PACKET);
        self.send_conn(&[&m])?;
        Ok(None)
    }

    fn request(&mut self, r: &mut Reader<'_>) -> Result<Option<Ev>> {
        let id = r.u32()?;
        let kind = r.string()?;
        let want_reply = r.bool()?;
        let c = self.channel(id)?;
        if c.peer_closed {
            return Err(Error::proto("request on a closed channel"));
        }
        let remote = c.remote_id;
        let open = !c.started && !c.sent_close;
        let (ok, ev) = match kind {
            b"pty-req" => {
                let term = r.string()?;
                let size = win(r)?;
                r.string()?; // terminal modes: there is no line discipline to apply them to
                r.finish()?;
                let term = core::str::from_utf8(term).ok().filter(|t| valid_term(t));
                if let Some(term) = term
                    && open
                    && c.pty.is_none()
                {
                    c.pty = Some(Pty {
                        term: term.into(),
                        size,
                    });
                    (true, None)
                } else {
                    (false, None)
                }
            }
            b"env" => {
                let name = r.string()?;
                let value = r.string()?;
                r.finish()?;
                // Names match a fixed pattern and values are printable ASCII: no NUL, no
                // `=` in names, nothing that could split the child's environment.
                let name = core::str::from_utf8(name).ok().filter(|n| env_allowed(n));
                let value = core::str::from_utf8(value).ok().filter(|v| env_value_ok(v));
                let ok = open && c.env.len() < MAX_ENV && name.is_some() && value.is_some();
                if let (true, Some(name), Some(value)) = (ok, name, value) {
                    c.env.retain(|(n, _)| n != name);
                    c.env.push((name.into(), value.into()));
                }
                (ok, None)
            }
            b"shell" => {
                r.finish()?;
                if open {
                    c.started = true;
                    (true, Some(Ev::Start { channel: id }))
                } else {
                    (false, None)
                }
            }
            b"exec" => {
                let cmd = r.string()?;
                r.finish()?;
                // Refused (not disconnected): too long, not UTF-8, or holding a NUL (the
                // program's arguments are NUL-separated).
                let cmd = core::str::from_utf8(cmd)
                    .ok()
                    .filter(|c| c.len() <= MAX_COMMAND && !c.contains('\0'));
                if let Some(cmd) = cmd
                    && open
                {
                    c.started = true;
                    c.command = Some(cmd.into());
                    (true, Some(Ev::Start { channel: id }))
                } else {
                    (false, None)
                }
            }
            b"window-change" => {
                let size = win(r)?;
                r.finish()?;
                match &mut c.pty {
                    Some(p) => {
                        p.size = size;
                        let ev = c.started.then_some(Ev::WindowChange { channel: id, size });
                        (true, ev)
                    }
                    None => (false, None),
                }
            }
            b"signal" => {
                let name = r.string()?;
                r.finish()?;
                let sig = match name {
                    b"INT" => Some(Signal::Int),
                    b"TERM" => Some(Signal::Term),
                    b"KILL" => Some(Signal::Kill),
                    b"HUP" => Some(Signal::Hup),
                    b"QUIT" => Some(Signal::Quit),
                    _ => None,
                };
                let ev = sig.filter(|_| c.started).map(|signal| Ev::Signal {
                    channel: id,
                    signal,
                });
                (ev.is_some(), ev)
            }
            // subsystem (sftp), x11-req, auth-agent-req@openssh.com, break, xon-xoff,
            // keepalive@openssh.com, ...: refused.
            _ => (false, None),
        };
        if want_reply {
            let mut m = [
                if ok { CHANNEL_SUCCESS } else { CHANNEL_FAILURE },
                0,
                0,
                0,
                0,
            ];
            m[1..].copy_from_slice(&remote.to_be_bytes());
            self.send_conn(&[&m])?;
        }
        Ok(ev)
    }

    // ---- the glue's side -------------------------------------------------------------

    /// Sends program output on `channel`; returns how much was taken (at most
    /// [`Server::channel_room`]).
    /// An error is final and also reported by the next [`Server::poll`].
    pub fn channel_send(&mut self, channel: u32, data: &[u8]) -> Result<usize> {
        if let Some(e) = self.error {
            return Err(e);
        }
        let r = self.send_inner(channel, data, false);
        self.latch(r)
    }

    /// Sends the program's error messages on `channel` as extended data of type 1
    /// (`SSH_EXTENDED_DATA_STDERR`, RFC 4254 section 5.2: the client's stderr); same window,
    /// same room as [`Server::channel_send`].
    /// An error is final and also reported by the next [`Server::poll`].
    pub fn channel_send_stderr(&mut self, channel: u32, data: &[u8]) -> Result<usize> {
        if let Some(e) = self.error {
            return Err(e);
        }
        let r = self.send_inner(channel, data, true);
        self.latch(r)
    }

    /// The glue delivered `n` bytes of this channel's data to the program: the window is
    /// re-opened once half of it has been used.
    /// An error is final and also reported by the next [`Server::poll`].
    pub fn channel_consumed(&mut self, channel: u32, n: usize) -> Result<()> {
        if let Some(e) = self.error {
            return Err(e);
        }
        let r = self.consumed_inner(channel, n);
        self.latch(r)
    }

    /// Sends the program's `exit-status` (before EOF and close).
    /// An error is final and also reported by the next [`Server::poll`].
    pub fn channel_exit_status(&mut self, channel: u32, status: u32) -> Result<()> {
        if let Some(e) = self.error {
            return Err(e);
        }
        let r = self.exit_status_inner(channel, status);
        self.latch(r)
    }

    /// No more output on `channel`.
    /// An error is final and also reported by the next [`Server::poll`].
    pub fn channel_eof(&mut self, channel: u32) -> Result<()> {
        if let Some(e) = self.error {
            return Err(e);
        }
        let r = self.eof_inner(channel);
        self.latch(r)
    }

    /// Closes `channel` from our side (the client answers with its own CLOSE, reported as
    /// [`crate::Event::Closed`]).
    /// An error is final and also reported by the next [`Server::poll`].
    pub fn channel_close(&mut self, channel: u32) -> Result<()> {
        if let Some(e) = self.error {
            return Err(e);
        }
        let r = self.close_inner(channel);
        self.latch(r)
    }

    /// Bytes [`Server::channel_send`] takes now (0 during a key exchange, before the
    /// program started, after EOF or close, or while the output buffer is full).
    pub fn channel_room(&self, channel: u32) -> usize {
        let Some(Some(c)) = self.channels.get(channel as usize) else {
            return 0;
        };
        if self.error.is_some() || self.kex_blocks_output() || c.sent_eof || c.sent_close {
            return 0;
        }
        let out = super::OUTPUT_HIGH.saturating_sub(self.tx.pending_len());
        (c.remote_window as usize).min(out)
    }

    /// Sends program output (`stderr`: as extended data of type 1) on `channel`; returns how
    /// much was taken (at most [`Server::channel_room`]).
    fn send_inner(&mut self, channel: u32, data: &[u8], stderr: bool) -> Result<usize> {
        let room = self.channel_room(channel);
        let n = data.len().min(room);
        if n == 0 {
            return Ok(0);
        }
        let c = self.channels[channel as usize].as_mut().unwrap();
        let (remote, max) = (c.remote_id, c.remote_max_packet as usize);
        c.remote_window -= n as u32;
        for chunk in data[..n].chunks(max) {
            let mut h = [0u8; 13];
            h[1..5].copy_from_slice(&remote.to_be_bytes());
            let at = if stderr {
                h[0] = CHANNEL_EXTENDED_DATA;
                h[5..9].copy_from_slice(&1u32.to_be_bytes());
                9
            } else {
                h[0] = CHANNEL_DATA;
                5
            };
            h[at..at + 4].copy_from_slice(&(chunk.len() as u32).to_be_bytes());
            self.send_packet(&[&h[..at + 4], chunk])?;
        }
        Ok(n)
    }

    /// The glue delivered `n` bytes of this channel's data to the program: the window is
    /// re-opened once half of it has been used.
    fn consumed_inner(&mut self, channel: u32, n: usize) -> Result<()> {
        let Some(Some(c)) = self.channels.get_mut(channel as usize) else {
            return Ok(());
        };
        c.consumed = c.consumed.saturating_add(n as u32);
        if c.consumed < LOCAL_WINDOW / 2 || c.peer_eof || c.peer_closed {
            return Ok(());
        }
        let add = c.consumed.min(LOCAL_WINDOW - c.local_window);
        c.consumed = 0;
        c.local_window += add;
        let mut m = [CHANNEL_WINDOW_ADJUST, 0, 0, 0, 0, 0, 0, 0, 0];
        m[1..5].copy_from_slice(&c.remote_id.to_be_bytes());
        m[5..].copy_from_slice(&add.to_be_bytes());
        self.send_conn(&[&m])
    }

    /// Sends the program's `exit-status` (before EOF and close).
    fn exit_status_inner(&mut self, channel: u32, status: u32) -> Result<()> {
        let Some(Some(c)) = self.channels.get(channel as usize) else {
            return Ok(());
        };
        if c.sent_close {
            return Ok(());
        }
        let mut m = Vec::with_capacity(32);
        m.push(CHANNEL_REQUEST);
        put_u32(&mut m, c.remote_id);
        put_string(&mut m, b"exit-status");
        m.push(0);
        put_u32(&mut m, status);
        self.send_conn(&[&m])
    }

    /// No more output on `channel`.
    fn eof_inner(&mut self, channel: u32) -> Result<()> {
        let Some(Some(c)) = self.channels.get_mut(channel as usize) else {
            return Ok(());
        };
        if c.sent_eof || c.sent_close {
            return Ok(());
        }
        c.sent_eof = true;
        let mut m = [CHANNEL_EOF, 0, 0, 0, 0];
        m[1..].copy_from_slice(&c.remote_id.to_be_bytes());
        self.send_conn(&[&m])
    }

    /// Closes `channel` from our side (the client answers with its own CLOSE, reported as
    /// [`crate::Event::Closed`]).
    fn close_inner(&mut self, channel: u32) -> Result<()> {
        let Some(Some(c)) = self.channels.get_mut(channel as usize) else {
            return Ok(());
        };
        if c.sent_close {
            return Ok(());
        }
        c.sent_close = true;
        let mut m = [CHANNEL_CLOSE, 0, 0, 0, 0];
        m[1..].copy_from_slice(&c.remote_id.to_be_bytes());
        self.send_conn(&[&m])
    }

    /// The `pty-req` of `channel`, if any.
    pub fn channel_pty(&self, channel: u32) -> Option<&Pty> {
        self.channels.get(channel as usize)?.as_ref()?.pty.as_ref()
    }

    /// The `exec` command of `channel` (`None` for a shell).
    pub fn channel_command(&self, channel: u32) -> Option<&str> {
        self.channels
            .get(channel as usize)?
            .as_ref()?
            .command
            .as_deref()
    }

    /// The accepted `env` variables of `channel`.
    pub fn channel_env(&self, channel: u32) -> &[(String, String)] {
        match self.channels.get(channel as usize) {
            Some(Some(c)) => &c.env,
            _ => &[],
        }
    }

    /// Channels open now.
    pub fn channel_count(&self) -> usize {
        self.channels.iter().filter(|c| c.is_some()).count()
    }
}
