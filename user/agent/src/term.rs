//! The terminal side: buffered output, input with a minimal line editor, and Ctrl-C.
//!
//! The streams follow `vibe_rt::tty`: startup handle 0 = input, 1 = output, then an optional
//! control channel. With a control channel (the GUI terminal, or a shell that gave this job
//! its own) the agent declares CATCH_INTERRUPT, so Ctrl-C arrives as a notice and cancels the
//! current request or tool instead of killing the program. Without one (serial console),
//! Ctrl-C is the `0x03` byte on the input. Nothing here polls: every wait is one
//! `wait_many` on the handles that matter, with a deadline only when there is something to
//! time out.

use alloc::string::String;
use alloc::vec::Vec;

use vibe_rt::Error;
use vibe_rt::abi::{WaitItem, obj, signals};
use vibe_rt::handle::{wait_item, wait_many};
use vibe_rt::io::Stream;
use vibe_rt::lineedit::{Editor, Event, NoComplete};
use vibe_rt::process;
use vibe_rt::secret::{self, SecretBuf};
use vibe_rt::time::{Duration, Instant};
use vibe_rt::tty::{Control, Notice};

/// Buffered output (flushed explicitly, before every wait).
pub struct Out {
    s: Option<Stream>,
    buf: Vec<u8>,
    /// The last byte written was a line break (or nothing was written yet).
    pub at_line_start: bool,
    /// The error stream the parent declared, if any (warnings and errors go there).
    err: Option<Stream>,
}

impl Out {
    /// Writes a whole message to the error stream; `false` (nothing written) if there is
    /// none. The output is flushed first, so the two stay in order where they meet.
    pub fn err_msg(&mut self, s: &str) -> bool {
        if self.err.is_none() {
            return false;
        }
        self.flush();
        if let Some(e) = &mut self.err {
            // A closed error stream drops the message.
            let _ = e.write(s.as_bytes());
        }
        true
    }

    /// A message: to the error stream if there is one, else with the output.
    pub fn message(&mut self, s: &str) {
        if !self.err_msg(s) {
            self.str(s);
        }
    }

    pub fn str(&mut self, s: &str) {
        if let Some(&b) = s.as_bytes().last() {
            self.at_line_start = b == b'\n';
        }
        self.buf.extend_from_slice(s.as_bytes());
        if self.buf.len() >= 8192 {
            self.flush();
        }
    }

    /// Bytes from the line editor (it tracks the cursor itself).
    pub fn raw(&mut self, b: &[u8]) {
        self.buf.extend_from_slice(b);
    }

    /// An escape sequence (colours): written without moving the cursor.
    pub fn esc(&mut self, s: &str) {
        self.buf.extend_from_slice(s.as_bytes());
    }

    /// Starts a new line unless already at the start of one.
    pub fn line_break(&mut self) {
        if !self.at_line_start {
            self.str("\n");
        }
    }

    pub fn flush(&mut self) {
        if self.buf.is_empty() {
            return;
        }
        match &mut self.s {
            Some(s) => {
                let _ = s.write(&self.buf);
            }
            None => {
                for c in self.buf.chunks(vibe_rt::abi::limits::DEBUG_WRITE_MAX) {
                    let _ = vibe_rt::sys::debug_write(c);
                }
            }
        }
        self.buf.clear();
    }
}

impl core::fmt::Write for Out {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        self.str(s);
        Ok(())
    }
}

/// How long input must stay quiet after a secret prompt before it is taken again.
pub const SECRET_QUIET: Duration = Duration::from_millis(250);

/// How long input must stay quiet before an approval question is shown (what arrives
/// meanwhile is dropped: [`In::discard_typeahead`]).
pub const ANSWER_QUIET: Duration = Duration::from_millis(250);

/// Why a wait ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wake {
    /// The extra handle has signals.
    Ready,
    /// Ctrl-C.
    Interrupt,
    /// The deadline passed.
    Timeout,
    /// The terminal is gone (input closed and no control channel, or the channel closed).
    Hangup,
}

