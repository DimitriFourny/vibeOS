//! One client connection: the socket, the [`vibe_ssh::Server`] state machine, and a
//! `vibe_rt::session::Session` per started channel.
//!
//! Everything is non-blocking; [`Conn::step`] does whatever is ready and [`Conn::wait_items`]
//! says what to wait for next, so an idle connection takes no wakeups. Back-pressure:
//!
//! * client → program: the SSH channel window ([`vibe_ssh::server::LOCAL_WINDOW`]) is
//!   re-opened only for bytes the program's input queue took (`Session::send` keeps at most
//!   `INPUT_MAX` >= the window, so nothing is ever dropped); in a pty, typed bytes go through
//!   `vibe_ssh::typed::TypedInput`: what the program's queue accepted stays ahead of a
//!   Ctrl-C, type-ahead still waiting for room is discarded by it, and the interrupt is
//!   never held back;
//! * program → client: output is read from the program only when the client's window and our
//!   output buffer have room (`read_output` with that budget); the program blocks in its
//!   `write` otherwise. A command without a pty also gets an error stream of its own
//!   (`Command::stderr`), sent as extended data (the client's stderr) under the same rule;
//!   with a pty there is one stream, as on a terminal.

use alloc::string::String;
use alloc::vec::Vec;

use crate::log::Log;
use vibe_rt::abi::{WaitItem, signals};
use vibe_rt::channel::Channel;
use vibe_rt::handle::wait_item;
use vibe_rt::net::{SocketAddr, TcpStream};
use vibe_rt::process::Command;
use vibe_rt::random::OsRng;
use vibe_rt::session::{READ_BUDGET, Session};
use vibe_rt::time::{Duration, Instant};
use vibe_rt::tty::{Control, WinSize};
use vibe_rt::{AsHandle, Error, println, sys};
use vibe_ssh::admit::Slot;
use vibe_ssh::keys::fingerprint;
use vibe_ssh::typed::{Sink, TypedInput};
use vibe_ssh::{Event, Server, Signal};

/// How long a failing connection may take to flush its DISCONNECT.
const LINGER: Duration = Duration::from_secs(2);

/// A started channel.
struct Chan {
    sess: Session,
    pty: bool,
    /// Pty input not yet handed to the session (held behind a Ctrl-C).
    typed: TypedInput,
    /// Program output (translated for a terminal) not yet taken by the server.
    stage: Vec<u8>,
    /// Client bytes handed to the program, not yet acknowledged to the client.
    unacked: usize,
    /// The program's error stream (no pty).
    err: Option<ErrStream>,
    exit: Option<i64>,
    /// exit-status, EOF and close were sent: waiting for the client's close.
    done: bool,
}

/// Our end of a program's error stream.
struct ErrStream {
    ch: Channel,
    /// One message not yet taken by the server.
    stage: Vec<u8>,
    closed: bool,
}

impl ErrStream {
    /// Sends what is staged, then reads one more message if the window has room; returns
    /// whether anything moved. `drained`: closed, or nothing queued once the program exited.
    fn pump(&mut self, srv: &mut Server<OsRng>, ch: u32, exited: bool) -> (bool, bool) {
        let mut moved = false;
        if !self.stage.is_empty() {
            let n = srv.channel_send_stderr(ch, &self.stage).unwrap_or(0);
            self.stage.drain(..n);
            moved |= n > 0;
        }
        let mut drained = self.closed;
        if self.stage.is_empty() && !self.closed && srv.channel_room(ch) > 0 {
            match self.ch.read(&mut self.stage, &mut Vec::new()) {
                Ok(()) => {
                    moved = true;
                    let n = srv.channel_send_stderr(ch, &self.stage).unwrap_or(0);
                    self.stage.drain(..n);
                }
                Err(Error::SHOULD_WAIT) => drained = exited,
                Err(_) => {
                    self.closed = true;
                    drained = true;
                }
            }
        }
        (moved, drained && self.stage.is_empty())
    }
}

