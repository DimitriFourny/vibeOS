//! Interactive support: the line editor on the shell's streams, the `vibe_rt::tty` control
//! channel (window size, Ctrl-C), Tab completion, and running programs with the shell's
//! streams.
//!
//! The line editor runs in every mode (it only echoes plain text unless the line is edited,
//! and typed-ahead input waits in `pending`, so scripted input is never lost). Modes:
//! * **terminal** (a control channel came with the streams — the GUI terminal): colours,
//!   window title, window size from WINSIZE, Ctrl-C as INTERRUPT notices;
//! * otherwise (serial console, tests over channels): plain text only (the serial log must
//!   stay matchable), 80 columns assumed, Ctrl-C as the `0x03` byte.

use alloc::string::String;
use alloc::vec::Vec;

use vibe_rt::abi::{rights, signals};
use vibe_rt::channel::Channel;
use vibe_rt::fs::{self, path};
use vibe_rt::handle::{wait_item, wait_many};
use vibe_rt::process::{Command, Process};
use vibe_rt::tty::{Control, Notice, WinSize};
use vibe_rt::{Error, Result};

use crate::Shell;
use vibe_rt::lineedit::{Complete, Editor, Event};

pub struct Term {
    /// Control channel from the terminal (terminal mode).
    pub ctl: Option<Control>,
    pub editor: Editor,
    pub size: WinSize,
    /// Colours (and the window title) on: terminal mode.
    pub color: bool,
    /// Control channel of the running foreground job, and whether it catches Ctrl-C.
    job: Option<Control>,
    job_catches: bool,
    scratch: Vec<u8>,
}

impl Term {
    /// Looks at the startup handles to pick the mode.
    pub fn new(_input: &vibe_rt::io::Stream) -> Term {
        let ctl = Control::from_startup();
        if let Some(c) = &ctl {
            // Ctrl-C at the prompt cancels the line; it must not kill the shell.
            let _ = c.send(Notice::CatchInterrupt(true));
        }
        Term {
            color: ctl.is_some(),
            ctl,
            editor: Editor::new(80),
            size: WinSize {
                cols: 80,
                rows: 24,
                width_px: 0,
                height_px: 0,
            },
            job: None,
            job_catches: false,
            scratch: Vec::new(),
        }
    }

    pub fn cols(&self) -> usize {
        self.size.cols.max(2) as usize
    }
}

/// Completion of command names (builtins and `/bin`) and paths relative to the cwd.
struct Completer<'a> {
    cwd: &'a str,
}

impl Complete for Completer<'_> {
    fn complete(&mut self, before: &str, word: &str) -> Vec<String> {
        let mut out = Vec::new();
        if before.trim().is_empty() && !word.contains('/') {
            for b in crate::builtins::NAMES {
                if b.starts_with(word) {
                    out.push(String::from(*b));
                }
            }
            if let Ok(rd) = fs::read_dir("/bin") {
                for e in rd.flatten() {
                    if e.name.starts_with(word) {
                        out.push(e.name);
                    }
                }
            }
            return out;
        }
        // Path: complete the last component inside its directory.
        let (dir, base) = match word.rfind('/') {
            Some(i) => (&word[..i + 1], &word[i + 1..]),
            None => ("", word),
        };
        let real = path::resolve(self.cwd, if dir.is_empty() { "." } else { dir });
        if let Ok(rd) = fs::read_dir(&real) {
            for e in rd.flatten() {
                if e.name.starts_with(base) && (!e.name.starts_with('.') || base.starts_with('.')) {
                    let mut s = String::from(dir);
                    s.push_str(&e.name);
                    if e.is_dir() {
                        s.push('/');
                    }
                    out.push(s);
                }
            }
        }
        out
    }
}

impl Shell {
    /// Reads the next command line (prompt included). `None` at end of input.
    pub fn next_line(&mut self) -> Option<String> {
        let mut ed = core::mem::replace(&mut self.term.editor, Editor::new(2));
        let r = self.edit(&mut ed);
        self.term.editor = ed;
        r
    }