/// Input, the control channel, and keys typed ahead.
pub struct In {
    s: Option<Stream>,
    ctl: Option<Control>,
    pending: Vec<u8>,
    eof: bool,
    /// The prompt's line editor (the shell's), with its history.
    editor: Editor,
    /// Terminal width from the last WINSIZE.
    cols: usize,
}

/// What [`In::read_answer`] read.
pub enum Reply {
    /// A typed line (at most 16 printable ASCII characters; `?` for anything longer).
    Line(String),
    /// A bracketed paste: never an answer.
    Paste,
}

pub enum Line {
    Text(String),
    Eof,
    Interrupted,
}

pub fn open() -> (In, Out) {
    let input = process::take_startup_handle(0).and_then(|h| Stream::new(h).ok());
    let out = process::take_startup_handle(1).and_then(|h| Stream::new(h).ok());
    let ctl = Control::from_startup();
    if let Some(c) = &ctl {
        let _ = c.send(Notice::CatchInterrupt(true));
    }
    (
        In {
            s: input,
            ctl,
            pending: Vec::new(),
            eof: false,
            editor: Editor::new(80),
            cols: 80,
        },
        Out {
            s: out,
            buf: Vec::new(),
            at_line_start: true,
            err: process::take_stderr().and_then(|h| Stream::new(h).ok()),
        },
    )
}

impl In {
    /// A GUI terminal (or a shell job in one): colours are welcome.
    pub fn is_terminal(&self) -> bool {
        self.ctl.is_some()
    }

    pub fn has_input(&self) -> bool {
        self.s.is_some() && !self.eof
    }

    /// The input handle is a console object (serial): plain text only.
    pub fn is_console(&self) -> bool {
        self.s
            .as_ref()
            .is_some_and(|s| s.handle().info().is_ok_and(|i| i.obj_type == obj::CONSOLE))
    }

    /// Waits for any of `extra` (wait items with their signals), Ctrl-C, or `deadline`.
    /// Input bytes that arrive meanwhile on the serial console are kept for later (except
    /// Ctrl-C).
    pub fn wait(&mut self, extra: &[WaitItem], deadline: Option<Instant>) -> Wake {
        loop {
            if let Some(w) = self.poll_interrupt() {
                return w;
            }
            let mut items: [WaitItem; 4] = [WaitItem::default(); 4];
            let mut n = extra.len().min(3);
            items[..n].copy_from_slice(&extra[..n]);
            let watch_input = self.ctl.is_none() && self.has_input();
            if let Some(c) = &self.ctl {
                items[n] = wait_item(c, Control::SIGNALS);
                n += 1;
            } else if watch_input {
                items[n] = wait_item(
                    self.s.as_ref().unwrap(),
                    signals::READABLE | signals::PEER_CLOSED,
                );
                n += 1;
            }
            if n == 0 {
                // Nothing to wait for but time.
                match deadline {
                    Some(d) => {
                        vibe_rt::time::sleep_until(d);
                        return Wake::Timeout;
                    }
                    None => return Wake::Hangup,
                }
            }
            match wait_many(&mut items[..n], deadline) {
                Err(Error::TIMED_OUT) => return Wake::Timeout,
                Err(_) => return Wake::Hangup,
                Ok(_) => {}
            }
            if items[..extra.len().min(3)].iter().any(|i| i.observed != 0) {
                // Still look at Ctrl-C first: it wins over data.
                if let Some(w) = self.poll_interrupt() {
                    return w;
                }
                return Wake::Ready;
            }
        }
    }

    /// Ctrl-C pending? (control notice, or `0x03` in serial input). Consumes it.
    fn poll_interrupt(&mut self) -> Option<Wake> {
        if let Some(c) = &mut self.ctl {
            loop {
                match c.try_recv() {
                    Ok(Some(Notice::Interrupt)) => return Some(Wake::Interrupt),
                    Ok(Some(Notice::WinSize(w))) => self.cols = (w.cols as usize).max(2),
                    Ok(Some(_)) => {}
                    Ok(None) => return None,
                    Err(_) => {
                        self.ctl = None;
                        return Some(Wake::Hangup);
                    }
                }
            }
        }
        if self.has_input() {
            self.read_available();
            if let Some(i) = self.pending.iter().position(|&b| b == 0x03) {
                self.pending.drain(..=i);
                return Some(Wake::Interrupt);
            }
        }
        None
    }