pub struct Conn {
    pub id: u32,
    peer: SocketAddr,
    sock: TcpStream,
    srv: Server<OsRng>,
    chans: Vec<Option<Chan>>,
    /// The connection failed: flush what is queued until then, and drop it.
    linger_until: Option<Instant>,
    dead: bool,
    /// The reason it ended was logged.
    logged: bool,
}

/// A session as the place typed bytes go.
struct SessionSink<'a>(&'a mut Session);

impl Sink for SessionSink<'_> {
    fn send(&mut self, b: &[u8]) {
        self.0.send(b);
    }
    fn blocked(&self) -> bool {
        self.0.input_blocked()
    }
    fn discard(&mut self) {
        self.0.discard_pending_input();
    }
    fn interrupt(&mut self) {
        self.0.interrupt();
    }
}

pub fn now_ms() -> u64 {
    Instant::now().as_nanos() / 1_000_000
}

/// The program's exit code as an SSH `exit-status` (the shell's convention: 128 + n for a
/// program killed (-9) or crashed (-11)).
fn exit_status(code: i64) -> u32 {
    match code {
        0..=255 => code as u32,
        -127..=-1 => (128 - code) as u32,
        _ => 255,
    }
}

/// `user` for the log: printable ASCII only, bounded.
fn printable(user: &str) -> String {
    user.chars()
        .take(32)
        .map(|c| if c.is_ascii_graphic() { c } else { '?' })
        .collect()
}

impl Conn {
    pub fn new(
        id: u32,
        sock: TcpStream,
        peer: SocketAddr,
        srv: Server<OsRng>,
        max_channels: usize,
    ) -> Conn {
        Conn {
            id,
            peer,
            sock,
            srv,
            chans: (0..max_channels).map(|_| None).collect(),
            linger_until: None,
            dead: false,
            logged: false,
        }
    }

    /// What the admission policy needs.
    /// Logged in (counted in the open sessions init reports to Settings).
    pub fn is_authenticated(&self) -> bool {
        self.srv.is_authenticated()
    }

    pub fn slot(&self) -> Slot {
        Slot {
            progress: self.srv.progress(),
        }
    }

    /// A line about this connection: rate-limited while it is not authenticated.
    fn note(&mut self, log: &mut Log, what: core::fmt::Arguments<'_>) {
        if !self.logged {
            self.logged = true;
            if self.srv.is_authenticated() {
                println!("sshd: #{} {}", self.id, what);
            } else {
                log.preauth(format_args!("sshd: #{} ({}) {}", self.id, self.peer, what));
            }
        }
    }

    /// Dropped to make room for a newer connection (it had made no progress).
    pub fn drop_for_newcomer(&mut self, log: &mut Log) {
        self.note(
            log,
            format_args!("dropped: too many connections still authenticating"),
        );
        self.srv.close("too many connections");
        let _ = sys::socket_send(self.sock.raw(), self.srv.output(), 0);
        self.dead = true;
        self.teardown();
    }

    /// Ends the connection at once (its handles failed).
    pub fn fail(&mut self, why: &str, log: &mut Log) {
        self.note(log, format_args!("closed: {}", why));
        self.dead = true;
        self.teardown();
    }

    pub fn is_dead(&self) -> bool {
        self.dead
    }