    fn prompt(&self) -> String {
        let cwd = &self.cwd;
        if self.term.color {
            alloc::format!("\x1b[1;32mvibe\x1b[0m:\x1b[1;34m{cwd}\x1b[0m$ ")
        } else {
            alloc::format!("vibe:{cwd}$ ")
        }
    }

    fn edit(&mut self, ed: &mut Editor) -> Option<String> {
        let mut buf = core::mem::take(&mut self.term.scratch);
        buf.clear();
        if self.term.ctl.is_some() {
            // The window title, and zsh's trick for output that did not end its line: a
            // marker, then spaces up to the margin; at column 0 they end exactly there and
            // the prompt overwrites them, otherwise they wrap and the marker stays.
            buf.extend_from_slice(b"\x1b]0;sh: ");
            buf.extend_from_slice(self.cwd.as_bytes());
            buf.extend_from_slice(b"\x07\x1b[2;7m%\x1b[0m");
            buf.resize(buf.len() + self.term.cols() - 1, b' ');
            buf.extend_from_slice(b"\r\x1b[K");
        } else if self.out.last != b'\n' {
            buf.push(b'\n');
        }
        ed.set_cols(self.term.cols(), &mut buf);
        ed.start(&self.prompt(), &mut buf);
        let result = loop {
            if !self.pending.is_empty() {
                let mut c = Completer { cwd: &self.cwd };
                let (ev, used) = ed.feed_bytes(&self.pending, &mut buf, &mut c);
                self.pending.drain(..used);
                match ev {
                    Event::Pending => {}
                    Event::Line(l) => break Some(l),
                    Event::Interrupt => break Some(String::new()),
                    Event::Eof => break None,
                }
            }
            let _ = self.out.write(&buf);
            buf.clear();
            let _ = self.out.flush();
            match self.wait_input() {
                Input::Bytes => {}
                Input::Eof => break None,
                Input::Interrupt => {
                    ed.interrupt(&mut buf);
                    break Some(String::new());
                }
                Input::Resized => ed.set_cols(self.term.cols(), &mut buf),
            }
        };
        let _ = self.out.write(&buf);
        self.term.scratch = buf;
        result
    }

    /// Waits for input bytes (appended to `pending`) or a control notice.
    fn wait_input(&mut self) -> Input {
        loop {
            if self.term.ctl.is_some()
                && let Some(i) = self.control()
            {
                return i;
            }
            // The stream may hold the rest of a message already read: try before waiting.
            let mut b = [0u8; 512];
            match self.input.try_read(&mut b) {
                Ok(0) => return Input::Eof,
                Ok(k) => {
                    self.pending.extend_from_slice(&b[..k]);
                    return Input::Bytes;
                }
                Err(Error::SHOULD_WAIT) => {}
                Err(_) => return Input::Eof,
            }
            let mut items = [
                wait_item(&self.input, signals::READABLE | signals::PEER_CLOSED),
                wait_item(&self.input, 0),
            ];
            let n = match &self.term.ctl {
                Some(c) => {
                    items[1] = wait_item(c, Control::SIGNALS);
                    2
                }
                None => 1,
            };
            if wait_many(&mut items[..n], None).is_err() {
                return Input::Eof;
            }
        }
    }

    /// Reads the terminal's notices; returns what the editor must react to.
    fn control(&mut self) -> Option<Input> {
        let mut r = None;
        loop {
            let n = match self.term.ctl.as_mut().map(|c| c.try_recv()) {
                Some(Ok(Some(n))) => n,
                Some(Ok(None)) => return r,
                // The terminal is gone: nobody will type any more.
                _ => {
                    self.term.ctl = None;
                    return Some(Input::Eof);
                }
            };
            match n {
                Notice::WinSize(ws) => {
                    self.term.size = ws;
                    if let Some(j) = &self.term.job {
                        let _ = j.send(n);
                    }
                    r = r.or(Some(Input::Resized));
                }
                Notice::Interrupt => r = Some(Input::Interrupt),
                Notice::CatchInterrupt(_) => {}
            }
        }
    }