    /// Reads what the input has now (without blocking) into `pending`.
    /// Input can be a key typed at the hidden prompt: the pending buffer grows only by moving
    /// to a new allocation and erasing the old one, and the read buffer is erased after use.
    fn read_available(&mut self) {
        let Some(s) = &mut self.s else { return };
        let mut b = [0u8; 512];
        loop {
            match s.try_read(&mut b) {
                Ok(0) => {
                    self.eof = true;
                    break;
                }
                Ok(n) => {
                    secret::reserve_wiped(&mut self.pending, n);
                    self.pending.extend_from_slice(&b[..n]);
                }
                Err(Error::SHOULD_WAIT) => break,
                Err(_) => {
                    self.eof = true;
                    break;
                }
            }
        }
        for x in &mut b {
            // SAFETY: a valid, aligned, exclusively borrowed byte.
            unsafe { core::ptr::write_volatile(x, 0) };
        }
    }

    /// Waits for more input (or Ctrl-C).
    fn more(&mut self) -> Option<Wake> {
        loop {
            if let Some(w) = self.poll_interrupt() {
                return Some(w);
            }
            if !self.pending.is_empty() {
                return None;
            }
            if !self.has_input() {
                return Some(Wake::Hangup);
            }
            let s = self.s.as_ref().unwrap();
            let mut items = [
                wait_item(s, signals::READABLE | signals::PEER_CLOSED),
                WaitItem::default(),
            ];
            let n = match &self.ctl {
                Some(c) => {
                    items[1] = wait_item(c, Control::SIGNALS);
                    2
                }
                None => 1,
            };
            if wait_many(&mut items[..n], None).is_err() {
                return Some(Wake::Hangup);
            }
            self.read_available();
        }
    }

    /// Reads a line with the shell's line editor (`vibe_rt::lineedit`: editing keys,
    /// history; Ctrl-C abandons the line, Ctrl-D on an empty line is the end).
    pub fn read_line(&mut self, out: &mut Out, prompt: &str) -> Line {
        let mut buf = Vec::new();
        self.editor.set_cols(self.cols, &mut buf);
        self.editor.start(prompt, &mut buf);
        loop {
            if !self.pending.is_empty() {
                let (ev, used) = self
                    .editor
                    .feed_bytes(&self.pending, &mut buf, &mut NoComplete);
                self.pending.drain(..used);
                out.raw(&buf);
                buf.clear();
                match ev {
                    Event::Line(l) => {
                        out.at_line_start = true;
                        return Line::Text(l);
                    }
                    Event::Interrupt => {
                        out.at_line_start = true;
                        return Line::Interrupted;
                    }
                    Event::Eof => return Line::Eof,
                    Event::Pending => {}
                }
            }
            out.raw(&buf);
            buf.clear();
            out.flush();
            let cols = self.cols;
            match self.more() {
                Some(Wake::Interrupt) => {
                    self.editor.interrupt(&mut buf);
                    out.raw(&buf);
                    out.at_line_start = true;
                    return Line::Interrupted;
                }
                Some(_) => return Line::Eof,
                None => {}
            }
            if self.cols != cols {
                self.editor.set_cols(self.cols, &mut buf);
            }
        }
    }

    /// Reads a secret up to Enter: nothing is echoed, no line editor, no history. Backspace
    /// removes the last byte, Ctrl-U everything, escape sequences (arrows) and other control
    /// bytes are ignored; at most `max` bytes are kept (one more marks it too long). `None`
    /// for Ctrl-C or the end of input.
    ///
    /// A paste is taken whole when the terminal brackets it (mode 2004, turned on for the
    /// prompt only): line breaks before and after the pasted text are dropped, one inside it
    /// makes the secret invalid (a space, which no key holds).
    ///
    /// Whatever ends the prompt, everything typed or pasted after that point is a part of
    /// the secret or of a paste that went wrong (a leading line break, a second line, a
    /// Ctrl-C in the middle): it must never reach the line editor, the model or the session
    /// log. So every byte still held is erased and dropped, and then input keeps being
    /// erased and dropped until it has been quiet for [`SECRET_QUIET`] (a paste can arrive
    /// in several messages: the rest of it may come after the prompt ended).
    pub fn read_secret(&mut self, out: &mut Out, max: usize) -> Option<SecretBuf> {
        let bracket = self.is_terminal();
        if bracket {
            out.esc("\x1b[?2004h");
        }
        let r = self.read_secret_line(out, max);
        if bracket {
            out.esc("\x1b[?2004l");
        }
        out.flush();
        self.discard_after_secret();
        r
    }

