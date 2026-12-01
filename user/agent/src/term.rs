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
use vibe_rt::process;
use vibe_rt::time::Instant;
use vibe_rt::tty::{Control, Notice};

/// Buffered output (flushed explicitly, before every wait).
pub struct Out {
    s: Option<Stream>,
    buf: Vec<u8>,
    /// The last byte written was a line break (or nothing was written yet).
    pub at_line_start: bool,
}

impl Out {
    pub fn str(&mut self, s: &str) {
        if let Some(&b) = s.as_bytes().last() {
            self.at_line_start = b == b'\n';
        }
        self.buf.extend_from_slice(s.as_bytes());
        if self.buf.len() >= 8192 {
            self.flush();
        }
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
    /// Inside an escape sequence (arrow keys...): skip it.
    esc: u8,
    /// The previous line ended with CR (a following LF belongs to it).
    after_cr: bool,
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
            esc: 0,
            after_cr: false,
        },
        Out {
            s: out,
            buf: Vec::new(),
            at_line_start: true,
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
    fn read_available(&mut self) {
        let Some(s) = &mut self.s else { return };
        let mut b = [0u8; 512];
        loop {
            match s.try_read(&mut b) {
                Ok(0) => {
                    self.eof = true;
                    return;
                }
                Ok(n) => self.pending.extend_from_slice(&b[..n]),
                Err(Error::SHOULD_WAIT) => return,
                Err(_) => {
                    self.eof = true;
                    return;
                }
            }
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

    /// Reads a line, echoing it: printable text, Backspace, Ctrl-U (erase the line), Enter;
    /// Ctrl-D on an empty line is the end; arrow keys and other escape sequences are
    /// ignored (the shell's full line editor will replace this when it is shared).
    pub fn read_line(&mut self, out: &mut Out) -> Line {
        let mut line: Vec<u8> = Vec::new();
        loop {
            out.flush();
            match self.more() {
                Some(Wake::Interrupt) => {
                    out.str("^C\n");
                    return Line::Interrupted;
                }
                Some(_) => {
                    if !line.is_empty() {
                        out.str("\n");
                        return Line::Text(String::from_utf8_lossy(&line).into_owned());
                    }
                    return Line::Eof;
                }
                None => {}
            }
            let bytes = core::mem::take(&mut self.pending);
            for (i, &b) in bytes.iter().enumerate() {
                let used = i + 1;
                if self.esc > 0 {
                    // ESC [ params final, or ESC O x, or ESC x.
                    match (self.esc, b) {
                        (1, b'[') => self.esc = 2,
                        (1, b'O') => self.esc = 3,
                        (2, 0x40..=0x7e) | (1, _) | (3, _) => self.esc = 0,
                        _ => {}
                    }
                    continue;
                }
                if self.after_cr {
                    self.after_cr = false;
                    if b == b'\n' {
                        continue;
                    }
                }
                match b {
                    b'\r' | b'\n' => {
                        self.after_cr = b == b'\r';
                        out.str("\n");
                        self.pending.extend_from_slice(&bytes[used..]);
                        return Line::Text(String::from_utf8_lossy(&line).into_owned());
                    }
                    0x7f | 0x08 => {
                        // Remove one UTF-8 character.
                        while let Some(c) = line.pop() {
                            if c & 0xc0 != 0x80 {
                                break;
                            }
                        }
                        out.str("\x08 \x08");
                    }
                    0x15 => {
                        let chars = String::from_utf8_lossy(&line).chars().count();
                        for _ in 0..chars {
                            out.str("\x08 \x08");
                        }
                        line.clear();
                    }
                    0x04 if line.is_empty() => {
                        self.pending.extend_from_slice(&bytes[used..]);
                        return Line::Eof;
                    }
                    0x1b => self.esc = 1,
                    b'\t' => {
                        line.push(b' ');
                        out.str(" ");
                    }
                    0..=0x1f => {}
                    _ => {
                        line.push(b);
                        if let Ok(s) = core::str::from_utf8(core::slice::from_ref(&b)) {
                            out.str(s);
                        } else {
                            // Part of a UTF-8 sequence: echo it once complete.
                            if let Some(c) = complete_char(&line) {
                                out.str(c);
                            }
                        }
                    }
                }
            }
        }
    }

    /// One answer key for a question (`y`, `n`, `a`...), lower-cased; `None` for Ctrl-C or
    /// the end of input.
    pub fn read_key(&mut self, out: &mut Out) -> Option<u8> {
        loop {
            out.flush();
            if self.more().is_some() {
                return None;
            }
            while !self.pending.is_empty() {
                let b = self.pending.remove(0);
                if self.esc > 0 {
                    match (self.esc, b) {
                        (1, b'[') => self.esc = 2,
                        (1, b'O') => self.esc = 3,
                        (2, 0x40..=0x7e) | (1, _) | (3, _) => self.esc = 0,
                        _ => {}
                    }
                    continue;
                }
                match b {
                    0x1b => self.esc = 1,
                    0x04 => return None,
                    b'\r' | b'\n' | b' ' => {}
                    b => return Some(b.to_ascii_lowercase()),
                }
            }
        }
    }
}

/// The last character of `line` if its UTF-8 sequence just completed.
fn complete_char(line: &[u8]) -> Option<&str> {
    let start = line.iter().rposition(|&c| c & 0xc0 != 0x80)?;
    core::str::from_utf8(&line[start..]).ok()
}