    /// The next time [`Conn::step`] must run without any handle being ready.
    pub fn deadline(&self) -> Option<Instant> {
        let d = self
            .srv
            .deadline()
            .map(|ms| Instant::from_nanos(ms.saturating_mul(1_000_000)));
        match (d, self.linger_until) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Does all the work that is ready.
    pub fn step(&mut self, log: &mut Log) {
        for _ in 0..64 {
            if self.dead || !self.round(log) {
                break;
            }
        }
        if self.dead {
            self.teardown();
        }
    }

    /// One pass; returns whether anything moved.
    fn round(&mut self, log: &mut Log) -> bool {
        let mut progress = false;
        // Socket out.
        if !self.srv.output().is_empty() {
            match sys::socket_send(self.sock.raw(), self.srv.output(), 0) {
                Ok(n) => {
                    self.srv.output_sent(n);
                    progress |= n > 0;
                }
                Err(Error::SHOULD_WAIT) => {}
                Err(_) => {
                    self.end("connection lost", log);
                    return false;
                }
            }
        }
        if let Some(e) = self.srv.error() {
            // An error the server latched from one of our calls (or reported by poll).
            if !self.logged {
                self.note(log, format_args!("disconnected: {}", e));
                self.kill_all();
                self.linger_until = Some(Instant::after(LINGER));
            }
            let late = self.linger_until.is_some_and(|t| Instant::now() >= t);
            if self.srv.output().is_empty() || late {
                self.dead = true;
            }
            return false;
        }
        // Socket in.
        let space = self.srv.input_space();
        if !space.is_empty() {
            match self.sock.try_read(space) {
                Ok(0) => {
                    self.end("closed by the client", log);
                    return false;
                }
                Ok(n) => {
                    self.srv.input_filled(n);
                    progress = true;
                }
                Err(Error::SHOULD_WAIT) => {}
                Err(_) => {
                    self.end("connection lost", log);
                    return false;
                }
            }
        }
        // Protocol events.
        loop {
            let Conn {
                srv,
                chans,
                id,
                peer,
                ..
            } = self;
            let act = match srv.poll(now_ms()) {
                Ok(Some(ev)) => deliver(*id, *peer, chans, ev, log),
                Ok(None) => break,
                Err(e) => {
                    self.note(log, format_args!("disconnected: {}", e));
                    self.kill_all();
                    self.linger_until = Some(Instant::after(LINGER));
                    return true;
                }
            };
            progress = true;
            match act {
                Act::Start(ch) => start(*id, srv, chans, ch),
                Act::Consumed(ch, n) => {
                    let _ = srv.channel_consumed(ch, n);
                }
                Act::None => {}
            }
        }
        // Programs.
        for ch in 0..self.chans.len() {
            progress |= self.pump(ch as u32);
        }
        progress
    }

    fn end(&mut self, why: &str, log: &mut Log) {
        self.note(log, format_args!("{}", why));
        self.dead = true;
    }

    fn kill_all(&mut self) {
        for c in self.chans.iter_mut().flatten() {
            c.sess.kill();
        }
        self.chans.iter_mut().for_each(|c| *c = None);
    }

    fn teardown(&mut self) {
        self.kill_all();
    }

    /// Moves data between channel `ch`'s program and the server; returns whether anything
    /// moved.
    fn pump(&mut self, ch: u32) -> bool {
        let Some(c) = self.chans[ch as usize].as_mut() else {
            return false;
        };
        if c.done {
            return false;
        }
        let mut progress = false;
        // Input: typed bytes held behind a Ctrl-C go once the queue has room; what the
        // program's queue took is acknowledged (re-opens the window). Results of the server
        // calls are not lost if ignored here: the server keeps any error and the next round
        // reports and ends the connection.
        c.sess.flush();
        c.typed.deliver(&mut SessionSink(&mut c.sess));
        if c.unacked > 0 && c.typed.is_empty() && !c.sess.input_blocked() {
            let n = core::mem::take(&mut c.unacked);
            let _ = self.srv.channel_consumed(ch, n);
            progress = true;
        }
        c.sess.read_control();
        if c.exit.is_none() {
            c.exit = c.sess.try_status();
        }
        // Output, within the client's window.
        if !c.stage.is_empty() {
            let n = self.srv.channel_send(ch, &c.stage).unwrap_or(0);
            c.stage.drain(..n);
            progress |= n > 0;
        }
        let mut drained = c.sess.output_closed();
        let room = self.srv.channel_room(ch);
        if c.stage.is_empty() && room > 0 && !drained {
            let pty = c.pty;
            let stage = &mut c.stage;
            let read = c.sess.read_output(room.min(READ_BUDGET), |b| {
                if pty {
                    onlcr(b, stage)
                } else {
                    stage.extend_from_slice(b)
                }
            });
            progress |= read > 0;
            // Exited and nothing left queued (a background program may keep the stream
            // open: what it writes later is not waited for).
            drained = c.sess.output_closed() || (read == 0 && c.exit.is_some());
            if !c.stage.is_empty() {
                let n = self.srv.channel_send(ch, &c.stage).unwrap_or(0);
                c.stage.drain(..n);
            }
        }
        let mut err_drained = true;
        if let Some(e) = c.err.as_mut() {
            let (moved, d) = e.pump(&mut self.srv, ch, c.exit.is_some());
            progress |= moved;
            err_drained = d;
        }
        if let Some(code) = c.exit
            && c.stage.is_empty()
            && drained
            && err_drained
        {
            let _ = self.srv.channel_exit_status(ch, exit_status(code));
            let _ = self.srv.channel_eof(ch);
            let _ = self.srv.channel_close(ch);
            c.done = true;
            c.stage = Vec::new();
            c.err = None;
            progress = true;
        }
        progress
    }

    /// What to wait for. Appends to `items`.
    pub fn wait_items(&mut self, items: &mut Vec<WaitItem>) {
        if self.dead {
            return;
        }
        let mut sig = 0;
        if self.srv.error().is_none() && !self.srv.input_space().is_empty() {
            sig |= signals::READABLE | signals::PEER_CLOSED;
        }
        if !self.srv.output().is_empty() {
            sig |= signals::WRITABLE | signals::PEER_CLOSED;
        }
        if sig != 0 {
            items.push(wait_item(&self.sock, sig));
        }
        for (ch, c) in self.chans.iter().enumerate() {
            let Some(c) = c else { continue };
            if c.done {
                continue;
            }
            if c.exit.is_none() {
                items.push(wait_item(c.sess.process(), signals::TERMINATED));
            }
            if c.stage.is_empty() && !c.sess.output_closed() && self.srv.channel_room(ch as u32) > 0
            {
                items.push(wait_item(
                    c.sess.output(),
                    signals::READABLE | signals::PEER_CLOSED,
                ));
            }
            if let Some(e) = &c.err
                && e.stage.is_empty()
                && !e.closed
                && self.srv.channel_room(ch as u32) > 0
            {
                items.push(wait_item(&e.ch, signals::READABLE | signals::PEER_CLOSED));
            }
            if let Some(ctl) = c.sess.control()
                && !c.sess.control_closed()
            {
                items.push(wait_item(ctl, Control::SIGNALS));
            }
            if (c.sess.input_blocked() || !c.typed.is_empty())
                && let Some(i) = c.sess.input()
            {
                items.push(wait_item(i, signals::WRITABLE | signals::PEER_CLOSED));
            }
        }
    }
}

/// What an event leaves to do with the server (once the event's borrow of it is over).
enum Act {
    None,
    Start(u32),
    Consumed(u32, usize),
}

/// Applies an event to the programs.
fn deliver(
    id: u32,
    peer: SocketAddr,
    chans: &mut [Option<Chan>],
    ev: Event<'_>,
    log: &mut Log,
) -> Act {
    match ev {
        Event::Authenticated { user, key } => {
            println!(
                "sshd: #{} authenticated '{}' from {} with key {}",
                id,
                printable(user),
                peer,
                fingerprint(&key)
            );
        }
        Event::AuthRejected { user, key } => match key {
            Some(k) => log.preauth(format_args!(
                "sshd: #{} ({}) refused key {} for '{}'",
                id,
                peer,
                fingerprint(&k),
                printable(user)
            )),
            None => log.preauth(format_args!(
                "sshd: #{} ({}) refused an unsupported key for '{}'",
                id,
                peer,
                printable(user)
            )),
        },
        Event::Data { channel, data } => {
            let n = data.len();
            match chans.get_mut(channel as usize).and_then(|c| c.as_mut()) {
                Some(c) => {
                    if c.pty {
                        c.typed.push(data, &mut SessionSink(&mut c.sess));
                    } else {
                        c.sess.send(data);
                    }
                    c.unacked += n;
                }
                // No program (it could not start): dropped, window given back.
                None => return Act::Consumed(channel, n),
            }
        }
        Event::Start { channel } => return Act::Start(channel),
        Event::WindowChange { channel, size } => {
            if let Some(c) = chans.get_mut(channel as usize).and_then(|c| c.as_mut()) {
                c.sess.set_size(winsize(size));
            }
        }
        Event::Signal { channel, signal } => {
            if let Some(c) = chans.get_mut(channel as usize).and_then(|c| c.as_mut()) {
                match signal {
                    Signal::Int => {
                        c.sess.interrupt();
                    }
                    _ => c.sess.kill(),
                }
            }
        }
        Event::Eof { channel } => {
            if let Some(c) = chans.get_mut(channel as usize).and_then(|c| c.as_mut()) {
                c.sess.close_input();
            }
        }
        Event::Closed { channel } => {
            // The client is gone from this channel: so is the program (a hang-up).
            if let Some(slot) = chans.get_mut(channel as usize)
                && let Some(c) = slot.take()
                && !c.done
            {
                c.sess.kill();
            }
        }
    }
    Act::None
}

fn winsize(s: vibe_ssh::WinSize) -> WinSize {
    WinSize {
        cols: if s.cols == 0 { 80 } else { s.cols },
        rows: if s.rows == 0 { 24 } else { s.rows },
        width_px: s.width_px,
        height_px: s.height_px,
    }
}

/// Starts the program of `ch`: `/bin/sh` (interactive), or `/bin/sh -c COMMAND`. With a pty
/// it runs "in a terminal" (control channel: window size, Ctrl-C), otherwise on plain
/// streams with `TERM=dumb`, like the serial console's output.
fn start(id: u32, srv: &mut Server<OsRng>, chans: &mut [Option<Chan>], ch: u32) {
    let pty = srv.channel_pty(ch).cloned();
    let mut cmd = Command::new("/bin/sh").name("sh");
    if let Some(c) = srv.channel_command(ch) {
        cmd = cmd.arg("-c").arg(c);
    }
    for (k, v) in srv.channel_env(ch) {
        if k != "TERM" || pty.is_none() {
            cmd = cmd.env(k, v);
        }
    }
    let term = pty.as_ref().map_or("dumb", |p| p.term.as_str());
    if pty.is_some() || !srv.channel_env(ch).iter().any(|(k, _)| k == "TERM") {
        cmd = cmd.env("TERM", term);
    }
    let size = pty.as_ref().map(|p| winsize(p.size));
    // Without a pty, messages go to the client's stderr (if the channel cannot be made, with
    // the output: what a program started without an error stream does).
    let mut err = None;
    if pty.is_none()
        && let Ok((ours, theirs)) = Channel::create()
    {
        cmd = cmd.stderr(theirs.into_handle());
        err = Some(ErrStream {
            ch: ours,
            stage: Vec::new(),
            closed: false,
        });
    }
    // A second guard (the server grants one start per channel): never replace a running
    // session, which would leave its program unsupervised.
    if chans.get(ch as usize).is_none_or(|c| c.is_some()) {
        println!("sshd: #{} channel {} already has a program", id, ch);
        let _ = srv.channel_close(ch);
        return;
    }
    match Session::spawn(cmd, size) {
        Ok(mut sess) => {
            if srv.channel_peer_eof(ch) {
                sess.close_input();
            }
            if let Some(slot) = chans.get_mut(ch as usize) {
                *slot = Some(Chan {
                    sess,
                    pty: pty.is_some(),
                    typed: TypedInput::default(),
                    stage: Vec::new(),
                    unacked: 0,
                    err,
                    exit: None,
                    done: false,
                });
            }
        }
        Err(e) => {
            println!("sshd: #{} cannot start /bin/sh: {:?}", id, e);
            let _ = srv.channel_send(ch, b"sshd: cannot start /bin/sh\r\n");
            let _ = srv.channel_exit_status(ch, 127);
            let _ = srv.channel_eof(ch);
            let _ = srv.channel_close(ch);
        }
    }
}

/// `\n` → `\r\n`, appended (what a terminal's line discipline does to output).
fn onlcr(src: &[u8], out: &mut Vec<u8>) {
    out.reserve(src.len() + src.len() / 16);
    for &b in src {
        if b == b'\n' {
            out.push(b'\r');
        }
        out.push(b);
    }
}