    fn read_secret_line(&mut self, out: &mut Out, max: usize) -> Option<SecretBuf> {
        let mut s = SecretBuf::with_capacity(max + 1);
        // 0: plain; 1: after ESC; 2: in a CSI (`param` collects its number); 3: after ESC O.
        let mut esc = 0u8;
        let mut param: u32 = 0;
        let mut in_paste = false;
        // In a paste, a line break after some of the secret: more text after it is invalid.
        let mut paste_break = false;
        loop {
            out.flush();
            if self.more().is_some() {
                out.str("^C\n");
                return None;
            }
            let mut used = 0;
            let mut end = None;
            for &b in self.pending.iter() {
                used += 1;
                if esc > 0 {
                    match (esc, b) {
                        (1, b'[') => {
                            esc = 2;
                            param = 0;
                        }
                        (1, b'O') => esc = 3,
                        (2, b'0'..=b'9') => {
                            param = (param * 10 + (b - b'0') as u32).min(10_000);
                        }
                        (2, b'~') => {
                            esc = 0;
                            match param {
                                200 => {
                                    in_paste = true;
                                    paste_break = false;
                                }
                                201 => in_paste = false,
                                _ => {}
                            }
                        }
                        (2, 0x40..=0x7e) | (1, _) | (3, _) => esc = 0,
                        _ => {}
                    }
                    continue;
                }
                match b {
                    0x1b => esc = 1,
                    b'\r' | b'\n' if in_paste => paste_break = !s.is_empty(),
                    b'\r' | b'\n' => {
                        end = Some(true);
                        break;
                    }
                    0x03 => {
                        end = Some(false);
                        break;
                    }
                    0x04 if s.is_empty() => {
                        end = Some(false);
                        break;
                    }
                    0x7f | 0x08 => {
                        s.pop();
                    }
                    0x15 => s.clear(),
                    b if b < 0x20 => {}
                    b => {
                        if in_paste && paste_break {
                            // Two lines pasted: not a key.
                            let _ = s.push(b" ");
                            paste_break = false;
                        }
                        // Full: one byte past `max` is kept, so the caller sees it too long.
                        let _ = s.push(&[b]);
                    }
                }
            }
            for b in &mut self.pending[..used] {
                // SAFETY: a valid, aligned, exclusively borrowed byte.
                unsafe { core::ptr::write_volatile(b, 0) };
            }
            self.pending.drain(..used);
            match end {
                Some(true) => {
                    out.str("\n");
                    return Some(s);
                }
                Some(false) => {
                    out.str("^C\n");
                    return None;
                }
                None => {}
            }
        }
    }

    /// Erases and drops all input held here and in the stream, then keeps doing so until
    /// the input has been quiet for [`SECRET_QUIET`] (see [`In::read_secret`]). One wait
    /// with a deadline per arrival: nothing polls.
    fn discard_after_secret(&mut self) {
        loop {
            secret::wipe(&mut self.pending);
            if let Some(s) = &mut self.s {
                s.erase_buffered();
            }
            if self.eof {
                return;
            }
            let Some(s) = &self.s else { return };
            match s.handle().wait(
                signals::READABLE | signals::PEER_CLOSED,
                Some(Instant::after(SECRET_QUIET)),
            ) {
                Ok(_) => self.read_available(),
                Err(_) => return,
            }
        }
    }