    /// Starts a program with the terminal's streams: a foreground job gets the input, the
    /// output and (in terminal mode) a control channel of its own; a background job gets
    /// the output and an empty input.
    pub fn spawn_job(&mut self, path: &str, args: &[&str], background: bool) -> Result<Process> {
        let _ = self.out.flush();
        let out = self.out.stream().handle().duplicate(rights::SAME)?;
        let input = if !background && self.term.ctl.is_some() {
            self.input.handle().duplicate(rights::SAME)?
        } else {
            // End of file at once.
            Channel::create()?.0.into_handle()
        };
        let mut cmd = Command::new(path)
            .args(args.iter().copied())
            .handle(input)
            .handle(out);
        self.term.job = None;
        self.term.job_catches = false;
        if !background && self.term.ctl.is_some() {
            let (c, h) = Control::pair()?;
            let _ = c.send(Notice::WinSize(self.term.size));
            cmd = cmd.handle(h);
            self.term.job = Some(c);
        }
        let p = cmd.spawn();
        if p.is_err() {
            self.term.job = None;
        }
        p
    }

    /// Waits for the foreground job; Ctrl-C terminates it (or is delivered to it if it
    /// catches interrupts).
    pub fn wait_job(&mut self, p: &Process, pid: u64) {
        let _ = self.out.flush();
        loop {
            let mut items = [
                wait_item(p, signals::TERMINATED),
                wait_item(p, 0),
                wait_item(p, 0),
            ];
            let mut n = 1;
            if let Some(c) = &self.term.ctl {
                items[n] = wait_item(c, Control::SIGNALS);
                n += 1;
            } else {
                items[n] = wait_item(&self.input, signals::READABLE);
                n += 1;
            }
            let job_item = self.term.job.as_ref().map(|j| {
                items[n] = wait_item(j, Control::SIGNALS);
                n += 1;
                n - 1
            });
            if wait_many(&mut items[..n], None).is_err() {
                vibe_rt::time::sleep(vibe_rt::time::Duration::from_millis(10));
            }
            if items[0].observed & signals::TERMINATED != 0 {
                let code = p.wait().unwrap_or(0);
                if code != 0 {
                    out!(self, "[{}] exited with {}\n", pid, code);
                }
                break;
            }
            if let Some(k) = job_item
                && items[k].observed != 0
            {
                self.job_control();
            }
            let mut hangup = false;
            let interrupted = if self.term.ctl.is_some() {
                match (items[1].observed != 0).then(|| self.control()).flatten() {
                    Some(Input::Interrupt) => true,
                    Some(Input::Eof) => {
                        hangup = true;
                        false
                    }
                    _ => false,
                }
            } else if items[1].observed & signals::READABLE != 0 {
                let mut buf = [0u8; 64];
                match self.input.try_read(&mut buf) {
                    Ok(n) if buf[..n].contains(&0x03) => true,
                    Ok(n) => {
                        self.pending.extend_from_slice(&buf[..n]);
                        false
                    }
                    Err(_) => false,
                }
            } else {
                false
            };
            if hangup {
                // The terminal is gone: so is the job (like SIGHUP).
                let _ = p.kill();
                let _ = p.wait();
                break;
            }
            if interrupted {
                if self.term.job_catches
                    && let Some(j) = &self.term.job
                    && j.send(Notice::Interrupt).is_ok()
                {
                    continue;
                }
                let _ = p.kill();
                let _ = p.wait();
                out!(self, "^C\n");
                break;
            }
        }
        self.term.job = None;
        let _ = self.out.flush();
    }

    fn job_control(&mut self) {
        loop {
            match self.term.job.as_mut().map(|j| j.try_recv()) {
                Some(Ok(Some(Notice::CatchInterrupt(on)))) => self.term.job_catches = on,
                Some(Ok(Some(_))) => {}
                Some(Ok(None)) => return,
                _ => {
                    // The job closed it (or exited): stop waiting on it.
                    self.term.job = None;
                    return;
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Input {
    Bytes,
    Eof,
    Interrupt,
    Resized,
}
