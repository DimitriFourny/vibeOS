//! The program running in the terminal: its process and the three channels to it.
//!
//! ```text
//!   terminal                          child (/bin/sh)
//!   input  ──── keys, paste, replies ───▶ startup handle 0 (byte stream)
//!   output ◀─── program output ────────── startup handle 1 (byte stream)
//!   ctl    ◀──▶ WINSIZE / INTERRUPT ────▶ startup handle 2 (vibe_rt::tty control channel)
//! ```
//!
//! Back-pressure: the kernel queues at most `CHANNEL_QUEUE_MAX` messages per endpoint, so a
//! program writing faster than the terminal reads blocks in its `write`; the terminal reads at
//! most [`READ_BUDGET`] bytes per loop iteration (then paints, handles input, and comes back),
//! so a flood costs bounded memory and never starves the window. Input the program does not
//! read is kept (up to [`INPUT_MAX`]) and sent when its queue has room again.

use alloc::vec::Vec;

use vibe_rt::channel::Channel;
use vibe_rt::process::{Command, Process};
use vibe_rt::tty::{Control, Notice, WinSize};
use vibe_rt::{Error, Result};

/// Output bytes read per loop iteration before painting / handling input again.
pub const READ_BUDGET: usize = 256 * 1024;
/// Unsent input kept while the program does not read (beyond it, input is dropped).
pub const INPUT_MAX: usize = 64 * 1024;

pub struct Session {
    pub proc: Process,
    pub input: Channel,
    pub output: Channel,
    pub ctl: Control,
    /// Input waiting for room in the program's queue.
    pending: Vec<u8>,
    /// The program declared CATCH_INTERRUPT (Ctrl-C is delivered, not fatal).
    catches: bool,
    /// The program side of the output stream is closed and drained.
    pub output_closed: bool,
    pub ctl_closed: bool,
    buf: Vec<u8>,
    crlf: Vec<u8>,
    /// The last WINSIZE that could not be sent (queue full), retried later.
    winsize: Option<WinSize>,
}

/// What [`Session::read_output`] found.
pub struct Read {
    pub bytes: usize,
}

impl Session {
    /// Starts `path args` with fresh channels as its terminal.
    pub fn spawn(path: &str, args: &[&str], size: WinSize) -> Result<Session> {
        let (input, child_in) = Channel::create()?;
        let (output, child_out) = Channel::create()?;
        let (ctl, child_ctl) = Control::pair()?;
        // Before the program runs, so it is the first thing it reads.
        let _ = ctl.send(Notice::WinSize(size));
        let proc = Command::new(path)
            .args(args.iter().copied())
            .handle(child_in.into_handle())
            .handle(child_out.into_handle())
            .handle(child_ctl)
            .spawn()?;
        Ok(Session {
            proc,
            input,
            output,
            ctl,
            pending: Vec::new(),
            catches: false,
            output_closed: false,
            ctl_closed: false,
            buf: Vec::with_capacity(4096),
            crlf: Vec::new(),
            winsize: None,
        })
    }

    /// Reads program output into `feed` (after `\n` → `\r\n`), up to [`READ_BUDGET`] bytes.
    pub fn read_output(&mut self, mut feed: impl FnMut(&[u8])) -> Read {
        let mut total = 0;
        let mut hs = Vec::new();
        while total < READ_BUDGET {
            match self.output.read(&mut self.buf, &mut hs) {
                Ok(()) => {
                    total += self.buf.len();
                    onlcr(&self.buf, &mut self.crlf);
                    feed(&self.crlf);
                }
                Err(Error::SHOULD_WAIT) => return Read { bytes: total },
                Err(_) => {
                    self.output_closed = true;
                    return Read { bytes: total };
                }
            }
        }
        // Budget spent: the (level-triggered) watch brings us back after a frame.
        Read { bytes: total }
    }

    /// Sends input bytes (keys, paste, terminal replies) to the program.
    pub fn send(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if self.pending.is_empty() {
            match self.input.write(data, &mut Vec::new()) {
                Ok(()) => return,
                Err(Error::SHOULD_WAIT) => {}
                Err(_) => return, // the program is gone
            }
        }
        let room = INPUT_MAX.saturating_sub(self.pending.len());
        self.pending
            .extend_from_slice(&data[..data.len().min(room)]);
    }

    /// True while input waits for room (watch the input channel for `WRITABLE`).
    pub fn blocked(&self) -> bool {
        !self.pending.is_empty() || self.winsize.is_some()
    }

    /// Retries what could not be sent.
    pub fn flush(&mut self) {
        if let Some(ws) = self.winsize.take() {
            self.set_size(ws);
        }
        while !self.pending.is_empty() {
            let n = self.pending.len().min(vibe_rt::abi::limits::MSG_BYTES_MAX);
            match self.input.write(&self.pending[..n], &mut Vec::new()) {
                Ok(()) => {
                    self.pending.drain(..n);
                }
                Err(Error::SHOULD_WAIT) => return,
                Err(_) => {
                    self.pending.clear();
                    return;
                }
            }
        }
    }

    pub fn set_size(&mut self, ws: WinSize) {
        if self.ctl.send(Notice::WinSize(ws)) == Err(Error::SHOULD_WAIT) {
            self.winsize = Some(ws);
        }
    }

    /// Reads the program's control messages.
    pub fn read_control(&mut self) {
        loop {
            match self.ctl.try_recv() {
                Ok(Some(Notice::CatchInterrupt(on))) => self.catches = on,
                Ok(Some(_)) => {}
                Ok(None) => return,
                Err(_) => {
                    self.ctl_closed = true;
                    return;
                }
            }
        }
    }

    /// Ctrl-C: delivered to a program that catches it, otherwise the program is terminated.
    pub fn interrupt(&mut self) {
        self.read_control();
        if self.catches && self.ctl.send(Notice::Interrupt).is_ok() {
            return;
        }
        let _ = self.proc.kill();
    }
}

/// `\n` → `\r\n` (the output translation a tty layer would do).
fn onlcr(src: &[u8], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(src.len() + src.len() / 16);
    let mut rest = src;
    while let Some(i) = rest.iter().position(|&b| b == b'\n') {
        out.extend_from_slice(&rest[..i]);
        out.extend_from_slice(b"\r\n");
        rest = &rest[i + 1..];
    }
    out.extend_from_slice(rest);
}
