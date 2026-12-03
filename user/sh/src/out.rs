//! Buffered output: one write (one channel message) per batch instead of one per formatted
//! fragment. The shell flushes ([`crate::Shell::flush_out`]) before it blocks, before it starts
//! a program, at the end of a command line and when the buffer is large; a flush to a channel
//! never blocks without also watching for Ctrl-C.
//!
//! The output is a stream (the shell's own, a file, a pipe) or a capture: the text of a
//! command substitution, collected in a [`Sink`] (programs started inside it write to a
//! channel the shell drains into the sink while it waits).
//!
//! **Two streams.** What runs in the shell has an output ([`crate::Shell::out`], stream 1)
//! and an error stream ([`crate::Shell::err`], stream 2): `None` while both are the same
//! [`Out`] — the shell started without an error stream, and every redirection that joins
//! them (`2>&1`) — so messages and output then share one buffer, in order, exactly as with
//! one stream. A redirection of the output alone moves the old one into the error slot, so
//! messages still go where they went. An error stream that is gone (or abandoned after a
//! Ctrl-C) drops what is written to it: it never stops the shell.
//!
//! **Order.** When the two are apart, the shell writes them in the order it produced them:
//! a message first sends the output buffered before it ([`crate::Shell::eout`]), then goes
//! out itself at once ([`crate::Shell::out_check`]), so the error buffer is empty between
//! messages. Messages are rare: a loop that only prints still writes in batches; a `set -x`
//! loop writes once per line. (Order across programs, or over SSH, is not the shell's.)

use alloc::vec::Vec;
use core::fmt;

use vibe_rt::abi::obj;
use vibe_rt::channel::Channel;
use vibe_rt::io::Stream;
use vibe_rt::{Error, Handle, Result};

/// Flush when this much is buffered.
pub const FLUSH_AT: usize = 32 * 1024;

pub enum Target {
    Stream(Stream),
    /// A command substitution: index in the shell's sinks.
    Capture(usize),
    /// `> /dev/null`: dropped.
    Null,
}

pub struct Out {
    pub t: Target,
    pub buf: Vec<u8>,
    /// Last byte written (to know whether the output ends a line).
    pub last: u8,
    /// The reader is gone (`PEER_CLOSED`): nothing more can be written.
    pub broken: bool,
    /// A channel (writes may have to wait for room).
    pub chan: bool,
    /// The shell's own output (its terminal, usually), not a redirection or a pipe: after a
    /// Ctrl-C only this one is still written to (`^C`); what is left for the others is
    /// dropped, never waited for (their reader may be a stage that does not read).
    pub own: bool,
}

impl Out {
    pub fn stream(s: Stream) -> Out {
        let chan = s.handle().info().is_ok_and(|i| i.obj_type == obj::CHANNEL);
        Out {
            t: Target::Stream(s),
            buf: Vec::new(),
            last: b'\n',
            broken: false,
            chan,
            own: false,
        }
    }

    pub fn null() -> Out {
        Out::capture(0).with(Target::Null)
    }

    fn with(mut self, t: Target) -> Out {
        self.t = t;
        self
    }

    pub fn capture(i: usize) -> Out {
        Out {
            t: Target::Capture(i),
            buf: Vec::new(),
            last: b'\n',
            broken: false,
            chan: false,
            own: false,
        }
    }

    pub fn push(&mut self, data: &[u8]) {
        if let Some(&b) = data.last() {
            self.last = b;
        }
        if !matches!(self.t, Target::Null) {
            self.buf.extend_from_slice(data);
        }
    }
}

impl fmt::Write for Out {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.push(s.as_bytes());
        Ok(())
    }
}

impl Drop for Out {
    /// A last resort: the shell flushes before it lets go of an output.
    fn drop(&mut self) {
        if let Target::Stream(s) = &mut self.t
            && !self.buf.is_empty()
            && !self.broken
        {
            let _ = s.write(&self.buf);
        }
    }
}

/// What a command substitution printed, at most `max` bytes (or, for `> /dev/null`, what
/// a program writes there, dropped).
pub struct Sink {
    pub data: Vec<u8>,
    /// More than `max` was printed.
    pub over: bool,
    max: usize,
    discard: bool,
    /// For programs: the write end they get, the read end the shell drains.
    pub chan: Option<(Handle, Stream)>,
}

impl Sink {
    pub fn new(max: usize) -> Sink {
        Sink {
            data: Vec::new(),
            over: false,
            max,
            discard: false,
            chan: None,
        }
    }

    /// A program's `> /dev/null`: drained, dropped.
    pub fn null() -> Sink {
        let mut s = Sink::new(0);
        s.discard = true;
        s
    }

    pub fn push(&mut self, b: &[u8]) {
        if self.discard {
            return;
        }
        let room = self.max.saturating_sub(self.data.len());
        if b.len() > room {
            self.over = true;
        }
        self.data.extend_from_slice(&b[..b.len().min(room)]);
    }

    /// The write end for a program, made on first use.
    pub fn writer(&mut self) -> Result<&Handle> {
        if self.chan.is_none() {
            let (w, r) = Channel::create()?;
            self.chan = Some((w.into_handle(), Stream::new(r.into_handle())?));
        }
        Ok(&self.chan.as_ref().ok_or(Error::INVALID)?.0)
    }

    /// Takes what the programs wrote so far (bounded per call).
    pub fn drain(&mut self) {
        let Some((_, r)) = self.chan.as_mut() else {
            return;
        };
        let mut b = [0u8; 4096];
        let mut moved = Vec::new();
        for _ in 0..1024 {
            match r.try_read(&mut b) {
                Ok(n) if n > 0 => moved.extend_from_slice(&b[..n]),
                _ => break,
            }
        }
        self.push(&moved);
    }
}

