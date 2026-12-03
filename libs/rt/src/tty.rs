//! The terminal **control channel**: how a terminal (or a shell) tells the program it runs the
//! window size and that the user pressed Ctrl-C. vibeOS has no pty layer; this small side
//! channel next to the byte streams replaces `TIOCSWINSZ`, `SIGWINCH` and `SIGINT`.
//!
//! # Convention
//!
//! A program started "in a terminal" gets startup handles `0` = input stream, `1` = output
//! stream (channels carrying bytes, see [`crate::io::Stream`]) and a **control channel**: the
//! first startup handle after those two whose type is `CHANNEL` (normally index 2), the
//! declared error stream excepted ([`crate::process::take_stderr`]).
//! [`Control::from_startup`] finds it. Each channel message is one notice; byte 0 is the op,
//! integers are little-endian, unknown ops and extra trailing bytes are ignored (room to grow):
//!
//! | op | direction | bytes | meaning |
//! |---|---|---|---|
//! | `0x01` WINSIZE | parent → child | `cols:u16 rows:u16 width_px:u16 height_px:u16` | the grid size; sent right after spawn and on every change (the newest one wins) |
//! | `0x02` INTERRUPT | parent → child | — | the user pressed Ctrl-C |
//! | `0x81` CATCH_INTERRUPT | child → parent | `on:u8` | `1`: deliver INTERRUPT to me; `0` (default): kill me instead |
//!
//! **Interrupts.** When the user presses Ctrl-C the terminal does not send the `0x03` byte; it
//! applies the rule "a parent delivers INTERRUPT to a child that declared CATCH_INTERRUPT,
//! and terminates any other child". A shell declares it at start (Ctrl-C cancels the line it
//! edits) and applies the same rule to its foreground job, giving the job a control channel
//! of its own and forwarding WINSIZE to it. A full-screen program that wants Ctrl-C as a key
//! catches INTERRUPT and treats it as one.
//!
//! **Output** written to the terminal goes through `\n` → `\r\n` translation (like the serial
//! console's), so programs write plain `\n`.
//!
//! The channel closing means the other side is gone (hang-up).
//!
//! The parent's side (spawning on fresh streams, the interrupt rule, window sizes, bounded
//! reads) is [`crate::session`]: the GUI terminal, the serial console's shell and the shell's
//! foreground jobs all use it.

use alloc::vec::Vec;

use vibe_abi::{obj, signals};

use crate::channel::Channel;
use crate::error::{Error, Result};
use crate::handle::{AsHandle, Handle};

/// Op byte of [`Notice::WinSize`].
pub const OP_WINSIZE: u8 = 0x01;
/// Op byte of [`Notice::Interrupt`].
pub const OP_INTERRUPT: u8 = 0x02;
/// Op byte of [`Notice::CatchInterrupt`].
pub const OP_CATCH_INTERRUPT: u8 = 0x81;

/// Size of the terminal grid (and of its drawing area in pixels, 0 if unknown).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WinSize {
    pub cols: u16,
    pub rows: u16,
    pub width_px: u16,
    pub height_px: u16,
}

/// One control message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notice {
    WinSize(WinSize),
    Interrupt,
    CatchInterrupt(bool),
}

impl Notice {
    /// Encodes into `buf`; returns the used prefix.
    pub fn encode(self, buf: &mut [u8; 9]) -> &[u8] {
        match self {
            Notice::WinSize(w) => {
                buf[0] = OP_WINSIZE;
                for (i, v) in [w.cols, w.rows, w.width_px, w.height_px].iter().enumerate() {
                    buf[1 + 2 * i..3 + 2 * i].copy_from_slice(&v.to_le_bytes());
                }
                &buf[..9]
            }
            Notice::Interrupt => {
                buf[0] = OP_INTERRUPT;
                &buf[..1]
            }
            Notice::CatchInterrupt(on) => {
                buf[0] = OP_CATCH_INTERRUPT;
                buf[1] = on as u8;
                &buf[..2]
            }
        }
    }

    /// Decodes one message; `None` for unknown ops or truncated messages.
    pub fn decode(m: &[u8]) -> Option<Notice> {
        let u16_at = |i: usize| m.get(i..i + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
        match *m.first()? {
            OP_WINSIZE => Some(Notice::WinSize(WinSize {
                cols: u16_at(1)?,
                rows: u16_at(3)?,
                width_px: u16_at(5)?,
                height_px: u16_at(7)?,
            })),
            OP_INTERRUPT => Some(Notice::Interrupt),
            OP_CATCH_INTERRUPT => Some(Notice::CatchInterrupt(*m.get(1)? != 0)),
            _ => None,
        }
    }
}

/// One end of a control channel (the parent's or the child's: the protocol is symmetric).
#[derive(Debug)]
pub struct Control {
    ch: Channel,
    buf: Vec<u8>,
}

impl Control {
    pub fn new(ch: Channel) -> Control {
        Control {
            ch,
            buf: Vec::new(),
        }
    }

    /// A connected pair: keep the [`Control`], pass the [`Handle`] to the child at spawn
    /// (after its two stream handles).
    pub fn pair() -> Result<(Control, Handle)> {
        let (a, b) = Channel::create()?;
        Ok((Control::new(a), b.into_handle()))
    }

    /// The control channel this process was started with, if any: the first untaken startup
    /// handle from index 2 on whose type is `CHANNEL`, not the declared error stream (take
    /// the stream handles 0 and 1 before or after, it does not matter).
    pub fn from_startup() -> Option<Control> {
        let n = crate::process::startup_handle_count();
        let err = crate::process::stderr_index();
        (2..n)
            .find(|&i| {
                Some(i) != err && crate::process::startup_handle_type(i) == Some(obj::CHANNEL)
            })
            .and_then(crate::process::take_startup_handle)
            .map(|h| Control::new(Channel::from_handle(h)))
    }

    /// Sends a notice without blocking (`SHOULD_WAIT` if the peer's queue is full,
    /// `PEER_CLOSED` if it is gone).
    pub fn send(&self, n: Notice) -> Result<()> {
        let mut b = [0u8; 9];
        self.ch.write(n.encode(&mut b), &mut Vec::new())
    }

    /// The next notice without blocking: `Ok(None)` when nothing (understood) is queued,
    /// `Err(PEER_CLOSED)` once the peer is gone and the queue is empty. Handles that arrive
    /// on the channel are dropped.
    pub fn try_recv(&mut self) -> Result<Option<Notice>> {
        let mut hs = Vec::new();
        loop {
            match self.ch.read(&mut self.buf, &mut hs) {
                Ok(()) => {
                    if let Some(n) = Notice::decode(&self.buf) {
                        return Ok(Some(n));
                    }
                }
                Err(Error::SHOULD_WAIT) => return Ok(None),
                Err(e) => return Err(e),
            }
        }
    }

    /// Signals to wait for incoming notices (and hang-up).
    pub const SIGNALS: u32 = signals::READABLE | signals::PEER_CLOSED;

    pub fn channel(&self) -> &Channel {
        &self.ch
    }
}

impl AsHandle for Control {
    fn as_handle(&self) -> &Handle {
        self.ch.as_handle()
    }
}