    /// Call right before showing a question that [`In::read_answer`] answers: erases and drops
    /// the input typed ahead (held here or buffered in the stream), then keeps dropping
    /// arrivals until the input has been quiet for [`ANSWER_QUIET`], so that only a key
    /// pressed after the question is shown answers it. The wait covers a paste or a line
    /// still arriving (they come in bursts much closer together); a typist who goes on
    /// typing delays the question until they stop. `Some` for Ctrl-C (or the input gone)
    /// meanwhile: the question is cancelled.
    pub fn discard_typeahead(&mut self) -> Option<Wake> {
        loop {
            if let Some(w) = self.poll_interrupt() {
                return Some(w);
            }
            secret::wipe(&mut self.pending);
            if let Some(s) = &mut self.s {
                s.erase_buffered();
            }
            if !self.has_input() {
                return None;
            }
            let s = self.s.as_ref().unwrap();
            let mut items = [
                wait_item(s, signals::READABLE | signals::PEER_CLOSED),
                WaitItem::default(),
            ];
            let n = match &self.ctl {
                Some(c) => {
                    items[1] = wait_item(c, Control::SIGNALS);
                    2
                }
                None => 1,
            };
            match wait_many(&mut items[..n], Some(Instant::after(ANSWER_QUIET))) {
                Err(Error::TIMED_OUT) => return None,
                Err(_) => return Some(Wake::Hangup),
                Ok(_) => {}
            }
        }
    }

    /// The reply to a question: a line typed and ended with Enter (shown as typed;
    /// Backspace edits). `None` for Ctrl-C or the end of input. A bracketed paste (mode 2004
    /// is on while this reads) is never a reply, whatever it holds: [`Reply::Paste`] as soon
    /// as it ends, its content dropped. Escape sequences (arrows) and other control bytes
    /// are ignored. Show the question after [`In::discard_typeahead`].
    pub fn read_answer(&mut self, out: &mut Out) -> Option<Reply> {
        let bracket = self.is_terminal();
        if bracket {
            out.esc("\x1b[?2004h");
        }
        let r = self.read_answer_line(out);
        if bracket {
            out.esc("\x1b[?2004l");
        }
        out.flush();
        r
    }

    fn read_answer_line(&mut self, out: &mut Out) -> Option<Reply> {
        // Longer than any valid answer: what is typed beyond it only makes the line wrong.
        const MAX: usize = 16;
        let mut line = String::new();
        let mut long = false;
        // 0: plain; 1: after ESC; 2: in a CSI (`param` collects its number); 3: after ESC O.
        let mut esc = 0u8;
        let mut param: u32 = 0;
        let mut in_paste = false;
        loop {
            out.flush();
            if self.more().is_some() {
                out.str("^C\n");
                return None;
            }
            let mut used = 0;
            let mut end = None;
            for &b in self.pending.iter() {
                used += 1;
                if esc > 0 {
                    match (esc, b) {
                        (1, b'[') => {
                            esc = 2;
                            param = 0;
                        }
                        (1, b'O') => esc = 3,
                        (2, b'0'..=b'9') => {
                            param = (param * 10 + (b - b'0') as u32).min(10_000);
                        }
                        (2, b'~') => {
                            esc = 0;
                            match param {
                                200 => in_paste = true,
                                201 if in_paste => {
                                    end = Some(Some(Reply::Paste));
                                    break;
                                }
                                _ => {}
                            }
                        }
                        (2, 0x40..=0x7e) | (1, _) | (3, _) => esc = 0,
                        _ => {}
                    }
                    continue;
                }
                match b {
                    0x1b => esc = 1,
                    _ if in_paste => {}
                    b'\r' | b'\n' => {
                        end = Some(Some(Reply::Line(if long {
                            String::from("?")
                        } else {
                            core::mem::take(&mut line)
                        })));
                        break;
                    }
                    0x04 => {
                        end = Some(None);
                        break;
                    }
                    0x7f | 0x08 => {
                        if line.pop().is_some() {
                            out.raw(b"\x08 \x08");
                        }
                    }
                    b if b < 0x20 => {}
                    b => {
                        if line.len() < MAX && b.is_ascii() {
                            line.push(b as char);
                            out.raw(&[b]);
                        } else {
                            long = true;
                        }
                    }
                }
            }
            self.pending.drain(..used);
            match end {
                Some(Some(r)) => {
                    out.str("\n");
                    return Some(r);
                }
                Some(None) => {
                    out.str("^D\n");
                    return None;
                }
                None => {}
            }
        }
    }
}