/// Why a channel write stopped.
enum Chan {
    Done,
    /// Ctrl-C: not this output's turn any more.
    Abandoned,
    /// The reader is gone (or another error).
    Broken,
}

impl crate::Shell {
    /// Where messages go: the error stream, else the output. When they are apart, the
    /// output buffered so far goes first (see the module docs: order); the caller ends the
    /// message with [`Shell::out_check`], which sends it.
    pub fn eout(&mut self) -> &mut Out {
        if self.err.is_some() && !self.out.buf.is_empty() {
            self.flush_slot(false);
        }
        match &mut self.err {
            Some(e) => e,
            None => &mut self.out,
        }
    }

    /// Writes to the output of what runs in the shell. `Err` when it cannot go anywhere any
    /// more (the reader is gone, or Ctrl-C): the writer should stop.
    pub fn write_out(&mut self, data: &[u8]) -> Result<()> {
        if self.out.broken || self.interrupted {
            return Err(Error::PEER_CLOSED);
        }
        self.out.push(data);
        if self.out.buf.len() >= FLUSH_AT && !self.flush_out() {
            return Err(Error::PEER_CLOSED);
        }
        Ok(())
    }

    /// After formatted output ([`out!`], [`eout!`]): sends a message written to a separate
    /// error stream; flushes the output when its buffer is large.
    pub fn out_check(&mut self) {
        if self.err.as_ref().is_some_and(|e| !e.buf.is_empty()) {
            self.flush_slot(true);
        }
        if self.out.buf.len() >= FLUSH_AT {
            self.flush_out();
        }
    }

    /// A whole message, written where messages go ([`eout!`] without formatting).
    pub fn emsg(&mut self, m: &[u8]) {
        self.eout().push(m);
        self.out_check();
    }

    /// Sends the buffered output (and messages) on. To a channel, it writes without blocking
    /// and waits for room watching for Ctrl-C (and draining substitutions): a Ctrl-C drops
    /// what was not written yet. `false` if not all of the output could be written (what
    /// the error stream could not take is dropped).
    pub fn flush_out(&mut self) -> bool {
        let ok = self.flush_slot(false);
        if self.err.is_some() {
            self.flush_slot(true);
        }
        ok
    }

    fn slot(&mut self, err: bool) -> &mut Out {
        match &mut self.err {
            Some(e) if err => e,
            _ => &mut self.out,
        }
    }

    fn flush_slot(&mut self, err: bool) -> bool {
        let o = self.slot(err);
        if o.buf.is_empty() {
            return true;
        }
        let buf = core::mem::take(&mut o.buf);
        let ok = match &mut o.t {
            Target::Capture(i) => {
                let i = *i;
                match self.sinks.get_mut(i) {
                    Some(s) => {
                        s.push(&buf);
                        let over = s.over;
                        // Past the limit, like a reader gone: what writes stops.
                        if over {
                            self.slot(err).broken = true;
                        }
                        !over
                    }
                    None => true,
                }
            }
            Target::Null => true,
            Target::Stream(_) if o.broken => false,
            Target::Stream(s) if !o.chan => match s.write(&buf) {
                Ok(()) => true,
                Err(_) => {
                    o.broken = true;
                    false
                }
            },
            Target::Stream(s) => {
                let (raw, own) = (s.handle().raw(), o.own);
                match self.write_chan(raw, &buf, own) {
                    Chan::Done => true,
                    Chan::Abandoned => false,
                    Chan::Broken => {
                        self.slot(err).broken = true;
                        false
                    }
                }
            }
        };
        // Keep the allocation.
        let mut buf = buf;
        buf.clear();
        let o = self.slot(err);
        if o.buf.is_empty() {
            o.buf = buf;
        }
        ok
    }

    fn write_chan(&mut self, raw: u32, data: &[u8], own: bool) -> Chan {
        use vibe_rt::time::{Duration, Instant};
        // After a Ctrl-C (`^C` to the shell's own output) the reader gets a moment, not
        // forever: it may be gone or stuck.
        let mut deadline = None;
        // Half-size messages: a full queue (64 of them) then stays within the process's
        // budget of unread bytes (4 MiB), so the writer waits for room rather than failing.
        for chunk in data.chunks(vibe_rt::abi::limits::MSG_BYTES_MAX / 2) {
            loop {
                if self.interrupted {
                    let d = *deadline.get_or_insert_with(|| Instant::after(Duration::from_secs(2)));
                    if !own || Instant::now() >= d {
                        return Chan::Abandoned;
                    }
                }
                match vibe_rt::sys::channel_write(raw, chunk, &[]) {
                    Ok(_) => break,
                    Err(Error::SHOULD_WAIT) => {
                        let sig =
                            vibe_rt::abi::signals::WRITABLE | vibe_rt::abi::signals::PEER_CLOSED;
                        if let Some(d) = deadline {
                            let mut w = [vibe_rt::abi::WaitItem {
                                handle: raw,
                                signals: sig,
                                ..Default::default()
                            }];
                            let _ = vibe_rt::handle::wait_many(&mut w, Some(d));
                        } else {
                            // A Ctrl-C while waiting: the next turn abandons this output
                            // unless it is the shell's own (then it tries again, for a while).
                            self.block_on(raw, sig);
                        }
                    }
                    // Unread bytes this process has in channels are over its budget (other
                    // queues hold some): wait for the reader a moment.
                    Err(Error::LIMIT) => {
                        if !self.interrupted && self.check_interrupt() {
                            continue;
                        }
                        vibe_rt::time::sleep(Duration::from_millis(1));
                    }
                    Err(_) => return Chan::Broken,
                }
            }
        }
        Chan::Done
    }
}
